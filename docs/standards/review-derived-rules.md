# Rules derived from external code review

These rules come from every pull request of this repository - open, merged and
closed - reviewed by an automated reviewer (CodeRabbit), so each one is a class
of bug this codebase has already had. Follow them while writing code and check
them before pushing.

## The evidence

Measured over all 136 pull requests (17 open, 82 merged, 37 closed), from 1074
review comments:

| Severity / category | Findings |
| :--- | ---: |
| Minor / Functional Correctness | 380 |
| Major / Data Integrity | 166 |
| Major / Functional Correctness | 94 |
| Major / Security | 54 |
| Major / Stability & Availability | 54 |
| Minor / Data Integrity | 47 |
| Minor / Maintainability & Code Quality | 46 |
| Minor / Stability & Availability | 39 |
| Minor / Security | 18 |
| Critical / Security | 2 |
| others | 8 |

Several titles recur across unrelated PRs ("Use the required test-name
pattern" 4x, "Move these tests into `tests/`" 5x). The rules below generalise
the recurring classes; each names the failure it prevents.

## State: preserve or clear, never leave stale

1. **When an operation ends, an account changes, or a session is replaced,
   every piece of state gets an explicit decision: preserved (with a reason) or
   cleared.** A pending key, a poll cursor, a cached permission, a queued
   attachment - decide. Half-kept state shows another account's data or drops
   the user's.
   *Seen as:* "Clear poll state on account switch and reject stale poll
   results", "Invalidate the legacy key when the operation ends", "Preserve
   queued attachments when closing search".

2. **Async results carry a generation/epoch and stale results are rejected.**
   A translation, a folder selection, a poll answer that arrives after the
   thing it was computed for changed must be dropped, not applied.
   *Seen as:* "Reject stale translation completions", "Discard validation
   results from superseded folder selections".

3. **A cache derived from an entity is invalidated by every mutation of that
   entity.** Search hits, sidebar rows and unread counts included.
   *Seen as:* "Invalidate cached search hits after message mutations",
   "Invalidate the sidebar cache when pin, hide, or thread data change".

4. **After a background result that changes what the UI renders, request a
   repaint.** An idle UI does not poll.
   *Seen as:* "Wake the GUI after each picker completes", "Request a repaint
   when the cached preference changes".

## Data integrity

5. **A checkpoint or cursor advances only after the data it covers is
   committed.** Never write a gap checkpoint past uncommitted rows.
   *Seen as:* "Do not advance the Cloud checkpoint past an uncommitted page",
   "Commit fetched rows and their gap checkpoint atomically", "Failed
   persistence can leave history gaps after a later checkpoint commit".

6. **A failed write inside a transaction rolls it back and reports the
   error.** Never return through `?` leaving a transaction open; never swallow an
   upsert error inside a batch.
   *Seen as:* "Propagate duplicate-row update errors from the batch
   transaction", "Continue rollback if one move-back fails".

7. **Published state is atomic.** Write a temporary file (or directory) and
   rename; never expose a partially written default path.
   *Seen as:* "The writable default path can expose a partially published
   fallback directory", "Snapshot file copies can omit committed history after
   WAL mode is enabled".

8. **Destructive operations (wipe, import, restore) share one lock and honour
   generations**, so a queued write cannot restore what was just wiped and an
   import cannot land in another account.
   *Seen as:* "Prevent queued writes from restoring wiped data",
   "Coordinate history imports with local-data wipes", "Keep phone imports
   bound to the initiating account", "Preserve read-points advanced during the
   import".

9. **A move/import never deletes a source it did not revalidate, and never
   deletes files absent from its plan.**
   *Seen as:* "Revalidate an Identical entry before deleting its source", "Do
   not recursively delete files absent from the plan", "Detect same-filesystem
   moves on Linux and macOS", "Reserve planned destination names when choosing
   KeepBoth names" (all PR #284).

## Security

10. **Secrets are zeroized when derived and never logged or persisted in
    clear.** A key copied for later use is a key leaked.
    *Seen as:* "Zeroize the derived backup AES key".

11. **Every path from an external source is validated before use**:
    canonicalize aliases, reject a destination that is the source, refuse to
    follow or overwrite through a symlink, and keep the checked directory and
    the used directory identical.
    *Seen as:* "Reject destination subtrees that alias the source", "A custom
    download folder can receive attachments in a directory other than the one
    checked", "Create the temporary copy with an exclusively owned filename".

12. **User-supplied content is never sent to private-network destinations**
    (the classic SSRF through a forwarded photo or link).

13. **A value interpolated into a script, shell or AppleScript string is
    escaped for that language.**
    *Seen as:* "Escape the temporary path in the AppleScript string".

14. **Permission and restriction checks run on fresh data** - before the
    action and again after an account switch.

## Stability and resources

15. **Every queue and buffer has a bound, and the cap is enforced before the
    append, not after.** Overflow is reported, never silently dropped.
    *Seen as:* "Bound the macOS frame queue before the pipe write", "Enforce
    the diagnostic byte cap before appending a character", "A page-cap stop can
    silently drop older cloud history".

16. **Every wait on an external service is bounded** (timeout on D-Bus, HTTP,
    thread joins) and retried with backoff; bookkeeping that can panic is made
    panic-safe.

17. **Blocking work (disk, network, validation, persistence) runs off the UI
    thread.**
    *Seen as:* "Move folder validation off the UI thread", "Persist the
    validated download directory off the UI thread", "Move clipboard image
    reading and PNG saving off the UI thread".

## Errors and input

18. **A fallible operation is either handled or reported - never silently
    discarded.** `let _ =` is only acceptable for best-effort cleanup, with a
    comment saying why.
    *Seen as:* "Report folder-opening failures", "Log failed banner-mark
    writes, because a silent failure leaves the saved mark stale", "Report
    failures from the detached updater".

19. **Empty or whitespace-only input is treated as absent** and takes the
    fallback path.
    *Seen as:* "Treat an empty or whitespace-only `link_url` as absent when
    forwarding", "Skip empty phone values when selecting the fallback".

## Tests and documentation

20. **New behaviour gets a test that fails before the change**, and the test
    drives the changed path itself (the fallback, the error branch), with
    deterministic inputs - never two live snapshots compared with each other.

21. **Tests live in `tests/` as `<area>_regressions.rs` (or
    `_integration.rs`), not in `src/` modules** - see
    `docs/standards/testing-and-fixtures.md`.

22. **Comments are English, user-facing strings Vietnamese; new public items
    carry rustdoc** (with `# Errors` for `Result`) - see
    `docs/standards/code-comment-taxonomy.md`.

## Answering a review

23. **Every finding gets an answer with evidence.** Fix it if it is still
    valid; otherwise say which line shows why it no longer applies. Never
    silently ignore one, and never claim a fix without the test or command
    output that proves it.
