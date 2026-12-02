# Build and run image for the counted tier: Debian bookworm, clang 21 (V8's
# libc++ headers need it, as in CI), Rust stable, Node 26 (mise.toml).
FROM node:26-bookworm

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates curl xz-utils procps python3 build-essential pkg-config \
 && rm -rf /var/lib/apt/lists/*

# Official LLVM release tarball and rustup-init, each pinned by sha256.
RUN set -eu; \
    case "$(dpkg --print-architecture)" in \
      amd64) llvm=LLVM-21.1.8-Linux-X64; llvm_sha=b3b7f2801d15d50736acea3c73982994d025b01c2f035b91ae3b49d1b575732b; \
             rust=x86_64-unknown-linux-gnu; rust_sha=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55 ;; \
      arm64) llvm=LLVM-21.1.8-Linux-ARM64; llvm_sha=65ce0b329514e5643407db2d02a5bd34bf33d159055dafa82825c8385bd01993; \
             rust=aarch64-unknown-linux-gnu; rust_sha=9f608c142e0e38a78957d0661ba1dfaf0b6fb37184cfaa4b9a0aa57af6184282 ;; \
      *) echo "unsupported architecture" >&2; exit 1 ;; \
    esac; \
    curl -fsSL --retry 5 "https://github.com/llvm/llvm-project/releases/download/llvmorg-21.1.8/$llvm.tar.xz" -o /tmp/llvm.tar.xz; \
    echo "$llvm_sha  /tmp/llvm.tar.xz" | sha256sum -c -; \
    mkdir /opt/llvm; \
    tar -xJf /tmp/llvm.tar.xz -C /opt/llvm --strip-components=1; \
    rm /tmp/llvm.tar.xz; \
    curl -fsSL --retry 5 "https://static.rust-lang.org/rustup/archive/1.29.3/$rust/rustup-init" -o /tmp/rustup-init; \
    echo "$rust_sha  /tmp/rustup-init" | sha256sum -c -; \
    chmod +x /tmp/rustup-init
ENV PATH=/opt/llvm/bin:$PATH

ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo
ENV PATH=/usr/local/cargo/bin:$PATH
RUN /tmp/rustup-init -y --profile minimal --default-toolchain stable \
 && rm /tmp/rustup-init \
 && rustc --version
