#!/bin/sh
# Run the verify gate (or `cargo <args>`) on Linux inside Docker.
# Usage: scripts/test-linux.sh [cargo args...]
set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
DOCKER=${DOCKER:-docker}
IMAGE=herd-linux-test

"$DOCKER" build -q -t "$IMAGE" "$ROOT/scripts/linux-test" >/dev/null

if [ "$#" -eq 0 ]; then
  set -- sh -c 'cargo build --offline --all-targets && cargo test --offline && cargo clippy --offline --all-targets -- -D warnings'
else
  set -- cargo --offline "$@"
fi

# --init: a reaper as PID 1, so orphaned agent processes do not stay zombies.
# HERD_REQUIRE_LANDLOCK (passed through when set): Landlock tests fail instead
# of being skipped on a kernel without Landlock (Docker Desktop's has none).
exec "$DOCKER" run --rm --init --net=none \
  ${HERD_REQUIRE_LANDLOCK:+-e HERD_REQUIRE_LANDLOCK} \
  -v "$ROOT":/src \
  -v "$HOME/.cargo/registry":/usr/local/cargo/registry:ro \
  -v herd-linux-target:/target \
  -e CARGO_TARGET_DIR=/target \
  -w /src \
  "$IMAGE" "$@"
