#!/usr/bin/env bash
# Collect the release files in target/package: a tarball, the RPM and checksums.
set -euo pipefail

target=target/x86_64-unknown-linux-musl
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)
name=smartfans-$version-x86_64-linux
out=target/package

rm -rf "$out"
mkdir -p "$out/$name"
cp "$target"/release/{smartfansd,smartfansctl,smartfans-tui} "$out/$name/"
cp -R dist README.md LICENSE "$out/$name/"
tar --sort=name --owner=0 --group=0 --numeric-owner -C "$out" -czf "$out/$name.tar.gz" "$name"
rm -r "${out:?}/$name"
cp "$target/generate-rpm/smartfans-$version"-*.x86_64.rpm "$out/"
cd "$out"
sha256sum -- *.tar.gz *.rpm >SHA256SUMS
cat SHA256SUMS
