# Self-hosted Linux and native macOS CI

Every push, trusted same-repository pull request, and manual run checks all six
OS/architecture targets. The test/build audit determines where Darwin jobs run:

| Repository | macOS routing reason |
| --- | --- |
| hwid | macOS-only sysctl key test; public API tests exercise OS collection |
| processor | macOS process scanner, user lookup and signature verification tests |
| browser-interface | AppleScript/live browser tests and macOS bundle tests |
| scap | cidre's Objective-C Xcode project requires native xcodebuild |
| desktop | Native dependencies plus system, permissions and hardware probes |
| picon | No macOS tests: keep cargo-zigbuild on Linux |
| cli | Pure Go: keep the Go cross-compiler on Linux |

The Rust libraries' Linux jobs build x86_64/ARM64 Linux and **MSVC** Windows using
the Docker image. It no longer installs Zig or an Apple SDK for these jobs.
Native Linux runs rustfmt, Clippy, default/all-feature tests and doctests.
Windows uses cargo-xwin/clang-cl/lld-link and the Microsoft CRT/SDK, not MinGW.
Cross-built Linux ARM64/Windows tests are linked but not executed.

## The M2 runner

Register an organization runner using the macOS ARM64 runner distribution, with
the standard labels **self-hosted, macOS, ARM64**. Grant it repository access to
**hwid, processor, browser-interface, scap and desktop**. picon/cli/API/web jobs
do not need this runner. Jobs queue until a matching runner is online.

Install full Xcode (not just Command Line Tools: cidre invokes xcodebuild), select
its Developer directory with xcode-select, accept its license, and finish Xcode's
first-launch setup. Keep the active Xcode/SDK version under your control. Rust is
installed by the workflow. The Mac does not need Docker, Zig or downloaded SDKs.

Both Darwin architectures are built against Apple's native SDK. Only the host
**aarch64-apple-darwin** tests and doctests execute. Intel tests are compiled and
linked, not run: Rosetta is not assumed. This does not claim Intel runtime/CPUID
coverage; that needs an Intel Mac or an explicitly managed Rosetta test lane.

Run locally from a repository root with:

```bash
bash .github/ci/check-macos.sh aarch64-apple-darwin
bash .github/ci/check-macos.sh x86_64-apple-darwin
```

## GUI, permissions and test coverage

Use a **dedicated macOS login account**, not your personal browser session.
Run the runner as that user's LaunchAgent/interactive process, not a root or
system daemon. browser-interface tests inspect installed apps, live processes,
profile files and AppleScript browser tabs. Use a logged-in GUI session and
pre-authorize the responsible runner/terminal/test host for Automation/System
Events and the test browsers. No browser is installed or launched by CI; without
installed/running test apps some tests pass with empty results. A green suite is
not proof that every browser was exercised. Do not use personal browsing data.

hwid and processor need no GUI permissions or signing identity for ordinary tests.
scap's current three tests are frame conversion tests, not real screen capture;
its need for Xcode is a build requirement. Actual screen-capture testing needs a
display session and Screen Recording permission, but that coverage is not added
by merely running cargo test. Desktop permission probes can also pass their JSON
shape assertions while reporting denied permissions. See desktop/docs/MACOS_CI.md
for the wider audit and signing distinction.

## Credentials, caches and isolation

processor requires a **CI_REPO_TOKEN** Actions secret: an approved fine-grained
PAT for ExamWatcher/api with Contents read-only. The ordinary GITHUB_TOKEN cannot
read a different private repository. Store the PAT as a repository secret or an
organization secret restricted to the consuming repository. Do not commit it.
The native helper is process-local and never modifies the Mac user's Git config
or stores credentials in Git URLs. It resets inherited keychain/gh helpers before
adding the CI token, preventing personal credentials from taking precedence.
Desktop needs its existing TEST secret (or CI_REPO_TOKEN) with access to all of
its private Git dependencies. Processor/desktop Mac jobs verify API Contents
access before Rust/frontend setup so invalid tokens fail quickly and clearly.

Every Mac job uses private RUSTUP_HOME/CARGO_HOME directories under RUNNER_TEMP,
scoped to its runner agent, repository, job role and target. Each runner agent
executes one job at a time; paths stay stable across runs for Cargo cache reuse.
Rustup never updates the login user's ~/.rustup or edits shell profiles. This prevents concurrent repository runners sharing a
macOS account from corrupting one another's Rust components. A separate v4 cache
restores private rustup/toolchains by target and nightly date, following
nightly automatically without re-uploading identical toolchains every commit.

`actions/cache@v4` caches Cargo registry/git downloads and compiled target output.
Native macOS keys separate each architecture and include Rust, active Apple SDK,
manifest/lockfile/script fingerprints and commit, with incremental restore keys.
Linux additionally caches xwin SDK/CRT downloads. Each Linux job runs on its own
disposable VM, so the toolchain image is shared through GHCR
(ghcr.io/examwatcher/<repo>/rust-ci), tagged by the Dockerfile and the
rustlang/rust:nightly-trixie-slim digest; the prepare job builds and pushes it only when that tag
is missing.
Only the selected build caches are saved, never source copies or PAT helpers.
Tracked Cargo.lock files are enforced with --locked. Actions use version tags.

Fork pull requests are skipped on these persistent runners. Review outside code
and workflow changes before allowing it onto trusted branches. Never use
pull_request_target to run fork code with secrets. Limit write access and runner
repository access: the label guard is routing, not a sandbox. Keep the M2 online,
on power, and awake during work; GUI tests additionally need a logged-in session.
