# Rules derived from external code review

Every rule here comes from a real finding an automated reviewer (CodeRabbit) made
on this project's pull requests, so it is a class of bug this codebase has
already had. Follow them while writing code; check them before pushing.

Each rule states the requirement, the finding that caused it, and where it is
enforced or tested.

## Correctness of displayed state

1. **A cached value that the UI renders must wake the UI when it changes.**
   Store the value where the UI reads it, and notify on every change - but stay
   silent while the value is unchanged.
   *Finding:* the OS-theme watcher updated its cache without a repaint, so an
   idle screen kept the old palette. *Enforced by:* `os_theme::set_change_callback`.

2. **Producers that can block run on their own thread, never on the caller's.**
   The first query of a watcher happens on the watcher thread, not while the
   caller awaits it.
   *Finding:* the initial GNOME query ran on the caller's thread.

3. **Read desktop-specific settings only on that desktop.**
   A settings schema can exist off its desktop and hold a value that does not
   reflect the active theme. Check `XDG_CURRENT_DESKTOP` (and the session
   desktop) first; an explicit per-process override (`GTK_THEME`) may still win.
   *Finding:* GNOME preferences were read on non-GNOME desktops.

## External formats and parsing

4. **Enumerate the whole value space of an external format before classifying
   it.** GTK theme names use both `Theme-dark` and `Theme:variant`; a parser
   that only knows one form silently misclassifies the other.
   *Finding:* `Adwaita:dark` was treated as light.

5. **Parse structured command lines instead of splitting on whitespace, and
   compare complete arguments.** `Exec=` values are quoted: `sh -c "echo
   /opt/app"` must not match `/opt/app`, while `"/opt/my app"` must still match.
   *Finding:* the desktop-entry resolver matched a substring inside a quoted
   argument and cached the wrong application id.

## Notification and process lifetime

6. **A notification must outlive the process that sends it.** A one-shot
   command must not post through its own short-lived D-Bus connection: the
   desktop removes the banner when the sender leaves. Keep the app-owned
   connection for the long-lived GUI and use a detached strategy for one-shots.
   *Finding:* the CLI update banner vanished right after the command exit.

7. **Every wait on a possibly wedged service is bounded.** Give D-Bus calls a
   method timeout, and bound the drain at shutdown; never join a thread that
   may sit in an I/O call forever.
   *Finding:* an unbounded drain deadline.

8. **Publish a singleton only after the resource it wraps exists.** If the
   thread (or connection) failed to start, leave the slot empty so the next
   attempt can retry, instead of caching a handle nobody services.
   *Finding:* a failed spawn left `Some(Notifier)` with no worker.

## Tests as evidence

9. **New behaviour gets a test that fails before the change.** A test that
   passes on the old code proves nothing.
   *Finding:* no regression test reached the Linux fallback path.

10. **Test the changed path itself.** If the fix is a fallback, the test must
    drive the fallback (e.g. no egui theme signal plus a controlled detector),
    not a neighbouring branch.

11. **Tests use deterministic inputs, never two live snapshots of the same
    detector compared with each other.**
    *Finding:* a test compared two live detector readings.

12. **Tests live in `tests/`, named `<area>_regressions.rs` (or
    `<area>_integration.rs`), not in `src/` modules.** See
    `docs/standards/testing-and-fixtures.md`.

## Answering a review

13. **Every finding gets an answer with evidence.** Fix it if it is still
    valid; otherwise say which line shows why it no longer applies. Never
    silently ignore one, and never claim a fix without the test or command
    output that proves it.
