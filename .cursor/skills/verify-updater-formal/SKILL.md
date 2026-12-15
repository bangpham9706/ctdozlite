---
name: verify-updater-formal
description: Formal TLA+ verification of the portable self-update transaction in `src/updater.rs` (`PreparedInstall`, `DeferredPortableInstall`, `prepare_install`, `finish`, `rollback`, and `Drop`). Use when touching `src/updater.rs` or rollback/staging logic, or when checking updater safety invariants across failures and crashes.
---

# Formal Verification: Portable Updater Transaction (`src/updater.rs`)

Exhaustively checks every execution, rollback, unwind, and crash ordering of the portable binary swap in `src/updater.rs` using TLA+ and TLC (run via the pstack `/statechart` skill).

## Properties Verified

- **Type safety (`TypeOK`):** Every modeled file slot (`stage`, `backup`, `dest`) and transaction flag stays in its valid domain.
- **Original binary or backup always recoverable (`RecoveryAlwaysPossible`):** Harm avoided: a failed update or crash never leaves the user with neither a valid executable nor a backup of the original binary (`dest = "original" \/ backup = "original" \/ (committed /\ dest = "new")`).
- **No commit without launch (`NoUnlaunchedCommit`):** Harm avoided: the updater never marks a replacement `committed` before the new executable has both replaced the destination and returned `Ok` from `launch`.
- **Failed rollback keeps the backup (`RollbackFailureRetainsBackup`):** Harm avoided: when `rollback` fails during `finish` and again during `Drop`, `Drop` returns early without deleting `backup`, preserving recovery on disk.
- **No orphaned staging files after clean exit (`CleanDropNoOrphans`):** Harm avoided: clean completion (success, abort, or successful rollback) removes both `stage` and `backup` while leaving `dest` consistent with `committed`.
- **No deadlock in active transaction states:** Active states always progress to `"dropped"` or `"crashed"` (with explicit terminal `Done` stuttering).

## Coverage & Sync Record

- **Last confirmed commit:** `f8c797f` (`origin/main`)
- **Covered files & symbols:**
  - `src/updater.rs` (lines 258–417):
    - `DeferredPortableInstall::{launch_and_finish, abort}`
    - `stage_portable_release`
    - `PreparedInstall::{finish, rollback}`
    - `Drop for PreparedInstall`
    - `prepare_install`
    - `install_release`
- **Model files (relative to this skill folder):**
  - `model/PortableUpdater.tla`
  - `model/PortableUpdater.cfg`
  - `model/PortableUpdater.view.mjs`

Whenever `src/updater.rs` lines 258–417 change, re-verify this model against the updated code (or update the model via `/maintain-formal-verification-skill`) before bumping the sync commit above.

## Scope, Bounds, and Assumptions

- Models a **single portable update transaction** (`portable = true`) starting from an existing original binary (`dest = "original"`). Non-portable installer installs where `dest` may initially be absent (`backup = None`) are out of scope.
- Assumes OS `fs::rename` is atomic within the same directory (`staging_file` creates siblings beside `destination`).
- Assumes the SHA-256 verification and PE/Mach-O/ELF magic checks in `verify_asset_integrity` already ran before `prepare_install`.
- Abstracts filesystem/launch error causes into success/failure outcomes rather than modeling Windows file-lock errno details.
- Passing TLC proves these invariants hold across every interleaving of the modeled steps, **not** that the code's broader specification matches owner intent.

## How to Run the Check

1. Invoke the pstack `/statechart` skill on `model/PortableUpdater.tla` with `--view model/PortableUpdater.view.mjs` and point `--out` at a fresh directory outside the repository (e.g. under `%TEMP%`).
2. Read the result with `/statechart`:
   - **Pass (`exit 0`):** inspect `chart.mmd` and confirm the state transitions still match `src/updater.rs`.
   - **Counterexample (`exit 1`):** `/statechart` writes the shortest broken trace in plain English in `report.md` and highlights failing states in `chart.mmd`.
3. **Real bug vs modeling error:** Open `src/updater.rs:258-417` and trace the numbered steps in `report.md` against `prepare_install`, `finish`, `rollback`, and `Drop`. If the code itself allows the bad path, fix `src/updater.rs` (never weaken the TLA+ invariant). If `src/updater.rs` changed intentionally and safely, update `model/PortableUpdater.tla` / `model/PortableUpdater.view.mjs` to match and advance `Last confirmed commit` after re-verifying.

## Prove Ability to Fail (Regression Gate Check)

To verify the model actually catches a dropped safety guard (such as removing `if self.rollback().is_err() { return; }` in `Drop for PreparedInstall`), copy `model/` to a scratch temp directory, drop the early return guard in `DropRetryRollbackFailRetainsBackup` so `backup' = "absent"`, and run `/statechart` into a fresh scratch output dir — it must exit `1` and report a counterexample breaking `RollbackFailureRetainsBackup` and `RecoveryAlwaysPossible`.
