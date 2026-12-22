#!/usr/bin/env bash
# Local merge gate for Impulse. Runs AGENTS.md's verification gate from
# impulse-rs/ plus the extra no-default-features steps from
# .github/workflows/ci.yml, with an isolated CARGO_TARGET_DIR.
# Not run here: the release builds and the macOS desktop-app check. Set
# VERIFY_RELEASE=1 to add `cargo build --release`; the desktop-app check runs
# only where `xcodebuild` exists (macOS).
set -euo pipefail
cd "$(dirname "$0")/../impulse-rs"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target/agent-verify}"

cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace
cargo test --workspace
cargo test --no-default-features --lib
cargo build --no-default-features
if [ -n "${VERIFY_RELEASE:-}" ]; then
  cargo build --release
fi
if command -v xcodebuild >/dev/null 2>&1; then
  cargo check --release -p impulse-desktop --features desktop-app
else
  echo "verify: skipped desktop-app check: needs macOS"
fi
echo "verify: PASS"
