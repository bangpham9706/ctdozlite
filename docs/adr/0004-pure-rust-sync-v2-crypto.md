# ADR-0004: Pure-Rust Sync V2 Cryptography

- **Status:** accepted
- **Date:** 2026-12-08
- **Deciders:** ctdozlite maintainers

## Context

`ctdozlite`'s PC-phone message synchronization (Sync V2) currently delegates cryptographic operations to an external Zalo PC WebAssembly module (`libzproto_wasm_bg.*.wasm`) executed through `wasmtime` (`src/zproto_host.rs`). Requiring users to supply a proprietary third-party `.wasm` binary breaks out-of-the-box Sync V2 on Linux, macOS, and Windows, prevents redistributing a self-contained native client, and adds runtime fragility when the binary is missing.

Static reverse-engineering analysis of `ZaloPC/reference_src` (`shared-worker.0cd2e653e67efaa4bf4b.js` and `libzproto_wasm_bg` call-sites) together with golden-vector verification (`GV-055` / `GV-056`) establishes the exact cryptographic wire contract required by Zalo Mobile for Sync V2 (documented in `docs/re-notes/45_phone_sync_v2_protocol.md`). Under the repository cryptographic guardrails (`AGENTS.md`), introducing or replacing cryptographic primitives requires an ADR, constant-time secret comparisons, OS CSPRNG randomness, explicit key zeroization, dependency justification, and known-answer tests.

## Decision

We implement the Sync V2 cryptographic protocol directly in pure Rust (`src/sync_v2_crypto.rs`) as the default provider behind a `SyncV2Crypto` abstraction, and demote `ZprotoHost` (`wasmtime`) to an optional diagnostic and parity-testing fallback (activated only when a local `.wasm` is explicitly configured, e.g. via `CTDOZLITE_ZPROTO_WASM`).

The pure-Rust implementation matches `libzproto_wasm_bg` byte-for-byte across the following components:

1. **Identity and Ephemeral Keys (`SyncCurveKeyPair`):** Clamped X25519 keys generated via OS CSPRNG (`getrandom::fill` on `getrandom 0.3`). Public keys are serialized as `0x05 || 32-byte u-coordinate` (33 bytes) to stay byte-compatible with existing `accounts/<uin>/sync_identity.json` persisted `ik` keys so Zalo Mobile never rejects or crashes on existing accounts. Private key bytes (`priv_key_32`) implement `ZeroizeOnDrop` (`zeroize`) and are never formatted in `Debug` output or error messages.
2. **XEdDSA Signature Verification (`curve25519_verify`):** Signal XEdDSA signature verification over `b"\x06\x03" || session_aad_le || ssk` using `curve25519-dalek` (`default-features = false, features = ["alloc", "zeroize"]`).
3. **AAD Derivation (`derive_chacha_aad_pair`):** Deterministic expansion of `session_aad: u64` via PCG32 (`MULT = 6364136223846793005`, `INC = 11634580027462260723`) followed by ChaCha20 (`chacha20`) with a zero nonce, splitting the first 16 keystream bytes into `([u8; 8], [u8; 8])`.
4. **Metadata Decryption (`decrypt_metadata_cipher`):** Validates `MetadataProto` (`version == 1`, `ssk.len() == 125`, `ssk[32] == 1`), verifies `session_id` in constant time via `subtle::ConstantTimeEq`, executes triple-X25519 Diffie-Hellman, derives symmetric key material via HKDF-SHA256 (`hkdf` + `sha2`) with protocol labels `b"\x01ZaloTrustedSync"` and `b"ZaloSyncKey"`, and decrypts with ChaCha20-Poly1305 (`chacha20poly1305`). Returns `(Sync2SessionRecord, Vec<u8>)`, preserving any non-empty decrypted metadata plaintext (`batchType == 2` embedded payloads) for downstream decompression and persistence.
5. **Message Batch Decryption (`decrypt_message_cipher`):** Parses `salt[0..32] || nonce[32..44] || ct_and_tag[44..]`, derives the per-message key via HKDF-SHA256 with `b"ZaloSyncMsgSecure"`, and decrypts with ChaCha20-Poly1305 using AAD `session_id || session_aad_le || 0x01 || salt`.
6. **Framing and Session Record (`split_sync_v2_frames`, `SessionProto`):** Bounds-checked `[u32 LE len][frame_bytes]` framing and `SessionProto` protobuf encode/decode (`session_id`, `session_key`, `session_aad`).
7. **Key Hygiene and Execution Model:** Ephemeral private keys and derived session keys are zeroized on drop and purged on account switch (`reset_for_account_switch`). All decryption and decompression runs inside `tokio::task::spawn_blocking` owned by the Worker, never on the UI thread (`INV-3`) or async Tokio I/O executor threads.

### Added Dependencies

All five crates are pure-Rust, offline cryptographic primitives with no network behavior:

| Crate | Version | Justification |
| :--- | :--- | :--- |
| `chacha20` | `0.9` | ChaCha20 stream cipher for `derive_chacha_aad_pair`. |
| `chacha20poly1305` | `0.10` | ChaCha20-Poly1305 AEAD for `MetadataProto` and `MessageCipher`. |
| `curve25519-dalek` | `4` (`default-features = false`, `alloc`, `zeroize`) | Curve25519/Edwards arithmetic for triple-X25519 DH and Signal XEdDSA verification. |
| `hkdf` | `0.12` | RFC 5869 HKDF-SHA256 key derivation (`ZaloSyncKey`, `ZaloSyncMsgSecure`). |
| `subtle` | `2.6` | Constant-time equality checks for `session_id` and backup checksums. |

## Consequences

- **Positive:** Sync V2 works out of the box on Linux, macOS, and Windows with no external proprietary `.wasm` file; all cryptographic operations are auditable pure Rust with explicit `zeroize` and constant-time checks; CI can run deterministic known-answer tests (`GV-055` / `GV-056`) without third-party binaries.
- **Negative:** Upstream protocol changes in `libzproto_wasm_bg` require updating `src/sync_v2_crypto.rs` and regenerating sanitized test vectors; `Cargo.lock` gains five cryptographic crates.
- **Follow-ups:**
  - Implement `src/sync_v2_crypto.rs` and expose the `ZprotoHost` fallback seam in `src/zproto_host.rs`.
  - Add golden-vector (`GV-055` / `GV-056`) and tamper-rejection regression tests under `tests/sync_v2_crypto_regressions.rs`.
  - Audit dependencies with `cargo audit` prior to release.

## Alternatives Considered

| Option | Why rejected |
| :--- | :--- |
| Keep `wasmtime` + external `libzproto_wasm_bg.*.wasm` as mandatory runtime dependency | Requires users to locate and copy a proprietary binary from Zalo Desktop; fails out of the box on Linux and macOS. |
| Vendor `libzproto_wasm_bg.*.wasm` inside the repository | Proprietary third-party binary cannot be redistributed in this repository and violates supply-chain auditability. |
| Rely exclusively on Sync V1 mobile backup containers | V1 lacks conversation discovery and incremental `from`/`to` cursors, transfers larger monolithic archives, and is legacy compared to Sync V2. |
