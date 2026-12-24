# Linux and Windows compilation happens here, not on the Arch host.
# macOS builds and platform tests use the macOS VM, not this image.
# Rust nightly, rebuilt daily by rust-lang on Debian 13 (trixie).
FROM rustlang/rust:nightly-trixie-slim

# Both architectures' native libraries are needed by scap's PipeWire/DBus
# bindings. Keep host tools amd64; only target headers/libraries are arm64.
RUN dpkg --add-architecture arm64 \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates curl git xz-utils build-essential cmake pkg-config \
        clang libclang-dev lld llvm gcc-aarch64-linux-gnu g++-aarch64-linux-gnu \
        python3 python3-venv qemu-user \
        libpipewire-0.3-dev:amd64 libpipewire-0.3-dev:arm64 \
        libdbus-1-dev:amd64 libdbus-1-dev:arm64 \
    && rm -rf /var/lib/apt/lists/*

# PyPI distributes prebuilt tools; no lengthy cargo-install on the runner.
RUN python3 -m venv /opt/cross \
    && /opt/cross/bin/pip install --no-cache-dir \
        cargo-xwin==0.23.1
ENV PATH="/opt/cross/bin:${PATH}"

RUN rustup component add rustfmt clippy \
    && rustup target add \
        x86_64-pc-windows-msvc aarch64-pc-windows-msvc \
        x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu

WORKDIR /work
