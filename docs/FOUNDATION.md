# Foundation tasks (FND)

Cross-repo work that makes the platform hold up as plugins multiply. Not new
features: each task removes a class of bug that has already happened at least
once. Every "Evidence" line was checked against the code on 2026-12-06.

Order of work: FND-01 → FND-03 → FND-02 → FND-04 → FND-05, then the rest.
FND-01/02/03 are small to medium and close the failures seen in the last
release cycle; FND-04/05 stop the same bugs from coming back.

| ID | Task | Repos | Size | Status |
|----|------|-------|------|--------|
| FND-01 | Interfaces and explicit providers instead of a flat action namespace | wire, kernel, sdk×3, plugins | L | done: wire 0.0.6, sdk 0.0.8, sdk-python/cpp, kernel 0.1.6 routing, stt/tts/speech `implements` |
| FND-02 | Dependency contract: hard vs optional, checked in CI | plugins, kernel | M | done: checker + `uses` in CI, doctor in 0.1.6, `uses` names interfaces (`tts@1`) in 0.1.7; runtime warning per undeclared (caller, provider) pair: this PR |
| FND-03 | `vyn call`: invoke plugin actions from the kernel CLI | kernel | S | done: `vyn call` in 0.1.6; `vyn-act` removed, test scripts use `vyn call` |
| FND-04 | Behavioural conformance kit for every SDK | wire, sdk×3 | M | done: `wire-conformance` in vynkor-wire 0.0.7 (9 scenarios, docs/CONFORMANCE.md); conformance CI job in sdk#30, sdk-python#19, sdk-cpp#19 (C++ loop no longer waits for in-flight handlers on disconnect) |
| FND-05 | One install path for plugins; `vynm` drop-in bugs | manager, kernel | M | done: `.disabled` fix in vynm 0.1.1; `vynm adopt` 0.1.2; `vynm install --dev <dir>` 0.1.3; doctor flags hand-placed plugins in vyn 0.1.8. `update --include-dev` dropped: `vynm install <slug>` hands a dev plugin back to the store |
| FND-06 | Release pipeline and signing-key custody | plugins | M | done: CI builds unsigned, `scripts/sign-and-publish.sh` signs on the maintainer machine (plugins#174, docs/RELEASING.md); seed gpg-encrypted; vynm trusts key lists (0.1.4); rotation rehearsed on a local store. Since 2026-12-23 runs of `develop` are signed in GitHub |
| FND-07 | Plugin data schema versions and migrations | plugins, manager | M | done: `_shared/plugin-schema` + newer-data refusal in ai/sync/vector-db (plugins#175); vynm 0.1.4 snapshots data on update, rollback restores it; kernel 0.1.10 default `data_dir` off tmpfs. KV plugins adopt `schema_version` at their next format change |
| FND-08 | `<slug>_status` convention and health in `vyn status` | plugins, kernel | M | kernel HEALTH column in 0.1.7; every plugin has `<slug>_status` (plugins#170, CI-enforced) |
| FND-09 | Config strictness: report unknown keys | kernel | S | done: `vyn doctor` warns per unknown key with the closest known one: this PR |
| FND-10 | Cross-kernel event subscriptions over the bridge | kernel | L | done: protocol 1.10 (`Event.cursor`, `Subscribe.since`), per-subscriber event streams from the store, client bridge mirrors `plugin.*` subscriptions and resumes from a saved cursor |
| FND-11 | Post-release store smoke test | plugins | S | done: `scripts/store-smoke.sh` (plugins#172); first run found vynm installing the oldest version (vynm 0.1.3), speech needing libopus0 (0.2.2) and sound denied on no-auth kernels (0.1.1) |

Already closed (checked, kept here so nobody re-opens them):

- Plugin registration token minted by the supervisor — vynkor #157
  (`feat(supervisor): mint the registration token…`). vynm/store installs no
  longer need a hand-made `VYN_JWT_TOKEN`.
- PERF-1 (router replies blocking on `.send().await`):
  `src/ipc/protocol/helpers.rs:105` is non-blocking.
- PERF-2 (sync SQLite on the async runtime): event store work goes through
  `spawn_blocking` (`src/events/store.rs:153`), WAL since #182.
- MA-01 / MA-09 (monoliths): `src/ipc/protocol/` and
  `src/plugins/supervisor/` are already module trees.

---

## FND-01 · Interfaces and explicit providers

### Problem

Action names are one global namespace. When two running plugins declare the
same action, the registry moves it to `ambiguous_actions` and **every call to
it is refused** (`src/plugins/registry.rs:113-119`, `:553`, `:735-743`); the
caller gets `ACTION_NOT_FOUND` with an "ambiguous" reason
(`src/ipc/protocol/helpers.rs:243`).

This is correct as a safety rule (silently picking a winner would hide a
misconfiguration), but the platform now *needs* several plugins that
implement the same thing:

- `speech` declares `stt_*` and `tts_*`; so do `stt` and `tts`.
- `connectivity` replaced `wifi` + `bluetooth`; old drop-ins still name them.
- Cloud vs local backends (OpenAI STT vs sherpa) are the next obvious pairs.

`ActionRequest` (`vynkor-wire/proto`, message `ActionRequest`, fields 1-6)
has no way to say *which* provider is meant, and the config has no way to
pick one. Result seen on 2026-12-04: `vynm update` re-enabled `stt` next to
`speech`, and every `stt_*` call on the machine silently became unroutable.

### Design

Three additive pieces; nothing existing changes meaning.

1. **Interface tag in `plugin.json`.** Optional
   `"implements": ["stt@1", "tts@1"]`. An interface is a named, versioned set
   of action names with schemas, kept in `vynkor-wire/interfaces/<name>.json`
   (`stt@1` = `stt_transcribe`, `stt_models`, `stt_listen_start`,
   `stt_listen_stop`). CI in vynkor-plugins checks that a plugin claiming an
   interface declares all of its actions with compatible schemas.

2. **Operator choice in config.**
   ```yaml
   providers:
     stt: speech          # interface → plugin id
     tts: speech
   action_providers:      # rare per-action override, wins over providers:
     tts_speak_stream: tts
   ```
   Routing order (`find_action_provider_for`): the caller's
   `target_plugin` → `action_providers:` → `providers:` → today's rule
   (single declarer, else ambiguous). A configured provider that is not
   running is `ACTION_NOT_FOUND` with that reason — never a fallback to the
   other declarer.

3. **Caller-side targeting.** New optional field
   `string target_plugin = 7;` in `ActionRequest`. Empty = routing above.
   Set = route to exactly that plugin or fail. Needed by tools such as the
   desktop's "test this provider" button and by plugins that wrap another
   implementation of the same interface (`speech` → `stt`). Protobuf field
   addition, so old SDKs and kernels keep working; the kernel ignores it
   below the protocol version that introduces it.

`vyn doctor` already reports collisions (`src/cli/doctor.rs`,
`action_collisions`); it should then say "add `providers: stt: <id>`"
instead of "run only one of them".

### Steps

1. wire: `target_plugin` field + interface files + protocol minor bump.
2. kernel: config `providers:` / `actions:`, routing order, doctor hint,
   tests for every order case and for the not-running provider.
3. sdk×3: expose `target_plugin` on the call API.
4. plugins: `implements` in stt, tts, speech, connectivity; CI check.

### Acceptance

`stt` and `speech` run side by side with `providers: {stt: speech}`; every
`stt_*` call reaches `speech`; removing the line restores today's
"ambiguous" refusal; a call with `target_plugin: stt` reaches `stt`.

---

## FND-02 · Dependency contract

### Problem

`requires` in `plugin.json` is the only dependency signal, and nothing
checks it. The loader starts declared deps first and refuses a plugin whose
dep is not configured (`src/plugins/loader.rs:69-71`), but undeclared deps
are invisible until a call fails at runtime.

plugins#158 fixed five plugins that stored data in `database` without
declaring it (found by the nightly e2e). A static scan of string literals
that name another plugin's action (prototype in
`vynkor-plugins/scripts/check-requires.py`) finds more of the same class on
2026-12-06:

- hard, broken without the dep: `clipboard`, `library`, `metrics`, `rss`,
  `tasks`, `uptime` → `database`; `ai`, `rss`, `search`, `uptime`,
  `weather`, `github` → `network`; `chats` → `ai`, `vector-db`;
  `sync-client` → `sync`; `vector-db` → `ai` (embeddings).
- optional, the plugin degrades: `secrets` (vault-first, env fallback),
  `notify` → `tts`, `telegram-bot` → `stt`/`tts`, `daemon` → `input`.
- dynamic: `agent` calls whatever tools the operator grants; it cannot list
  its deps statically and is exempt.

### Design

- Keep `requires` = **hard**: loader orders and refuses as today.
- Add `"uses": ["secrets", "tts"]` = **optional**: no ordering or refusal;
  `vyn doctor` prints "optional dependency X not configured: feature Y off".
  `uses` may name an interface (`"tts@1"`): any configured plugin whose
  manifest `implements` it satisfies the dependency (`tts` or `speech`).
  `requires` names plugins only, since the loader starts them first.
- CI (`check-requires.py`): every action a plugin calls must belong to a
  plugin in its `requires` or `uses`, or be in the script's small allowlist
  (`agent`). New violations fail; the script prints the exact line to add.
- Kernel: when a plugin calls an action whose provider is in neither list, it
  logs one warning per (caller, provider) pair, and `vyn status` names the
  pair. A plugin that picks its calls while it runs (`agent`, `automations`)
  says `"calls_any": true` in `plugin.json` and is left alone.

### Acceptance

The checker runs in vynkor-plugins CI with zero violations; every hard edge
above is in `requires`.

---

## FND-03 · `vyn call`

### Problem

The kernel CLI cannot invoke a plugin action. The REST API has health,
plugin lifecycle, devices and metrics only (`src/api/server.rs:97-138`).
The workaround is `vyn-act`, a separate binary in
`vynkor-plugins/scripts/vyn-act` that registers as a fake plugin; the copy in
`~/.local/bin` went stale and broke live tests twice. Because of this,
`vyn status` cannot poll `<slug>_status` and `vyn doctor` cannot check
running plugins.

### Design

`vyn call <action> [params_json|@file] [--timeout-ms N] [--target PLUGIN]`.
Connects to the kernel socket the way `vyn-act` does, authenticates with the
local admin token (the same short-lived token other CLI commands use),
prints `data_json` on success, the error code and message on stderr with
exit 1 otherwise. `--target` uses FND-01's `target_plugin`. Then delete
`scripts/vyn-act` and point `test-kernel.sh` / `nightly-e2e.sh` at
`vyn call`.

### Acceptance

`vyn call notes_list '{}'` works against a running kernel; a failing action
exits 1 (`vyn-act` always exits 0 today); nightly e2e uses it.

---

## FND-04 · SDK conformance kit

### Problem

The same protocol bugs had to be found and fixed three times, once per SDK:
`recv` not cancel-safe (Rust sdk 0.0.7, Python sdk-python#17) and a dropped
kernel connection exiting 0 instead of failing (sdk 0.0.6, sdk-python#17,
sdk-cpp#17). The shared `golden_frames.json` covers byte-level framing
only; behaviour (disconnects, bursts, fragmentation under load, timeouts,
confirmation flow) is tested separately and unevenly in each SDK.

### Design

A scripted fake kernel in `vynkor-wire` (`wire-conformance` binary) that
plays scenarios from data files, plus a tiny "echo plugin" in each SDK that
the kernel spawns. Scenarios, first set:

1. register → ack → 1000 requests in a burst, all answered in order of ids;
2. kernel closes the socket mid-request → plugin exits non-zero within 1 s;
3. 4 MiB request split into fragments with a slow sender;
4. event subscribe → 500 events while requests are in flight (the
   cancel-safety case);
5. request timeout → late response is dropped, next request still works;
6. confirmation-required action round trip.

Each SDK's CI downloads the wire release's `wire-conformance` and runs all
scenarios. A new SDK is "supported" only when all pass.

### As built

`cargo install vynkor-wire --features conformance --bin wire-conformance`
(0.0.7). Nine scenarios: register, burst, disconnect, shutdown, large,
events, slow-handler, confirmation, mac. Changes from the design above,
explained in vynkor-wire `docs/CONFORMANCE.md`: 900 KiB instead of 4 MiB
(1 MiB message cap), answers checked in any order, a slow handler not
blocking others instead of the caller-side timeout, and an unauthorised
confirm answered with `ACTION_ERROR` "permission denied". Scenarios live in
the binary, not data files. The disconnect limit is 2 s. Each SDK's CI
runs its `examples/conformance_plugin.*`; running it found and fixed a C++
bug (the concurrent loop joined in-flight handlers after a disconnect).

---

## FND-05 · One install path; vynm drop-in bugs

### Problem

Plugins reach a machine two ways: `vynm install` (ledger, digests, rollback)
and hand-written config entries pointing at local builds. On the
maintainer's machine on 2026-12-04, `vynm verify` reported 15 of 29 ledger
trees TAMPERED (local rebuilds over store installs), and `speech`,
`telegram`, `mqtt`, `network` etc. were outside the ledger entirely, so
`vynm update` could not update them.

Bug fixed with this doc: `write_plugin_config`
(`vynkor-manager/src/dropin.rs:86`) only looked for `<slug>.yaml`; when the
operator had disabled the plugin (`<slug>.yaml.disabled`), `vynm update`
and `vynm install` created a fresh enabled drop-in — that is how `stt` came
back next to `speech`.

### Design

- `vynm install --dev <dir>`: install a local build into the ledger marked
  `source: dev` with its digest; `verify` reports `DEV` (not TAMPERED);
  `update` skips `dev` entries (`vynm install <slug>` returns one to the
  store).
- `vynm adopt <slug>`: take an existing hand-configured plugin into the
  ledger (records its current tree as `dev`).
- `vyn doctor`: warn about configured plugins that are not in the ledger.

---

## FND-06 · Release pipeline and key custody

The plugin store can only be released from the maintainer's laptop: the
GitHub environment `release` has no secrets, so `release.yml` fails at
Package. The signing seed is a plain file. Rotation and revocation
(`revoked` in `registry.json`) have never been exercised.

- Split build from signing: CI builds and uploads unsigned archives as an
  artifact; `scripts/sign-and-publish.sh` on the maintainer machine
  downloads them, checks digests, signs, publishes and opens the registry
  PR. The key never leaves the laptop; builds stay reproducible on
  ubuntu-22.04.
- Keep the seed encrypted at rest (age/gpg) and decrypt only for the
  signing step.
- Rehearse rotation on a staging bucket: second key, `vynm` accepting both,
  revoke the first, publish, install.

As built: release.yml has no secrets; `sign-and-publish.sh --run <id>`
checks the artifact against the live registry (`sign-release.py`), signs
with the seed piped from gpg, publishes and opens the registry PR. gpg
instead of age (already installed). The R2 token cannot create buckets, so
rotation was rehearsed on a local HTTP store with two test keys and a
vynm trusting A, A+B, then B only. Revocation is client-side: registry.json
is not signed as a whole.

Changed on 2026-12-23: a run of `develop` is signed and published by a second
job in GitHub, with the seed in the environment `release`. The build job still
has no secrets. The trade-off is in vynkor-plugins `docs/RELEASING.md`,
"Signing in GitHub".

---

## FND-07 · Plugin data migrations

Plugins keep data in `database` (KV) or their own SQLite files, and each
handles format changes ad hoc (`vector-db/src/migrate.rs`,
`scheduler/src/model.rs`, `chats/src/schema.rs`); most have nothing.
`vynm rollback` restores the binary but not the data, so an update that
migrates data forward and then gets rolled back leaves the old binary
reading new data.

- Convention in `plugins/_shared`: a `schema_version` key per plugin
  namespace; ordered forward migrations run at start; a plugin refuses to
  start on a version newer than it knows (clear error instead of corrupting
  data).
- `vynm update` snapshots the plugin's data dir and its `database`
  namespace before applying; `rollback` restores both.

As built: the shared crate is `vynkor-plugin-schema` (`check` → current,
ordered migrations, or `TooNew`). ai, sync and vector-db check
`PRAGMA user_version`; chats already did. vynm copies
`<data_dir>/plugins/<slug>` and `database/<slug>.db*` into
`<slug>.prev.data`; rollback swaps it back (the `database` plugin itself is
skipped). Found on the way: with `data_dir` unset the kernel kept all data
in the runtime tmpfs, lost at reboot; 0.1.10 defaults to
`~/.local/share/vyn/data`.

---

## FND-08 · Status convention and health

Every plugin exposes `<slug>_status` returning
`{"ok": bool, "version": "...", "checks": [{"name", "ok", "detail"}]}`.
Shared helper in `plugins/_shared`; CI checks the action exists. With
FND-03, `vyn status` calls each one (short timeout, in parallel) and shows
a health column; `vyn doctor --live` does the same with details.

Kernel side as built: `vyn status` calls `<id>_status` (dashes become
underscores) on every running local plugin that declares it, 3 s timeout,
in parallel; lazy and stopped plugins are not woken. A plugin is healthy
unless the call fails or the answer has `"ok": false`, `"healthy": false`
or a `checks` entry with `"ok": false`. `-` = no status action.
`--no-health` skips the calls.

## FND-09 · Config strictness

`Config` and `PluginDef` deserialize without `deny_unknown_fields`
(deliberate, `src/utils/config.rs:307`), so a typo in a key is ignored
silently. Keep loading lenient; make `vyn doctor` collect unknown keys
(`serde_ignored`) and report each with the closest known key.

## FND-10 · Cross-kernel event subscriptions

The bridge relayed actions but not host→client event subscriptions
(`vynkor-plugins/plugins/sync-client/README.md`, "Known limitation").
Events reached only subscribers connected to the same kernel, so
multi-device sync worked only within one kernel.

### Design (done)

- **Store order.** `events.db` schema 1: every row gets a never-reused
  `seq` (AUTOINCREMENT) and the store gets an `epoch` (random, per
  database) in a `meta` table. A v0 database is rebuilt in place, rows
  keep their insertion order; a newer schema is refused.
- **Streams.** `Subscribe.since` non-empty asks for a stream instead of
  fan-out: `"now"` starts at the store's end, `"<epoch>:<seq>"` resumes
  after that event, a cursor from another epoch replays everything still
  stored. A per-subscriber task tails the store by `seq`, sends only
  matching events, each with `Event.cursor`, and awaits the subscriber's
  channel (ordered, lossless, a slow subscriber stalls only itself). The
  first frame is a `system.event_cursor` marker carrying the start
  position. Without an event store the kernel falls back to live
  delivery. `src/events/bus.rs` (`subscribe_stream`, `run_stream`).
- **Client bridge.** Mirrors the local `plugin.*` subscription set to
  the host (`*` and `system.*` stay local — they would describe the
  host's own plugins), with the saved cursor on the first Subscribe of a
  connection. Host events are published on the local bus with their
  original id and type (`publish_remote`; a replayed id already in the
  local store is dropped), then the cursor is saved in `events.db` meta
  (`bridge_cursor`). Delivery to local plugins is the ordinary local
  at-least-once path. Plugins never see `cursor`. `src/bridge/mod.rs`.
- Also fixed: aborting the bridge (kernel shutdown, embedded kernel stop)
  left its writer task and the host connection alive.

Limits: replay reaches back only as far as `event_retention_secs` keeps
terminal events (a warning is logged when the cursor predates retention);
events flow host → client only.

## FND-11 · Post-release store smoke

After every publish: a clean ubuntu-22.04 container installs the kernel
release and each released plugin from the live store with `vynm install`,
starts the kernel, and runs `vyn call <slug>_status`. Catches unsigned or
mis-signed entries, a broken `archive_url`, and glibc drift.
