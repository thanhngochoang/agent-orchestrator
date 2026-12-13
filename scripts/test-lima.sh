#!/bin/sh
# Run the verify gate (or `cargo <args>`) on Linux with Landlock, inside the
# Lima VM `herd-landlock` (Docker Desktop's kernel has no Landlock, so
# scripts/test-linux.sh only checks the build and the "unavailable" path).
# Usage: scripts/test-lima.sh [cargo args...]
#
# The VM mounts the macOS home read-only at the same path, so the repo and
# ~/.cargo/registry are visible; cargo runs offline against the host's
# registry, with its target dir on the VM disk. Landlock tests must run for
# real here (HERD_REQUIRE_LANDLOCK=1: a skip is a failure).
set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
VM=${HERD_LIMA_VM:-herd-landlock}
REGISTRY=${CARGO_REGISTRY:-$HOME/.cargo/registry}

how_to_create() {
  cat >&2 <<EOF
Create it with:
  limactl start --name=$VM template:ubuntu-24.04
  limactl shell $VM sh -c 'sudo apt-get update && sudo apt-get install -y git build-essential && curl --proto =https --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y && . ~/.cargo/env && rustup component add clippy'
Then run once on the host: cargo fetch --locked --target aarch64-unknown-linux-gnu
EOF
}

if ! command -v limactl >/dev/null 2>&1; then
  echo "test-lima: limactl not found (install Lima: brew install lima)" >&2
  how_to_create
  exit 1
fi
STATUS=$(limactl list --format '{{.Status}}' "$VM" 2>/dev/null || true)
if [ -z "$STATUS" ]; then
  echo "test-lima: Lima VM \"$VM\" does not exist" >&2
  how_to_create
  exit 1
fi
if [ "$STATUS" != "Running" ]; then
  echo "test-lima: Lima VM \"$VM\" is $STATUS; start it with: limactl start $VM" >&2
  exit 1
fi

if [ "$#" -eq 0 ]; then
  CMD='cargo build --offline --all-targets && cargo test --offline && cargo clippy --offline --all-targets -- -D warnings'
else
  # Quote every argument for the remote sh.
  CMD="cargo --offline"
  for a in "$@"; do
    CMD="$CMD '$(printf '%s' "$a" | sed "s/'/'\\\\''/g")'"
  done
fi

exec limactl shell --workdir "$ROOT" "$VM" sh -c '
set -eu
. "$HOME/.cargo/env"
export CARGO_HOME="$HOME/.cargo-herd"
mkdir -p "$CARGO_HOME"
[ -e "$CARGO_HOME/registry" ] || ln -s "$1" "$CARGO_HOME/registry"
export CARGO_TARGET_DIR="$HOME/herd-target"
export HERD_REQUIRE_LANDLOCK=1
eval "$2"
' test-lima "$REGISTRY" "$CMD"
