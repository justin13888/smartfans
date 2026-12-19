#!/usr/bin/env bash
# Fail if the systemd units are malformed or the sandbox has been loosened.
set -euo pipefail

# Exposure out of 100, as systemd-analyze scores it. Lower is tighter.
readonly MAX_EXPOSURE=15

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
# The binary need not be installed here.
for unit in smartfansd smartfans-observe; do
  sed 's#/usr/bin/smartfansd#/bin/true#' "dist/$unit.service" > "$dir/$unit.service"
done

# verify only warns about unknown directives, so any output is a failure.
output=$(systemd-analyze verify --man=no "$dir/smartfansd.service" 2>&1;
  systemd-analyze verify --man=no --user "$dir/smartfans-observe.service" 2>&1)
if [[ -n "$output" ]]; then
  echo "$output" >&2
  exit 1
fi
systemd-analyze security --offline=yes --no-pager --threshold="$MAX_EXPOSURE" \
  "$dir/smartfansd.service" | tail -n 1
