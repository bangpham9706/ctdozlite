# Native video capture

Native camera discovery and RGB capture isolated in a same-executable helper.

A killed helper releases blocking driver reads before its owned pipe reader is
joined.

The host executable must call `run_helper_if_requested` before normal startup
and honour its result:

- `Ok(false)` — not a helper invocation; continue normal startup.
- `Ok(true)` — helper work finished; exit successfully so the parent sees EOF.
- `Err` — helper failed; exit with a failure status and report the error.

Continuing startup after `Ok(true)` keeps stdout open and can make the parent
time out even though discovery succeeded.

Run `cargo test --locked --manifest-path crates/native-video-capture/Cargo.toml`.

On Ubuntu, the locked V4L2 dependency generates bindings at build time and
needs `pkg-config`, `clang`, and `libclang-dev` (the CI workflow installs
these): `sudo apt-get install pkg-config clang libclang-dev`.

## Platform notes

`nokhwa 0.10.11` misreports capture modes on macOS (inverted filter in
`compatible_camera_formats`), Windows (mode enumeration stops after two
distinct frame formats), and Linux (`nokhwa-bindings-linux` pre-applies a
driver default chosen from an enumeration that drops discrete intervals with
a non-1 numerator and mishandles stepwise sizes and intervals). Capture
therefore reads the complete native mode list directly — through
`nokhwa-bindings-macos` / `nokhwa-bindings-windows`, or `v4l` ioctls on Linux —
and constructs the camera with `RequestedFormatType::Exact`, so no driver
default mode is applied before the chosen mode.
