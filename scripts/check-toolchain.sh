#!/usr/bin/env bash
# Fail if the compiler that cargo would use differs from the one pinned in rust-toolchain.toml, or if the
# Dockerfiles pin another version. Run by the mise tasks, so a stray RUSTUP_TOOLCHAIN or a global mise `rust`
# entry cannot silently select a different toolchain.

set -euo pipefail

ROOT=$(realpath "$(dirname "${BASH_SOURCE[0]}")/..")

channel=$(sed -n 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"\([^"]*\)".*$/\1/p' "$ROOT/rust-toolchain.toml" | head -n 1)
if [[ -z "$channel" ]]; then
  echo "error: no channel in rust-toolchain.toml" >&2
  exit 1
fi

status=0

active=$(cd "$ROOT/src" && rustc --version | awk '{print $2}')
if [[ "$active" != "$channel" ]]; then
  echo "error: rustc is $active but rust-toolchain.toml pins $channel (RUSTUP_TOOLCHAIN=${RUSTUP_TOOLCHAIN:-unset})" >&2
  status=1
fi

for dockerfile in Dockerfile.debian Dockerfile.amazonlinux2023; do
  pinned=$(sed -n 's/^ARG VERSION_RUST=\(.*\)$/\1/p' "$ROOT/$dockerfile")
  if [[ "$pinned" != "$channel" ]]; then
    echo "error: $dockerfile has VERSION_RUST=$pinned but rust-toolchain.toml pins $channel" >&2
    status=1
  fi
done

[[ $status -eq 0 ]] && echo "toolchain OK: $channel"
exit $status
