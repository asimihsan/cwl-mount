#!/usr/bin/env bash

set -euxo pipefail

BASEDIR=$(realpath "$(dirname "$0")")

(cd "${BASEDIR}"/src && cargo build --workspace --profile production)

# Fail the build unless the binary links libfuse3 (never libfuse2), and depend on the package that provides the
# linked soname: libfuse3.so.3 is in libfuse3-3 (Debian 12, Ubuntu 22.04 and 24.04), libfuse3.so.4 in libfuse3-4
# (Debian 13). `fuse3` provides fusermount3, the setuid helper non-root users need to mount and unmount.
FUSE_SONAME=$("${BASEDIR}"/check-libfuse3.sh "${BASEDIR}"/src/target/production/cwl-mount)
case "$FUSE_SONAME" in
  libfuse3.so.3) FUSE_LIB_DEPENDS="libfuse3-3" ;;
  libfuse3.so.4) FUSE_LIB_DEPENDS="libfuse3-4" ;;
  *) echo "ERROR: unexpected libfuse soname: $FUSE_SONAME" >&2; exit 1 ;;
esac

cp "${BASEDIR}"/cwl-mount-post-install.sh "${BASEDIR}"/src/target/production/cwl-mount-post-install.sh
(cd "${BASEDIR}" && fpm \
    --force \
    --output-type deb \
    --depends "$FUSE_LIB_DEPENDS" \
    --depends "fuse3" \
    --depends "libcap2-bin" \
    --package \
    pkg/cwl-mount-0.2.0-1-x86_64.deb)

rsync -av "$BASEDIR"/src/target/production/cwl-mount "$BASEDIR"/pkg/cwl-mount
(cd "$BASEDIR"/pkg && tar -czvf cwl-mount-0.2.0-linux-x64_64.tar.gz cwl-mount)
rm -f "$BASEDIR"/pkg/cwl-mount