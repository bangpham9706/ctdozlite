# add-contact-qr capture note

- Base: `4db7afb` (branch `feat/wt-contacts-cap-qr`)
- Status: **blocked** (capture-gated). Implementation attempted: **false**.
- Files changed by this slice: this note only. `Cargo.toml` untouched.

## Search performed (evidence sources checked)

1. `re-notes/**` in this worktree: absent on the base. The other contacts
   capture lanes on disk (`wt-contacts-cap-inbox`, `-safety`, `-groupmgmt`,
   `-community`, `-boardcreate`) contain no QR mentions.
2. `docs/re-notes/**` (the historical note tree): every QR reference is
   login-only - `01_login.md` (§5.2 reqqr), `03_progress_audit.md`,
   `04_session_fix.md`, `05_message_store.md` (`qr.png`). No contact-QR
   payload, parser or sample.
3. `src/**`: the only QR code is login QR - `src/qr.rs` (`QrLogin`),
   `src/gui/worker.rs:1075` (renders the login QR with the `qrcode` crate).
   `src/gui/modals.rs:3513` is only the privacy checkbox
   `ui.checkbox(&mut self.settings.friend_src_qr, "Mã QR của tôi")`
   (search/friend source toggle, no payload handling).
4. Git history: `git log --all --name-only | sort -u | grep -i qr` yields only
   `src/bin/test_qr_tag.rs`, `src/qr.rs`, `tests/call_ui_and_qr_regressions.rs`.
   No branch tip has any add-contact QR code.
5. Official web bundle snapshot (present in history at commit `34ac1c2`):
   `web-bundle/default-embed-render.js` exports
   `FRIEND_REQUEST_SRC_QR_CODE` (a friend-request source enum) - it proves QR
   is a friend-request source in the official client, but the bundle contains
   **no payload parser or sample**. Its only QR-related string literals are
   that enum and a static eKYC image URL.

## (a) QR payload text format - NOT EVIDENCED

No add-contact QR sample or parser exists in the tree or in any branch
history. The only evidenced QR payload shape is the **login** QR, which is
unrelated to adding a contact:

> `src/qr.rs` (`QrLogin` doc comment, live capture 2026-10-20):
> `qr_cnt = "http://zaloapp.com/qr/l?tk=zaloqr:v2_<redacted>"`
> (`qr_payload` = what the QR encodes; the token tail is redacted here and
> must never be copied into a note).

Do not reuse or "adapt" the login payload for contacts - different flow.

## (b) Existing uid resolution path - EVIDENCED, to reuse unchanged

`src/gui/worker.rs:7507-7534` (`WorkerCmd::CheckFriendStatus { user_id }`):

> `if let Ok((status, is_oa)) = crate::chat::check_friendship_or_oa(&s, &user_id).await`
> ... `GuiEvent::FriendStatusChecked { user_id, status, online: online_opt, is_oa }`

`src/chat.rs:11191`:

> `pub async fn check_friendship_or_oa(s: &Session, fid: &str) -> Result<(FriendshipStatus, bool)>`
> - calls `check_friendship_status` (`/api/friend/reqstatus`, cmd `11430`, `src/chat.rs:11185`),
> - for `Stranger`, checks mini-profile OA type.

Wiring facts:
- `WorkerCmd::CheckFriendStatus { user_id }` is defined at `src/gui/worker.rs:810`.
- It is a local/in-process command: `src/ipc.rs:1020-1052` lists it in
  `worker_cmd_to_wire`'s "In-process commands (outside the M1 allowlist)"
  arm (returns `None`), and `GuiEvent::FriendStatusChecked` is likewise in the
  local-only list at `src/ipc.rs:642`. So a decoded QR uid can be sent through
  the existing command with no new wire/endpoint/param at all.

## (c) Name-search / suggestions - NOT EVIDENCED

No name-search or suggestion API exists in `src/chat.rs`; the only user
lookup is `find_user_by_phone` (`src/chat.rs:11434`). Contacts search in the
GUI is a local filter over already-loaded threads. No separate capture
exists, so a search/suggestions UI would be claiming unsupported behaviour.

## Dependency decision (recorded before touching Cargo.toml)

Image decode needs a QR decoder crate on top of the existing `image = 0.25`
dependency (`Cargo.toml:39`, already in the lockfile).

- Candidates considered: `rqrr`, `quircs` (pure Rust).
- In-environment resolvability: **fails**. The local cargo registry cache has
  `image-0.25.x` but no QR-decoder crate. Proof:

  > `cargo metadata --offline` in a scratch manifest with `rqrr = "0.9"`:
  > `no matching package named 'rqrr' found ... location searched: crates.io index`
  > same result for `quircs = "0.3"`.

- System alternative: this Linux box has `libzbar.so.0` at runtime, but no
  `zbar.h` header and no cached bindings crate; a raw FFI dependency on a
  Linux-only system library is not portable to the macOS/Windows targets this
  client builds for.
- Size/license: cannot be verified in-environment because the crate source is
  not present (`rqrr`/`quircs` license text unavailable offline).
- Decision: `Cargo.toml` stays untouched; the image-decode sub-step is
  `blocked_on` with the dep plan below.

## Capture plan (to unblock)

1. **Payload text format**: on official Zalo PC (or mobile), open the profile
   card -> "Mã QR của tôi", decode the displayed QR with a second device and
   record the exact text with the uid/token tail redacted. Repeat with a
   second account to confirm the shape (prefix + uid field).
2. **Request produced by scanning**: scan the QR from the official mobile app
   while capturing traffic (mitmproxy method in `docs/re-notes/capture.md`),
   and record the friend-request endpoint, params and `src` value that maps to
   `FRIEND_REQUEST_SRC_QR_CODE`. No params may be guessed.
3. **Image decode dep**: either make a QR-decoder crate resolvable offline
   (vendor it or seed the registry cache), then record version, size and
   license and add it with `Cargo.lock` in the same commit; or drop the
   image-decode sub-step.
4. **Name search**: separate capture of the official name-search/suggestions
   API before any UI is added.

## Blocked sub-steps

| Sub-step | Status | blocked_on |
| --- | --- | --- |
| 1. Pasted QR payload text -> uid -> `CheckFriendStatus` | blocked_on | evidenced contact-QR payload format (none in tree) |
| 2. Pasted/dropped QR image decoded daemon-side | blocked_on | QR decoder crate not resolvable offline; dep decision above |
| 3. Name search / suggestions UI | blocked_on | separate name-search capture (none in tree) |
