#!/usr/bin/env bash
set -euo pipefail

# A cross-compiled binary or a runner with the wrong architecture must not pass.
expected=${1:?Rust host triple required}
rustc -vV | grep -Fx "host: $expected"
cargo fetch --locked
cargo test --locked --offline --test native_verification --test mixed \
  --test groups --test trees --test isolated_tools --test cancellation \
  --test execution --test distributed --test multi_base --test actions
cargo test --locked --offline --test empty_files preflight_checks_isolation_without_a_tool_probe_or_producer -- --exact
cargo run --quiet --locked --offline --bin gihon -- --version
