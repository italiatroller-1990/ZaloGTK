#!/bin/sh
# Produce flatpak/generated-sources.json: the vendored Cargo dependencies
# flatpak-builder needs to build ZaloGTK offline in its sandbox.
#
#   Requires Python 3.11+; no downloaded generator or Python packages.
#   ./flatpak/generate-cargo-sources.sh
#
# Regenerate whenever Cargo.lock changes.
set -e
cd "$(dirname "$0")/.."
exec python3 flatpak/generate-cargo-sources.py "$@"
