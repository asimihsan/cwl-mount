#!/usr/bin/env bash

set -euxo pipefail

BASEDIR=$(realpath "$(dirname "$0")")

(cd "${BASEDIR}"/src && cargo build --workspace --profile production)

# Fail the build unless the binary links libfuse3 (never libfuse2). fuse3-libs provides libfuse3.so.3 and fuse3
# provides fusermount3, the setuid helper non-root users need to mount and unmount.
"${BASEDIR}"/check-libfuse3.sh "${BASEDIR}"/src/target/production/cwl-mount
cp "${BASEDIR}"/cwl-mount-post-install.sh "${BASEDIR}"/src/target/production/cwl-mount-post-install.sh
(cd "${BASEDIR}" && fpm \
    --force \
    --output-type rpm \
    --depends "fuse3-libs" \
    --depends "fuse3" \
    --depends "libcap" \
    --package \
    pkg/cwl-mount-0.2.0-1-x86_64.rpm)
