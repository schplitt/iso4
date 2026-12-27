#!/usr/bin/env bash
# Builds librusty_v8 and its bindings file from source, at the version
# scripts/prepare-v8.ts pins and with rusty_v8's own release settings.
# Usage: bash scripts/build-v8.sh <target triple> <work dir>
# Leaves the results in <work dir>/out. Requirements: crates/README.md.
set -euo pipefail

target=${1:?usage: build-v8.sh <target triple> <work dir>}
work=${2:?usage: build-v8.sh <target triple> <work dir>}
: "${LIBCLANG_PATH:?set it to the lib directory of clang 21}"

repo=$(cd "$(dirname "$0")/.." && pwd)
version=$(sed -n "s/^const VERSION = '\(.*\)'$/\1/p" "$repo/scripts/prepare-v8.ts")
# The commit of rusty_v8's tag v$version.
commit=f7258fb721d8c52a96ea366a94f67c17c846fbfe
patch=$repo/crates/patches/v8-liveness.patch

mkdir -p "$work/out"
work=$(cd "$work" && pwd)
git clone --depth 1 --branch "v$version" https://github.com/denoland/rusty_v8 "$work/rusty_v8"
cd "$work/rusty_v8"
actual=$(git rev-parse HEAD)
if [ "$actual" != "$commit" ]; then
  echo "rusty_v8 v$version is commit $actual, expected $commit" >&2
  exit 1
fi
./tools/clone_submodules.sh

# Changes to Rust files alone do not reach the library or the bindings.
if grep '^+++ ' "$patch" | grep -qv '\.rs$'; then
  git apply "$patch"
fi

# One of V8's build steps runs gn with its default interpreter, `python`.
if ! command -v python > /dev/null; then
  mkdir "$work/bin"
  printf '#!/bin/sh\nexec python3 "$@"\n' > "$work/bin/python"
  chmod +x "$work/bin/python"
  export PATH=$work/bin:$PATH
fi

# bindgen adds the include paths of the clang it finds, and a different version
# than libclang's hides stdint.h. macOS needs Apple's clang for the SDK paths.
if [ "$(uname)" = Linux ]; then
  export CLANG_PATH=$LIBCLANG_PATH/../bin/clang
fi

# rusty_v8's build adds these to its own V8 settings.
unset GN_ARGS EXTRA_GN_ARGS

V8_FROM_SOURCE=1 cargo build --release --locked --target "$target"

release=target/$target/release
gzip -9c "$release/gn_out/obj/librusty_v8.a" > "$work/out/librusty_v8_release_$target.a.gz"
cp "$release/gn_out/src_binding.rs" "$work/out/src_binding_release_$target.rs"
# build.rs downloads gn into the target directory unless PATH already has it.
PATH=$PWD/$release/ninja_gn_binaries/gn:$PATH \
  gn args "$release/gn_out" --list --short --script-executable=python3 > "$work/out/gn_args_release_$target.txt"
ls -l "$work/out"
