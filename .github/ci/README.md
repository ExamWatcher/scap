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
Linux ARM64 tests run in the same job under `qemu-aarch64`. Windows tests are linked
but not executed: this public repository has no Windows VM pool of its own.

## The macOS VMs

macOS jobs run in disposable Intel macOS VMs on our own server, label
**ci-examwatcher-macos-x64**; Linux jobs in its disposable Linux VMs, label
**ci-examwatcher-x64**. The M2 laptop these jobs once used is gone.

Rust is installed by the workflow; Xcode is part of the VM image.

Both Darwin architectures are built against Apple's native SDK. Only the host
**x86_64-apple-darwin** tests and doctests execute. ARM64 tests are compiled and
linked, not run: that needs an Apple Silicon Mac.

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
disposable VM, so each builds the toolchain image itself (a few minutes)
instead of sharing it through a registry.
Only the selected build caches are saved, never source copies or PAT helpers.
Tracked Cargo.lock files are enforced with --locked. Actions use version tags.

Fork pull requests are skipped. Review outside code
and workflow changes before allowing it onto trusted branches. Never use
pull_request_target to run fork code with secrets. Limit write access and runner
repository access: the label guard is routing, not a sandbox.
