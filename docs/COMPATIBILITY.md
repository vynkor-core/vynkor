# SDK ↔ kernel compatibility

One place for "which plugin SDK works with which kernel". Update this file
whenever `PROTOCOL_VERSION` (vynkor-wire), `MIN_SUPPORTED_PROTOCOL_VERSION`
(`src/ipc/protocol/mod.rs`) or an SDK release changes.

## How compatibility is decided

- **Protocol version.** A plugin declares `PluginRegister.protocol_version`
  (`major.minor`). The kernel accepts
  `[MIN_SUPPORTED_PROTOCOL_VERSION, vynkor_wire::PROTOCOL_VERSION]`, and also
  a *newer minor of the same major* (logged as a warning): minors are
  additive under the proto's `reserved` rule and unknown fields are skipped.
  A different major, a version below the minimum, or a malformed string is
  rejected with `ERR_PROTOCOL_MISMATCH` (CD-06,
  `src/ipc/protocol/helpers.rs::check_protocol_version`).
- **Empty `protocol_version`** is accepted as a legacy plugin (≥ 1.5, since
  the field shipped after it). SDKs released before 2026-11-30 send it
  empty, so for them the check above does not run (see the table).
- **Codec behavior** (framing, compression, fragmentation, MAC, protobuf
  encoding) is pinned by vynkor-wire's golden frames
  (`testdata/golden_frames.json`), which the Rust crate generates and the C++
  and Python SDKs run in CI.
- **Install-time kernel range.** Separate from the wire protocol: a plugin's
  registry entry can carry `min_kernel_version` / `max_kernel_version`, which
  `vynm` checks before installing (`docs/PLUGIN_REGISTRY_SCHEMA.md`).

## Kernel

| Kernel | vynkor-wire | Protocol spoken | Accepts |
|---|---|---|---|
| `vyn` 0.1.3 (tag `v0.1.3`) | 0.0.4 | 1.7 | 1.5 – 1.7, newer 1.x minors, empty |
| `vyn` 0.1.4 (tag `v0.1.4`) | 0.0.5 | 1.8 | 1.5 – 1.8, newer 1.x minors, empty |
| `vyn` 0.1.5 (tag `v0.1.5`) | 0.0.5 | 1.8 | 1.5 – 1.8, newer 1.x minors, empty |
| `vyn` 0.1.6 (tag `v0.1.6`) | 0.0.6 | 1.9 | 1.5 – 1.9, newer 1.x minors, empty |
| `vyn` 0.1.7 (tag `v0.1.7`) | 0.0.6 | 1.9 | 1.5 – 1.9, newer 1.x minors, empty |
| `vyn` 0.1.8 (tag `v0.1.8`) | 0.0.6 | 1.9 | 1.5 – 1.9, newer 1.x minors, empty |
| `vyn` 0.1.9 (tag `v0.1.9`) | 0.0.6 | 1.9 | 1.5 – 1.9, newer 1.x minors, empty |
| `vyn` 0.1.10 (tag `v0.1.10`) | 0.0.6 | 1.9 | 1.5 – 1.9, newer 1.x minors, empty |
| `vyn` 0.1.11 (tag `v0.1.11`) | 0.0.6 | 1.9 | 1.5 – 1.9, newer 1.x minors, empty |
| `vyn` 0.1.12 (tag `v0.1.12`) | 0.0.8 | 1.10 | 1.5 – 1.10, newer 1.x minors, empty |
| `vyn` 0.1.13 (tag `v0.1.13`) | 0.0.8 | 1.10 | 1.5 – 1.10, newer 1.x minors, empty |
| `vyn` 0.1.14 (tag `v0.1.14`) | 0.0.8 | 1.10 | 1.5 – 1.10, newer 1.x minors, empty |
| `vyn` 0.1.15 (tag `v0.1.15`) | 0.0.8 | 1.10 | 1.5 – 1.10, newer 1.x minors, empty |
| `vyn` 0.1.16 (tag `v0.1.16`) | 0.0.8 | 1.10 | 1.5 – 1.10, newer 1.x minors, empty |
| `vyn` 0.1.17 (tag `v0.1.17`) | 0.0.8 | 1.10 | 1.5 – 1.10, newer 1.x minors, empty |
| `vyn` 0.1.18 (tag `v0.1.18`) | 0.0.8 | 1.10 | 1.5 – 1.10, newer 1.x minors, empty |
| `vyn` 0.1.19 (tag `v0.1.19`), `develop` | 0.0.8 | 1.10 | 1.5 – 1.10, newer 1.x minors, empty |

vynkor-wire 0.0.5 (published 2026-12-01) carries protocol 1.8 —
permissions 20–24 (wifi, bluetooth, input, camera, hotkey) — and moves the
Rust API to prost 0.14; framing and encoding are unchanged. A kernel only
accepts plugins declaring the new permissions once it is built against it,
so `wifi`, `bluetooth`, `input` (and later webcam/hotkey) need kernel
0.1.4 or newer. vynkor-sdk 0.0.6 and 0.0.7 are built on wire 0.0.5; 0.0.7 makes `recv()` cancel-safe.

vynkor-wire 0.0.6 (published 2026-12-06) carries protocol 1.9 —
`ActionRequest.target_plugin` — and the interface catalog (`stt@1`,
`tts@1`) plus `implements` / `uses` in `plugin.json`. Kernel 0.1.6 routes by
`target_plugin` and the `providers:` / `action_providers:` config; older
kernels ignore the field and keep refusing shared actions. vynkor-sdk 0.0.8
(wire 0.0.6) adds `send_action_to`.

vynkor-wire 0.0.8 (published 2026-12-08) carries protocol 1.10 —
`Event.cursor` and `Subscribe.since` for cross-kernel event streams
(FND-10). Kernel 0.1.12 serves streams and mirrors a client kernel's
`plugin.*` subscriptions over the bridge; both sides of a bridge need
0.1.12 for replay after reconnect (an older host still delivers live
events, without replay). Plugins never set or see either field.
vynkor-sdk 0.0.9 is built on wire 0.0.8, with no API change.

## SDKs

| SDK | Released | Wire / proto | Sends `protocol_version` | Golden frames in CI |
|---|---|---|---|---|
| Rust `vynkor-sdk` | 0.0.9 (crates.io) | vynkor-wire 0.0.8 → 1.10 | yes (0.0.6; 0.0.5 sends it empty) | via vynkor-wire |
| C++ `vynkor-sdk-cpp` | 0.0.1 (tag; build from source) | vendored proto 1.10 on `main` (#21) | from `main` after 0.0.1 (#12) | yes (#11) |
| Python `vynkor-sdk-python` | 0.0.4 (`pyproject.toml`; install from git) | vendored proto 1.10 on `main` (#20) | from `main` after 0.0.3 (#14) | yes (#13) |
| Android client (Rust core) | not released | vynkor-wire → 1.7 | yes | — |

The three SDKs expose the same client surface (UDS and WebSocket transport,
`device_id` registration, frame MAC, streaming actions and chunks,
`SessionClose`, events, fragmentation, audio) and the same helpers
(concurrent loop, confirmation gate). The C++ and Python constants
(`vynkor::PROTOCOL_VERSION`, `vynkor.framing.PROTOCOL_VERSION`) are pinned
by a test to the `// v X.Y` header of their vendored proto.

## Protocol history

From the header of `proto/vynkor_protocol.proto`; all changes since 1.5 are
additive.

| Protocol | Change | Older peer |
|---|---|---|
| 1.9 | `ActionRequest.target_plugin`: deliver to exactly that provider when several declare the action (FND-01) | 1.5 – 1.8 plugins accepted; a 1.8 kernel ignores the field |
| 1.8 | `PermissionType` gains `PERMISSION_WIFI` (20), `PERMISSION_BLUETOOTH` (21), `PERMISSION_INPUT` (22), `PERMISSION_CAMERA` (23), `PERMISSION_HOTKEY` (24) | 1.5 – 1.7 plugins accepted; a 1.7 kernel rejects plugins *declaring* the new permissions |
| 1.7 | E-01 per-device credentials: `DeviceState.REVOKED`, `DeviceInfo.created` / `expires` | 1.5 / 1.6 plugins accepted |
| 1.6 | D-01 device identity: `PluginRegister` gains `device_id`, `os`, `arch`, `os_version`, `capabilities`, `protocol_version`, `user_id`; `PluginManifest` gains `platforms`, `action_specs` | 1.5 plugins accepted |
| 1.5 | Status enums renumbered so `*_UNKNOWN = 0` (M9) | **< 1.5 rejected**: a missed status would read back as OK |

## Transport notes

- **UDS** (`$XDG_RUNTIME_DIR/vyn.sock` by default, or `$VYN_SOCKET_PATH`):
  every flag in `docs/FRAMING.md` is accepted, including `FLAG_COMPRESSED`
  and `FLAG_FRAGMENTED`.
- **WebSocket gateway**: same parser, so `FLAG_COMPRESSED` is accepted, but
  `FLAG_FRAGMENTED` is rejected (no reassembly layer; R5-03). The SDKs never
  compress or fragment on WS. JWT goes in
  `Sec-WebSocket-Protocol: vynkor, <jwt>`, and registration must arrive
  within the D-07 deadline (`docs/FRAMING.md`).
- **Frame MAC**: after registration, every frame carries an HMAC-SHA256 tag.
  Its key is derived from the kernel `jwt_secret` for local plugins, or from
  the device secret for a paired device (`device_id` set).

## Updating this file

- Protocol bump: add a row to *Protocol history*, update *Kernel*, and bump
  the C++ and Python `PROTOCOL_VERSION` constants with the proto sync (their
  tests fail until you do).
- Kernel release: add a row to *Kernel*.
- SDK release: update its row in *SDKs*.
