#!/usr/bin/env bash
# Writes the licenses of the dependencies, shown on the About page, to packaging/third-party-licenses.json.
# Run after a dependency change; release.sh runs it. Needs cargo-about (`cargo install cargo-about --features cli`)
# and jq. Configured by about.toml.
set -euo pipefail
cd "$(dirname "$0")/.."

for tool in cargo-about jq; do
    command -v "$tool" >/dev/null || { echo "missing tool: $tool" >&2; exit 1; }
done

full=$(mktemp)
trap 'rm -f "$full"' EXIT
cargo about generate --format json --fail -o "$full"

# One entry per license text (a copyright line makes texts differ), with the crates under it; by license, then by
# the crates' names.
jq '[.licenses[] | {
        name: (if .id == "LicenseRef-Slint-Royalty-free-2.0" then "Slint Royalty-free License 2.0" else .name end),
        crates: ([.used_by[].crate | "\(.name) \(.version)"] | unique),
        text,
    }] | sort_by(.name, .crates[0])' "$full" >packaging/third-party-licenses.json
