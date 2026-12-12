#!/usr/bin/env bash
# Run the Ministack integration tests (no real AWS involved).
#
# Starts a pinned Ministack container (a local AWS emulator) with podman or docker, waits until it is healthy,
# runs the tests that are `#[ignore]`d in a normal `cargo test`, and always removes the container on exit.
#
# Usage: scripts/ministack-test.sh [extra arguments for the test binaries, e.g. a test name filter]
#
# Environment (all optional):
#   MINISTACK_IMAGE     Image to run. Default: the pinned version and digest below.
#   MINISTACK_PORT      Host port. Default: the first free port from 4566 upwards.
#   MINISTACK_TIMEOUT   Seconds to wait for the container to become healthy. Default 60.
#   CONTAINER_RUNTIME   `podman` or `docker`. Default: podman if installed, else docker.
#
# StartLiveTail (`tail_log_events`) is not covered: Ministack 1.6.1 documents it, but the SDK sends it to
# `stream-<host>` (for example http://stream-localhost:4566), which needs a name resolving to the emulator and was
# not reliable in testing. It is only exercised against real AWS.

set -euo pipefail

# Keep in sync with the tag in the comment: the digest is the multi-arch index of docker.io/ministackorg/ministack:1.6.1.
MINISTACK_IMAGE="${MINISTACK_IMAGE:-docker.io/ministackorg/ministack:1.6.1@sha256:6399e034469c01f0fe18149a79f0de2129dc1b2a40f59d42462ae2b85b2416f0}"
MINISTACK_TIMEOUT="${MINISTACK_TIMEOUT:-60}"

ROOT=$(realpath "$(dirname "${BASH_SOURCE[0]}")/..")

if [[ -z "${CONTAINER_RUNTIME:-}" ]]; then
  if command -v podman >/dev/null 2>&1; then
    CONTAINER_RUNTIME=podman
  elif command -v docker >/dev/null 2>&1; then
    CONTAINER_RUNTIME=docker
  else
    echo "error: neither podman nor docker is installed" >&2
    exit 1
  fi
fi

if ! command -v curl >/dev/null 2>&1; then
  echo "error: curl is required for the health check" >&2
  exit 1
fi

# Whether something already listens on this local port.
port_in_use() {
  (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null
}

if [[ -n "${MINISTACK_PORT:-}" ]]; then
  PORT="$MINISTACK_PORT"
  if port_in_use "$PORT"; then
    echo "error: MINISTACK_PORT=$PORT is already in use" >&2
    exit 1
  fi
else
  PORT=4566
  while port_in_use "$PORT"; do
    PORT=$((PORT + 1))
    if ((PORT > 4666)); then
      echo "error: no free port between 4566 and 4666" >&2
      exit 1
    fi
  done
fi

NAME="cwl-mount-ministack-$$"

cleanup() {
  local status=$?
  # `inspect` works with podman and docker alike (`container exists` is podman only).
  if [[ $status -ne 0 ]] && "$CONTAINER_RUNTIME" inspect "$NAME" >/dev/null 2>&1; then
    echo "--- last Ministack log lines ---" >&2
    "$CONTAINER_RUNTIME" logs --tail 30 "$NAME" >&2 || true
  fi
  "$CONTAINER_RUNTIME" rm -f "$NAME" >/dev/null 2>&1 || true
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

echo "Starting $MINISTACK_IMAGE with $CONTAINER_RUNTIME on port $PORT..." >&2
# GATEWAY_PORT moves the listener inside the container, so the same port works both with a published port and
# with host networking (which some podman setups use by default and which ignores -p).
"$CONTAINER_RUNTIME" run --detach --name "$NAME" \
  --env "GATEWAY_PORT=$PORT" \
  --publish "127.0.0.1:$PORT:$PORT" \
  "$MINISTACK_IMAGE" >/dev/null

ENDPOINT="http://127.0.0.1:$PORT"
deadline=$((SECONDS + MINISTACK_TIMEOUT))
# Capture the output instead of piping into `grep -q`: with pipefail, grep exiting early can make the pipe fail.
healthy() {
  local health
  health=$(curl --silent --fail --max-time 2 "$ENDPOINT/_ministack/health" 2>/dev/null) || return 1
  grep -Eq '"logs"[[:space:]]*:[[:space:]]*"available"' <<<"$health"
}
until healthy; do
  if ((SECONDS >= deadline)); then
    echo "error: Ministack was not healthy after ${MINISTACK_TIMEOUT}s at $ENDPOINT" >&2
    exit 1
  fi
  running=$("$CONTAINER_RUNTIME" container inspect --format '{{.State.Running}}' "$NAME" 2>/dev/null || true)
  if [[ "$running" != true ]]; then
    echo "error: the Ministack container exited" >&2
    exit 1
  fi
  sleep 0.5
done
echo "Ministack is ready at $ENDPOINT" >&2

# Dummy credentials and an explicit endpoint; nothing from the user's AWS configuration may leak in.
unset AWS_PROFILE AWS_SESSION_TOKEN AWS_ENDPOINT_URL_CLOUDWATCH_LOGS
export CWL_MOUNT_MINISTACK_ENDPOINT="$ENDPOINT"
export AWS_ENDPOINT_URL="$ENDPOINT"
export AWS_ACCESS_KEY_ID=test
export AWS_SECRET_ACCESS_KEY=test
export AWS_REGION=us-east-1
export AWS_DEFAULT_REGION=us-east-1
export AWS_CONFIG_FILE=/dev/null
export AWS_SHARED_CREDENTIALS_FILE=/dev/null
export AWS_EC2_METADATA_DISABLED=true

cd "$ROOT/src"
cargo test -p cwl-lib --test ministack -- --ignored "$@"
cargo test -p cwl-mount --test ministack -- --ignored "$@"
