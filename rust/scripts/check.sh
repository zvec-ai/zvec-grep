#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
workspace_dir="$(cd -- "${script_dir}/.." && pwd)"
cd "${workspace_dir}"

cargo fmt --all --check
for package in zg-engine zg-daemon-protocol zg-app zg-host-native zg-testkit zg-transport-mcp zg-daemon zg-cli; do
  cargo check --package "${package}" --all-targets
done
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --locked -p zg-pattern -p zg-lite --features zg-lite/cli --all-targets --target-dir target/lite-tests -- -D warnings
cargo test --workspace
cargo test --locked -p zg-lite --features cli --test cli --target-dir target/lite-tests
cargo metadata --no-deps --format-version 1 >/dev/null
node --test scripts/npm-local.test.mjs scripts/standalone-*.test.mjs npm/meta/install.test.cjs
