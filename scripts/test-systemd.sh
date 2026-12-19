#!/usr/bin/env bash
# Install the RPM in a systemd container, run the real unit on a fake hwmon
# tree, and break it. Usage: test-systemd.sh IMAGE RPM
set -euo pipefail

readonly image=$1 rpm=$2
# May be several words, such as "sudo podman".
read -ra podman <<< "${PODMAN:-podman}"
readonly tag=localhost/smartfans-test:${image//[^a-z0-9]/-}
readonly chip=/srv/hwmon/hwmon1

"${podman[@]}" build --quiet --tag "$tag" - > /dev/null 2>&1 << EOF
FROM $image
RUN dnf -y install systemd procps-ng util-linux && dnf clean all
CMD ["/sbin/init"]
EOF
# Root in the container is whoever runs podman, whatever containers.conf says.
box=$("${podman[@]}" run --detach --privileged --userns=host --user=0 --systemd=always "$tag")
trap '"${podman[@]}" rm --force --time 0 "$box" > /dev/null' EXIT

in_box() { "${podman[@]}" exec "$box" "$@"; }
fan() { in_box bash -c "echo \$(< $chip/pwm1_enable) \$(< $chip/pwm1)"; }
pid() { in_box systemctl show --property MainPID --value smartfansd; }

fail() {
  echo "FAILED: $1" >&2
  in_box journalctl --no-pager --unit smartfansd >&2 || true
  in_box systemctl status --no-pager smartfansd >&2 || true
  exit 1
}

# Wait up to a minute for a command to succeed.
eventually() {
  local what=$1 deadline=$((SECONDS + 60))
  shift
  until "$@"; do
    ((SECONDS < deadline)) || fail "$what (fan: $(fan))"
    sleep 0.2
  done
  echo "ok: $what"
}

full_speed() { [[ "$(fan)" == "1 255" ]]; }
controlled() { [[ "$(fan)" =~ ^1\ ([0-9]+)$ ]] && ((BASH_REMATCH[1] >= 60 && BASH_REMATCH[1] <= 200)); }
firmware() { [[ "$(fan)" == 5\ * ]]; }
active() { in_box systemctl is-active --quiet smartfansd; }

booted() {
  local state
  state=$(in_box systemctl is-system-running 2> /dev/null) || true
  [[ "$state" == running || "$state" == degraded ]]
}
eventually "the container boots" booted

"${podman[@]}" cp "$rpm" "$box:/tmp/smartfans.rpm"
# The package is attested rather than signed, as the README explains.
in_box dnf --quiet --assumeyes --nogpgcheck install /tmp/smartfans.rpm
in_box bash -euc "
  mkdir -p /srv/hwmon/hwmon0 $chip /etc/smartfans /etc/systemd/system/smartfansd.service.d
  echo k10temp > /srv/hwmon/hwmon0/name
  echo Tctl > /srv/hwmon/hwmon0/temp1_label
  echo 50000 > /srv/hwmon/hwmon0/temp1_input
  echo nct6798 > $chip/name
  echo 100 > $chip/pwm1
  echo 5 > $chip/pwm1_enable
  echo 900 > $chip/fan1_input
  # The shipped unit runs unmodified, sandbox and all.
  printf '[Service]\nBindPaths=/srv/hwmon:/sys/class/hwmon\n' \
    > /etc/systemd/system/smartfansd.service.d/fake.conf
  cat > /etc/smartfans/config.toml << 'EOF'
[sensors]
cpu = \"k10temp:Tctl\"
[[fan_group]]
id = \"case\"
channels = [{ hwmon = \"nct6798\", pwm = 1 }]
floor = 60
ceiling = 200
slew_normal = 50.0
slew_emergency = 100.0
dwell_secs = 1
[[rule]]
sensor = \"cpu\"
target_c = 60.0
ceiling_c = 85.0
hard_limit_c = 95.0
hysteresis_c = 2.0
primary = \"case\"
EOF
  systemctl daemon-reload
  useradd --groups smartfans member
  useradd outsider
"

if active; then fail "installing the package started the daemon"; fi
in_box systemctl start smartfansd || fail "the unit does not start"
eventually "the unit controls the fan" controlled

# With a real /sys the sandbox must leave it writable.
in_box bash -c "grep -E ' /sys rw,' /proc/$(pid)/mountinfo > /dev/null" ||
  fail "the sandbox makes /sys read-only"
echo "ok: /sys is writable inside the sandbox"

in_box runuser -u member -- smartfansctl status > /dev/null || fail "a group member is refused"
if in_box runuser -u outsider -- smartfansctl status > /dev/null 2>&1; then
  fail "anyone can use the socket"
fi
echo "ok: the socket is for the group only"

in_box kill -KILL "$(pid)"
eventually "a killed daemon leaves full speed" full_speed
eventually "systemd restarts it" controlled

in_box kill -STOP "$(pid)"
eventually "a hung daemon is killed and leaves full speed" full_speed
eventually "systemd restarts it" controlled

in_box systemctl stop smartfansd
eventually "a clean stop gives the fan back to the firmware" firmware

in_box systemctl start smartfansd
in_box bash -c "echo broken > /etc/smartfans/config.toml"
in_box kill -KILL "$(pid)"
eventually "a daemon that cannot restart leaves full speed" full_speed
sleep 12
full_speed || fail "full speed did not last"
echo "ok: and it stays there"

in_box rpm --erase smartfans
echo "ok: the package can be removed"
