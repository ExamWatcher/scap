#!/usr/bin/env bash
# Called before rust-toolchain/cache actions, never against the user's ~/.rustup.
set -euo pipefail

# After the cache restore, install private rustup proxies if needed. Explicitly
# disable shell-profile edits: a temporary CI path must never enter ~/.profile.
if [[ "${1:-}" == install ]]; then
    : "${CARGO_HOME:?private CARGO_HOME must be configured first}"
    : "${RUSTUP_HOME:?private RUSTUP_HOME must be configured first}"
    if [[ ! -x "$CARGO_HOME/bin/rustup" ]]; then
        curl --fail --location --retry 3 --silent --show-error \
            https://sh.rustup.rs | sh -s -- \
            --default-toolchain none --profile minimal --no-modify-path -y
    fi
    exit 0
fi

target="${1:?expected target triple}"
scope=${GITHUB_REPOSITORY//\//-}
root="$RUNNER_TEMP/ew-rust-$scope-$GITHUB_JOB-$target"
mkdir -p "$root/cargo/bin" "$root/rustup"

# Each runner agent executes one job at a time and has its own RUNNER_TEMP.
# Separate repositories/job roles/targets must not share mutable toolchains.
# Stable per-slot paths also let restored Cargo artifacts reuse dep-info paths.
{
    echo "CARGO_HOME=$root/cargo"
    echo "RUSTUP_HOME=$root/rustup"
} >> "$GITHUB_ENV"
echo "$root/cargo/bin" >> "$GITHUB_PATH"

# Cache the installed toolchain by the current stable distribution's release
# date. This follows stable without uploading a duplicate toolchain per commit,
# and invalidates automatically when Rust publishes an update.
curl --fail --location --retry 3 --silent --show-error \
    https://static.rust-lang.org/dist/channel-rust-stable.toml \
    --output "$root/stable.toml"
release=$(awk -F '"' '/^date = / {print $2; exit}' "$root/stable.toml")
case "$release" in
    [0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]) ;;
    *) echo 'Cannot identify the current stable Rust distribution.' >&2; exit 1 ;;
esac
echo "release=$release" >> "$GITHUB_OUTPUT"
