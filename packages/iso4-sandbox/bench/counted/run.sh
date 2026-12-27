#!/usr/bin/env bash
# pnpm bench:counted: builds a Linux release iso4-v8 in Docker, then runs
# counted.ts in a container pinned to 1 GB memory and 2 CPUs.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../../../.." && pwd)"
IMAGE=iso4-counted

docker build -t "$IMAGE" - < "$HERE/Dockerfile"
pnpm --dir "$ROOT/packages/iso4-sandbox" build

docker run --rm -v "$ROOT":/src -w /src \
  -v iso4-counted-cargo-target:/cargo-target \
  -e ISO4_VERSION="$(node -p "require('$ROOT/packages/iso4-sandbox/package.json').version")" \
  -v iso4-counted-cargo-registry:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/cargo-target \
  "$IMAGE" sh -euc 'node scripts/prepare-v8.ts && cargo build --release --manifest-path crates/Cargo.toml --package iso4-server --package iso4-pool'

# The host takes iso4-supervisor from the platform package: a tmpfs over its bin
# folder keeps the one of this checkout as it is.
case "$(docker version --format '{{.Server.Arch}}')" in
  amd64) PLATFORM=iso4-v8-linux-x64-gnu ;;
  arm64) PLATFORM=iso4-v8-linux-arm64-gnu ;;
  *) echo "unsupported architecture" >&2; exit 1 ;;
esac

docker run --rm --memory 1g --memory-swap 1g --cpus 2 \
  -v "$ROOT":/src -w /src \
  -v iso4-counted-cargo-target:/cargo-target:ro \
  -e COUNTED_SHA="${COUNTED_SHA:-$(git -C "$ROOT" rev-parse HEAD)}" \
  --tmpfs "/src/packages/$PLATFORM/bin:exec" -e PLATFORM="$PLATFORM" -e ISO4_PRIVATE_BACKEND=1 \
  "$IMAGE" sh -euc '
    cp /cargo-target/release/iso4-supervisor "packages/$PLATFORM/bin/"
    mkdir -p /node_modules/@iso4
    ln -s "/src/packages/$PLATFORM" "/node_modules/@iso4/${PLATFORM#iso4-}"
    exec node packages/iso4-sandbox/bench/counted/counted.ts /cargo-target/release/iso4-v8'
