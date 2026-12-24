# Vynkor kernel

`vyn` is a small daemon that runs an assistant's skills on your own Linux computer.
Every skill is a plugin: a separate process in its own sandbox, started, watched and
restarted by the kernel. Plugins, your phone and your programs talk to each other
through it, and it decides who may call what.

[![Release](https://img.shields.io/github/v/release/vynkor-core/vynkor?label=release)](https://github.com/vynkor-core/vynkor/releases/latest)
[![CI](https://github.com/vynkor-core/vynkor/actions/workflows/ci.yml/badge.svg)](https://github.com/vynkor-core/vynkor/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-blue)](#license)

[Website](https://vynkor.win) ·
[Plugins](https://vynkor.win/marketplace) ·
[For developers](https://vynkor.win/developers) ·
[Security](https://vynkor.win/security) ·
[Report a problem](https://github.com/vynkor-core/vynkor/issues)

> Want the assistant with a window and a voice? Take
> [Vynkor Desktop](https://github.com/vynkor-core/vynkor-desktop): this kernel is
> already inside it. This repository is for servers, terminals and plugin authors.

## Get started

```bash
curl -fsSL https://vynkor.win/install.sh | bash
vynm install weather                                  # also installs `network`, which it needs
vyn start
vyn status                                            # every plugin and whether it is healthy
vyn call weather_now '{"lat": 52.52, "lon": 13.41}'   # call an action, print the answer
```

The installer takes static `vyn`, `vyn-pair` and `vynm` binaries for Linux (x86_64,
aarch64) from GitHub Releases, checks them against `SHA256SUMS`, puts them into
`~/.local/bin` and writes `~/.config/vyn/config.yaml` with a random secret. It never uses
`sudo` and never overwrites your config. Run it again to update; `--help` lists the options.

**Ubuntu 23.10 and newer** refuses the plugin sandbox to programs without an AppArmor
profile. The installer prints one `sudo` command that adds it. Without it no plugin starts,
and `vyn doctor` says so.

If something does not work, start with `vyn doctor`: it checks the config, the plugins,
their dependencies and the sandbox, and names the fix.

## What it does

- **Isolates.** Each plugin gets its own user, process and network namespace, a seccomp
  filter, and limits on memory and processes; file access can be narrowed further with
  Landlock. A crash restarts that plugin only.
- **Asks for permission.** Calls between plugins are denied unless granted. A plugin has no
  network unless it asked for it and you agreed when installing it.
- **Connects devices.** `vyn device connect --name my-phone` prints a pairing link, and
  `vyn-pair` turns it into a QR code for the
  [Android app](https://github.com/vynkor-core/vynkor-client-android). Every device has its
  own credentials and [grants](docs/DEVICE_GRANTS.md), and can be revoked.
- **Speaks any language.** The protocol is one `.proto` file, with SDKs for Rust, Python
  and C++.
- **Stays small.** The kernel routes, supervises and checks permissions. AI, storage and
  everything else lives in plugins.

## How it works

```
phone, browser ── wss + device token ──┐
                                       ▼
                               vyn (the kernel)
                      routing · permissions · supervision
                                       │ Unix socket, signed frames
         ┌───────────┬─────────────────┼────────────┬───────────┐
        ai        network           weather       tasks        yours
```

`weather` cannot open a connection. It asks the kernel for `network`, the kernel checks
that it may, and `network` makes the request. The kernel reads where a message goes and
who sent it, not what is inside.

## Write a plugin

```bash
vynm new my-plugin && cd my-plugin
cargo test
```

This makes a working Rust plugin with one action and its tests; the README inside shows how
to install it locally. The SDKs:

| Language | Package |
|---|---|
| Rust | [`vynkor-sdk`](https://github.com/vynkor-core/vynkor-sdk): `cargo add vynkor-sdk` |
| Python | [`vynkor-sdk-python`](https://github.com/vynkor-core/vynkor-sdk-python): installed from GitHub |
| C++ | [`vynkor-sdk-cpp`](https://github.com/vynkor-core/vynkor-sdk-cpp): built with CMake |

Patterns and pitfalls:
[PLUGIN_AUTHORING.md](https://github.com/vynkor-core/vynkor-plugins/blob/develop/docs/PLUGIN_AUTHORING.md).

## Everyday commands

| Command | What it does |
|---|---|
| `vyn start`, `stop`, `restart`, `status` | run the kernel and look at it |
| `vyn doctor` | find what is wrong before or after a start |
| `vyn call <action> '<json>'` | call any action; exits 1 on failure |
| `vyn plugin logs <id>`, `restart <id>` | one plugin |
| `vyn devices`, `vyn device revoke <id>` | paired phones and computers |
| `vynm search`, `install`, `update`, `verify` | the plugin store, see [vynkor-manager](https://github.com/vynkor-core/vynkor-manager) |

Paths: config `~/.config/vyn/config.yaml`, one file per plugin in `~/.config/vyn/plugins.d/`,
plugins in `~/.local/lib/vyn/plugins/`, data in `~/.local/share/vyn/`. After editing
`plugins.d/`, `kill -HUP` the kernel: it restarts only what changed.

## Security

TLS is on by default, every device has its own token and key, frames carry an HMAC, and
plugins run as your user inside the sandbox. What this protects from and what it does not:
[THREAT_MODEL.md](docs/THREAT_MODEL.md). Reporting a vulnerability: [SECURITY.md](SECURITY.md).

Release archives carry a build attestation:
`gh attestation verify <archive> -R vynkor-core/vynkor`.

## Build

Stable Rust and `protoc`. On macOS the kernel builds without the sandbox.

```bash
git clone https://github.com/vynkor-core/vynkor && cd vynkor
cargo build --release
./target/release/vyn start --foreground --debug
```

## Documentation

[All documents](docs/README.md) · [Contributing](CONTRIBUTING.md) ·
[Roadmap](ROADMAP.md) · [Releasing](docs/RELEASING.md)

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
