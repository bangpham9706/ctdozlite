---- MODULE PortableUpdater ----
(*
 * Formal model of the portable self-update transaction in `src/updater.rs`
 * (`PreparedInstall`, `DeferredPortableInstall`, `prepare_install`, `finish`,
 * `rollback`, `Drop for PreparedInstall`, and `install_release`).
 *
 * Sync commit: 751da28
 *)

EXTENDS TLC

VARIABLES
    phase,           \* {"idle", "prepared", "replaced", "launched", "rolled_back", "rollback_err", "dropped", "crashed"}
    stage,           \* {"absent", "new"}
    backup,          \* {"absent", "original"}
    dest,            \* {"original", "new"}
    installed,       \* BOOLEAN (`PreparedInstall.installed`)
    committed,       \* BOOLEAN (`PreparedInstall.committed`)
    launch_outcome,  \* {"none", "ok", "fail"}
    rollback_failed  \* BOOLEAN

vars == <<phase, stage, backup, dest, installed, committed, launch_outcome, rollback_failed>>

Init ==
    /\ phase = "idle"
    /\ stage = "absent"
    /\ backup = "absent"
    /\ dest = "original"
    /\ installed = FALSE
    /\ committed = FALSE
    /\ launch_outcome = "none"
    /\ rollback_failed = FALSE

TypeOK ==
    /\ phase \in {"idle", "prepared", "replaced", "launched", "rolled_back", "rollback_err", "dropped", "crashed"}
    /\ stage \in {"absent", "new"}
    /\ backup \in {"absent", "original"}
    /\ dest \in {"original", "new"}
    /\ installed \in BOOLEAN
    /\ committed \in BOOLEAN
    /\ launch_outcome \in {"none", "ok", "fail"}
    /\ rollback_failed \in BOOLEAN

PrepareStageFail ==
    /\ phase = "idle"
    /\ phase' = "dropped"
    /\ stage' = "absent"
    /\ backup' = "absent"
    /\ dest' = "original"
    /\ installed' = FALSE
    /\ committed' = FALSE
    /\ launch_outcome' = "none"
    /\ rollback_failed' = FALSE

PrepareBackupFail ==
    /\ phase = "idle"
    /\ phase' = "dropped"
    /\ stage' = "absent"
    /\ backup' = "absent"
    /\ dest' = "original"
    /\ installed' = FALSE
    /\ committed' = FALSE
    /\ launch_outcome' = "none"
    /\ rollback_failed' = FALSE

PrepareOk ==
    /\ phase = "idle"
    /\ phase' = "prepared"
    /\ stage' = "new"
    /\ backup' = "original"
    /\ UNCHANGED <<dest, installed, committed, launch_outcome, rollback_failed>>

AbortOrDropBeforeReplace ==
    /\ phase = "prepared"
    /\ phase' = "dropped"
    /\ stage' = "absent"
    /\ backup' = "absent"
    /\ UNCHANGED <<dest, installed, committed, launch_outcome, rollback_failed>>

ReplaceFail ==
    /\ phase = "prepared"
    /\ phase' = "dropped"
    /\ stage' = "absent"
    /\ backup' = "absent"
    /\ UNCHANGED <<dest, installed, committed, launch_outcome, rollback_failed>>

ReplaceOk ==
    /\ phase = "prepared"
    /\ phase' = "replaced"
    /\ dest' = "new"
    /\ stage' = "absent"
    /\ installed' = TRUE
    /\ UNCHANGED <<backup, committed, launch_outcome, rollback_failed>>

LaunchOk ==
    /\ phase = "replaced"
    /\ phase' = "launched"
    /\ launch_outcome' = "ok"
    /\ committed' = TRUE
    /\ UNCHANGED <<stage, backup, dest, installed, rollback_failed>>

LaunchFailRollbackOk ==
    /\ phase = "replaced"
    /\ phase' = "rolled_back"
    /\ launch_outcome' = "fail"
    /\ dest' = "original"
    /\ backup' = "absent"
    /\ installed' = FALSE
    /\ UNCHANGED <<stage, committed, rollback_failed>>

LaunchFailRollbackFail ==
    /\ phase = "replaced"
    /\ phase' = "rollback_err"
    /\ launch_outcome' = "fail"
    /\ rollback_failed' = TRUE
    /\ UNCHANGED <<stage, backup, dest, installed, committed>>

PanicAfterReplaceDropOk ==
    /\ phase = "replaced"
    /\ phase' = "dropped"
    /\ dest' = "original"
    /\ backup' = "absent"
    /\ stage' = "absent"
    /\ installed' = FALSE
    /\ rollback_failed' = FALSE
    /\ UNCHANGED <<committed, launch_outcome>>

PanicAfterReplaceDropFail ==
    /\ phase = "replaced"
    /\ phase' = "dropped"
    /\ rollback_failed' = TRUE
    /\ UNCHANGED <<stage, backup, dest, installed, committed, launch_outcome>>

DropAfterCommit ==
    /\ phase = "launched"
    /\ phase' = "dropped"
    /\ stage' = "absent"
    /\ backup' = "absent"
    /\ UNCHANGED <<dest, installed, committed, launch_outcome, rollback_failed>>

DropAfterRolledBack ==
    /\ phase = "rolled_back"
    /\ phase' = "dropped"
    /\ stage' = "absent"
    /\ backup' = "absent"
    /\ UNCHANGED <<dest, installed, committed, launch_outcome, rollback_failed>>

\* Drop::drop calls self.rollback() again after finish() reported a rollback error.
DropRetryRollbackOk ==
    /\ phase = "rollback_err"
    /\ phase' = "dropped"
    /\ dest' = "original"
    /\ backup' = "absent"
    /\ stage' = "absent"
    /\ installed' = FALSE
    /\ rollback_failed' = FALSE
    /\ UNCHANGED <<committed, launch_outcome>>

\* If rollback fails again in Drop::drop, Drop returns early and retains backup for recovery.
DropRetryRollbackFailRetainsBackup ==
    /\ phase = "rollback_err"
    /\ phase' = "dropped"
    /\ UNCHANGED <<stage, backup, dest, installed, committed, launch_outcome, rollback_failed>>

CrashMidTx ==
    /\ phase \in {"prepared", "replaced", "launched", "rolled_back", "rollback_err"}
    /\ phase' = "crashed"
    /\ UNCHANGED <<stage, backup, dest, installed, committed, launch_outcome, rollback_failed>>

Done ==
    /\ phase \in {"dropped", "crashed"}
    /\ UNCHANGED vars

Next ==
    \/ PrepareStageFail
    \/ PrepareBackupFail
    \/ PrepareOk
    \/ AbortOrDropBeforeReplace
    \/ ReplaceFail
    \/ ReplaceOk
    \/ LaunchOk
    \/ LaunchFailRollbackOk
    \/ LaunchFailRollbackFail
    \/ PanicAfterReplaceDropOk
    \/ PanicAfterReplaceDropFail
    \/ DropAfterCommit
    \/ DropAfterRolledBack
    \/ DropRetryRollbackOk
    \/ DropRetryRollbackFailRetainsBackup
    \/ CrashMidTx
    \/ Done

\* Every reachable state keeps either the original binary, a launch-committed update, or a backup copy.
RecoveryAlwaysPossible ==
    (dest = "original") \/ (backup = "original") \/ (committed /\ dest = "new")

\* `committed` is never set unless `dest` holds `"new"` and `launch` succeeded.
NoUnlaunchedCommit ==
    committed => (launch_outcome = "ok" /\ dest = "new")

\* Failed rollback upon Drop never deletes the backup copy needed for manual recovery.
RollbackFailureRetainsBackup ==
    (phase \in {"rollback_err", "dropped"} /\ rollback_failed) => backup = "original"

\* Normal completion leaves no staging or backup leftovers and consistent destination binary.
CleanDropNoOrphans ==
    (phase = "dropped" /\ ~rollback_failed) =>
        /\ stage = "absent"
        /\ backup = "absent"
        /\ ((committed /\ dest = "new") \/ (~committed /\ dest = "original"))

====
