//! Editing a text in the user's own editor.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Open `text` in `$VISUAL`, `$EDITOR` or vi, and return what it is afterwards.
/// The caller must have given up the terminal.
pub(super) fn edit(text: &str) -> io::Result<String> {
    let editor = ["VISUAL", "EDITOR"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|editor| !editor.trim().is_empty());
    edit_with(&editor.unwrap_or_else(|| "vi".to_owned()), text)
}

/// Open `text` in an editor, which may come with arguments.
fn edit_with(editor: &str, text: &str) -> io::Result<String> {
    let file = TemporaryFile::with(text)?;
    let status = Command::new("sh")
        .args(["-c", &format!("{editor} \"$1\""), "sh"])
        .arg(&file.0)
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!("{editor} failed ({status})")));
    }
    fs::read_to_string(&file.0)
}

/// Write the configuration into its file, if this user may. The text goes into the
/// existing file, so that its owner and permissions stay.
pub(super) fn save(path: &Path, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|error| match error.kind() {
        io::ErrorKind::PermissionDenied => format!(
            "You may not write {path}. Run: smartfansctl config get | sudo tee {path} >/dev/null",
            path = path.display(),
        ),
        _ => format!("Could not write {}: {error}", path.display()),
    })
}

/// A file only this user can read, gone when dropped.
struct TemporaryFile(PathBuf);

impl TemporaryFile {
    /// Create one with this content.
    fn with(text: &str) -> io::Result<Self> {
        let dir = std::env::var_os("XDG_RUNTIME_DIR");
        let dir = dir.map_or_else(std::env::temp_dir, PathBuf::from);
        let path = dir.join(format!("smartfans-{}.toml", std::process::id()));
        // Never follow or reuse what somebody else put there.
        let mut options = OpenOptions::new();
        let mut file = options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let file_guard = Self(path);
        file.write_all(text.as_bytes())?;
        Ok(file_guard)
    }
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        // It is small, private and in a directory that empties itself.
        drop(fs::remove_file(&self.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_returns_what_the_editor_left() {
        // One test, as the file's name is the same for the whole process.
        assert_eq!(
            edit_with("sed -i s/a/b/", "a = 1\n").expect("edit"),
            "b = 1\n"
        );
        assert_eq!(edit_with("true", "same").expect("edit"), "same");
        let error = edit_with("false", "x").expect_err("the editor failed");
        assert!(error.to_string().contains("false failed"));
        assert!(
            edit_with("true", "again").is_ok(),
            "nothing was left behind"
        );
    }

    #[test]
    fn a_file_that_cannot_be_written_is_explained() {
        let error = save(Path::new("/proc/nothing"), "x").expect_err("not a file");
        assert!(error.contains("/proc/nothing"), "{error}");
    }
}
