#!/usr/bin/env bash

# Fail unless the given binary links libfuse3 (and not libfuse2). The shipped packages declare dependencies on
# libfuse3 and fusermount3 only, so a binary linked against libfuse2 would not run on a system with just those.
#
# Usage: check-libfuse3.sh <binary>
# Prints the linked libfuse soname (e.g. libfuse3.so.3) on stdout.

set -euo pipefail

binary="${1:?usage: check-libfuse3.sh <binary>}"

needed=$(readelf -d "$binary" | sed -n 's/.*(NEEDED).*Shared library: \[\(.*\)\]/\1/p')

if grep -qx 'libfuse\.so\.2' <<<"$needed"; then
  echo "ERROR: $binary links libfuse.so.2 (libfuse2); only libfuse3 is supported." >&2
  echo "Build with libfuse3-dev / fuse3-devel only (and no libfuse-dev / fuse-devel) installed." >&2
  exit 1
fi

soname=$(grep -E '^libfuse3\.so\.[34]$' <<<"$needed" || true)
if [ -z "$soname" ]; then
  echo "ERROR: $binary does not link libfuse3.so.3 or libfuse3.so.4. NEEDED libraries:" >&2
  echo "$needed" >&2
  exit 1
fi

echo "$soname"
