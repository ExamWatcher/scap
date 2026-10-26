# All compilation happens in this Linux container, not on the Arch host.
FROM rust:slim-trixie

# Both architectures' native libraries are needed by scap's PipeWire/DBus
# bindings. Keep host tools amd64; only target headers/libraries are arm64.
RUN dpkg --add-architecture arm64 \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates curl git xz-utils build-essential cmake pkg-config \
        clang libclang-dev lld llvm gcc-aarch64-linux-gnu g++-aarch64-linux-gnu \
        python3 python3-venv \
        libpipewire-0.3-dev:amd64 libpipewire-0.3-dev:arm64 \
        libdbus-1-dev:amd64 libdbus-1-dev:arm64 \
    && rm -rf /var/lib/apt/lists/*

# PyPI distributes prebuilt tools; no lengthy cargo-install on the runner.
RUN python3 -m venv /opt/cross \
    && /opt/cross/bin/pip install --no-cache-dir \
        cargo-zigbuild==0.24.0 cargo-xwin==0.23.1 ziglang==0.15.2
ENV PATH="/opt/cross/bin:${PATH}"

# Zig still needs Apple frameworks/headers. Bootstrap a recent SDK (scap
# requires macOS 13+) automatically, with no runner-local SDK configuration.
RUN curl --fail --location --retry 3 \
        https://github.com/joseluisq/macosx-sdks/releases/download/15.5/MacOSX15.5.sdk.tar.xz \
        -o /tmp/macos-sdk.tar.xz \
    && echo 'c15cf0f3f17d714d1aa5a642da8e118db53d79429eb015771ba816aa7c6c1cbd  /tmp/macos-sdk.tar.xz' | sha256sum -c - \
    && tar -xJf /tmp/macos-sdk.tar.xz -C /opt \
    && rm /tmp/macos-sdk.tar.xz

RUN rustup component add rustfmt clippy \
    && rustup target add \
        x86_64-apple-darwin aarch64-apple-darwin \
        x86_64-pc-windows-msvc aarch64-pc-windows-msvc \
        x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu

WORKDIR /work
