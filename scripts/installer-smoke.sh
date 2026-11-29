#!/usr/bin/env bash
# Installer smoke test: the public one-liner on a clean machine, then the
# basic lifecycle (start -> status -> registry search -> stop). Run as a
# non-root user; the installer targets ~/.local/bin and ~/.config/vyn.
# CI: .github/workflows/installer-smoke.yml (weekly). By hand:
#   docker run --rm -v "$PWD/scripts:/s:ro" ubuntu:24.04 bash -c \
#     'apt-get update -qq && apt-get install -y -qq curl ca-certificates &&
#      useradd -m smoke && su - smoke -c /s/installer-smoke.sh'
set -euo pipefail
export PATH="$HOME/.local/bin:$PATH"
# vyn 0.1.3 does not find ~/.config/vyn/config.yaml by itself (fixed on
# develop); keep --config explicit so older releases are covered too
CFG="$HOME/.config/vyn/config.yaml"

curl -fsSL https://github.com/vynkor-core/vynkor/releases/latest/download/install.sh | bash

vyn --version
vynm --version

vyn start --config "$CFG"
trap 'vyn stop --config "$CFG" || true' EXIT
for _ in $(seq 1 30); do
  vyn status --config "$CFG" && break
  sleep 1
done
vyn status --config "$CFG"
vynm search ai
