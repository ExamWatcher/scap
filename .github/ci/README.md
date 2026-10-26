# Self-hosted CI

Every push (including non-main branches), same-repository pull request, and manual
run is checked on the self-hosted **Linux x86_64** runner. The runner must have the
standard `self-hosted`, `Linux`, and `X64` labels, outbound network access, and a
Docker daemon accessible to the runner account. No Arch packages, Rust
installation, Apple SDK paths, or MSVC installation need to be configured on the
host. Tooling and native development libraries are installed in the Docker image.

The image is built once per workflow; the build jobs use that local image on the
same server. If more runner servers are added, publish the image to a registry
instead of relying on the local Docker image store. Docker's layer cache is
shared between runs and between these repositories' identical Dockerfiles.

## Known macOS blocker

Both Darwin jobs are deliberately enabled and currently **fail**, not skip or
report success. `cidre 0.9.2` invokes Apple's `xcodebuild` to compile its bundled
Objective-C `pomace.xcodeproj`. That executable is not available on Linux.
Installing cargo-zigbuild plus an Apple SDK handles Rust/linking but does not
translate or build that Xcode project. xtool's documented SwiftPM/iOS workflow is
not a drop-in replacement for this macOS Objective-C Xcode project either.

A future fix needs a verified Linux-native build of cidre's Objective-C archives
(or upstream support), or a native macOS runner. Do not bypass the build using
`DOCS_RS`, empty archives, `continue-on-error`, or check-only jobs: those would
conceal a real unsupported build. The failure is retained explicitly by request.
Linux ARM64 and Windows ARM64 MSVC cross-builds were verified locally.

## Checks

- Native Linux: rustfmt, Clippy with warnings denied, default/all-feature tests,
  and all-feature doctests.
- Cross-builds: default and all features, including test harnesses, examples, and
  binaries, for all six targets:
  - `x86_64-apple-darwin`
  - `aarch64-apple-darwin`
  - `x86_64-pc-windows-msvc`
  - `aarch64-pc-windows-msvc`
  - `x86_64-unknown-linux-gnu`
  - `aarch64-unknown-linux-gnu`

macOS uses cargo-zigbuild and an automatically downloaded, SHA-256-verified macOS
15.5 SDK. Zig is not a replacement for Apple's SDK; the container supplies it.
Windows uses cargo-xwin, clang-cl, lld-link, and Microsoft's downloaded CRT/SDK,
**not MinGW/Windows GNU**. Linux ARM64 uses GCC and ARM64 PipeWire/DBus development
libraries, including the correct pkg-config and bindgen paths. Use of these SDKs
is subject to their respective Apple/Microsoft licenses; cargo-xwin's use implies
acceptance of Microsoft's SDK license.

Cross-compiled tests are **compiled and linked, not run**. Running Darwin/Windows
or ARM64 tests requires native runners or a separately maintained emulator setup.
Tracked Cargo.lock files are enforced with `--locked`; libraries without a tracked
lockfile resolve dependencies in a disposable working copy.

## Caching

`actions/cache@v4` restores and saves Cargo registry/git downloads and compiled
`target/` output. Cross jobs also cache cargo-xwin's downloaded Microsoft SDK/CRT
and Zig's cache. Keys separate native checks and each target, include the actual
Rust compiler version plus Dockerfile/manifest/lockfile fingerprints, and save a
new snapshot for each commit. Restore prefixes reuse the previous build when only
source changes, and reuse downloads/build output after dependency changes. Cargo
itself validates compiler flags and dependency fingerprints before reusing output.
These are build caches, not uploaded release artifacts.

Docker retains its toolchain-image build layers on the server. Per-run image tags
are deleted after the build jobs; shared Docker layers are not pruned. The first
run downloads toolchains/SDKs, but later builds reuse the layers and caches. GitHub
may evict old caches according to repository cache quotas.

## Isolation and resources

Fork pull requests are intentionally skipped: arbitrary fork code must not run on
a persistent self-hosted server. Review the change and push it to a trusted branch
to run CI. Never switch to `pull_request_target` to bypass this guard. Trusted code
can still access the host through its build scripts, so only trusted contributors
should have write access.

The source is mounted read-only, the container runs as the runner's UID/GID, and
all writable state lives in per-job temporary directories. Only the selected
build caches are saved by the cache action; working copies are never cached.
Temporary directories are cleaned after cache post-steps (and by the runner).
Cross jobs are limited to two parallel jobs per workflow and two compiler workers
each. There is no cross-ref concurrency cancellation:
each pushed revision gets a run. This is not a host-wide concurrency limit; size
the runner's worker count for simultaneous workflows across repositories.

To reproduce a check on a Linux x86_64 machine from the repository root:

```bash
docker build -t ew-rust-ci:local .github/ci
cache=$(mktemp -d)
trap 'rm -rf "$cache"' EXIT
docker run --rm --user "$(id -u):$(id -g)" \
  -e HOME=/ci-cache -v "$cache:/ci-cache" -v "$PWD:/work:ro" -w /work \
  ew-rust-ci:local bash .github/ci/check.sh aarch64-pc-windows-msvc
# Replace the triple with `native` for formatting/lints/runtime tests.
```
