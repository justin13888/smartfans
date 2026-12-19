#!/usr/bin/env bash
# Fail if any given binary has a dynamic loader or a shared-library dependency.
set -euo pipefail

for bin in "$@"; do
  headers=$(readelf -lW "$bin"; readelf -dW "$bin")
  if [[ "$headers" == *INTERP* || "$headers" == *NEEDED* ]]; then
    echo "$bin is dynamically linked" >&2
    exit 1
  fi
  echo "$bin: static, $(stat -c %s "$bin") bytes"
done
