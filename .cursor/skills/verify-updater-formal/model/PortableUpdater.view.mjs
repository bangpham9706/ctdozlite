export const title = "Portable Updater Transaction (src/updater.rs)";

export const colors = {
  prepare: "blue",
  swap: "orange",
  outcome: "teal",
  recovery: "purple",
  crash: "pink",
};

export const state = (v) => {
  if (v.phase === "idle") return "Ready on original app";
  if (v.phase === "prepared") return "Staged update and backup ready";
  if (v.phase === "replaced") return "Replaced binary, starting new app";
  if (v.phase === "launched") return "New binary running, committing";
  if (v.phase === "rolled_back") return "Original restored, cleaning up";
  if (v.phase === "rollback_err") return "Restore failed, retrying on drop";
  if (v.phase === "crashed") {
    return v.dest === "new" && !v.committed
      ? "Crashed mid-swap, backup retained"
      : "Crashed before or after swap";
  }
  if (v.rollback_failed) return "Exited with backup retained";
  return v.committed ? "Updated to new app" : "Kept original app cleanly";
};

export const group = (v) => {
  if (v.phase === "idle" || v.phase === "prepared") return "prepare";
  if (v.phase === "replaced" || v.phase === "launched") return "swap";
  if (v.phase === "rolled_back" || v.phase === "rollback_err") return "recovery";
  if (v.phase === "crashed") return "crash";
  return v.rollback_failed ? "recovery" : "outcome";
};

export const step = (action) => {
  const labels = {
    PrepareStageFail: "staging write fails",
    PrepareBackupFail: "staging write fails",
    PrepareOk: "stage and backup written",
    AbortOrDropBeforeReplace: "cancelled before swap",
    ReplaceFail: "atomic rename fails",
    ReplaceOk: "rename replaces executable",
    LaunchOk: "new executable launches",
    LaunchFailRollbackOk: "launch fails, restore succeeds",
    LaunchFailRollbackFail: "launch fails, restore fails",
    PanicAfterReplaceDropOk: "panic unwind restores original",
    PanicAfterReplaceDropFail: "panic unwind fails restore",
    DropAfterCommit: "finish cleanup",
    DropAfterRolledBack: "cleanup temp files",
    DropRetryRollbackOk: "drop retry restores original",
    DropRetryRollbackFailRetainsBackup: "drop retry fails, keep backup",
    CrashMidTx: "process killed mid-step",
    Done: null,
  };
  return labels[action] ?? action;
};
