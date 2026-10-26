# Claude Security results

Whole-repository scan of `/home/user/scap` at revision `ac6c46bd214684a554c7fc8356643ed320f22574` (revision self-reported), mode `scan`, no scope, `medium` effort, started 2026-10-26 10:26 UTC. Headline: no findings survived verification.

## Coverage

The inventory partitioned the tree into three components:

- `scap-capture-engines`: `src/capturer`, `src/main.rs`, `src/lib.rs`
- `scap-targets-frames-utils`: `src/targets`, `src/frame`, `src/utils`
- `ci-release-config`: `.github/workflows`, `Cargo.toml`, `release-plz.toml`

It deliberately skipped `.github/FUNDING.yml` and `.github/banner.gif` (funding metadata and a banner image, no executable logic) and `.vscode` (editor settings, not part of the shipped product). Every top-level directory is accounted for: the completeness check ran and passed (`checked`), and no component was dropped. The run was sized from the tree's 35 tracked files, at roughly 25 files per component, so about two components were requested, with a cap of 24. Thirteen researchers ran and all thirteen returned. Checked against the tracked files, all 26 files inside the components were read to a conclusion, and none is unaccounted for. The 9 files outside every component are the skipped areas above plus root files such as `README.md`, `LICENSE`, `CHANGELOG.md` and `Cargo.lock`.

The researchers' own account names some files they did not read to a conclusion. Every one of them belongs to another component, where its own researchers did read it. The exception is the external `dbus` 0.9.12 crate: its source is not present locally, so it was not checked whether `MatchRule` matches on the well-known sender name. Verification needed one panel run, and no candidate was lost or left unverified.

## Findings

No findings.

Three candidates reached the panel, and all three were rejected 0 of 3:

- **Portal Response signal spoofing** (`src/capturer/engine/linux/portal.rs:287`): a forged reply would need a same-user, unsandboxed process on the session bus. That process gains nothing it does not already have, because scap opens PipeWire under its own credentials.
- **`unwrap` on window titles** (`src/targets/win/mod.rs:25`): could panic if `windows-capture` returns `Err` for an unpaired-surrogate title. That premise could not be confirmed, and the impact is a caller-side panic only.
- **Missing NULL check on `UTF8String`** (`src/targets/mac/mod.rs:41-42`): a real robustness gap, but the input is an OS-supplied display name that no attacker controls.

## What was verified

This report comes from the full medium pipeline: inventory, threat model, per-category research, a breadth sweep, and a three-lens adversarial panel (reachability, impact, defenses). The verification status is the one `render_report.py` stamps from the vote record. Nothing in the repository was executed. "No findings" means the code as read held up, within the coverage described above.
