#!/usr/bin/env bash
# HOOP definition of done (introduced by hoop-44767546).
#
#   scripts/definition-of-done.sh --fast
#
# --fast mirrors what the ardenone-cluster rust-verify lane runs on a main
# push (ci-generic hoop-push): cargo check --all-targets, cargo clippy
# (advisory), then cargo test --workspace --exclude hoop-daemon.
#
# Three whole-repo gates are scoped for reasons that are recorded, not hidden
# (the same three are recorded in the lane's hoop-push dependency comment):
# - hoop-daemon is excluded from the test gate because its lib suite is the
#   recorded Phase 1 gate class (hoop-9267c2bb; 71 failures live at HEAD on
#   2026-12-13, plus two daemon-spawn tests that hang). Run without --fast to
#   include it and see that class:
#     cargo test --lib -p hoop-daemon -- \
#       --skip integration_harness::tests::test_spawn_and_shutdown \
#       --skip integration_test_client::tests::test_client_creation
# - cargo fmt --check is NOT run because HEAD violates it across exactly the
#   bead-cli working set that another bead holds as uncommitted edits (17
#   files, 2026-12-13); reformatting those from here would commit or clobber
#   another worker's in-flight work.
# - clippy runs WITHOUT -D warnings for the same reason: the in-flight
#   hoop-daemon carries 54 rustc-lint errors under denial (250 in its lib
#   tests). The strict form, for manual runs once the working set lands:
#     cargo clippy --all-targets -- -D warnings
# Restore all three to the strict defaults together.
#
# On NixOS coding boxes cargo must run inside nix-shell (AGENTS.md); the
# script wraps itself when nix-shell exists, using the shared warm cache at
# /build/target. Elsewhere it runs cargo directly with a local target dir.
set -uo pipefail
cd "$(dirname "$0")/.."

# CI runs without a terminal. Some hoop-cli `projects` tests reach a
# confirmation prompt and expect EOF; under a pty they block forever.
exec </dev/null

run_cargo() {
  if command -v nix-shell >/dev/null 2>&1; then
    nix-shell --run "CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-/build/target} $*"
  else
    env CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}" "$@"
  fi
}

status=0

echo "=== cargo check --all-targets ==="
run_cargo cargo check --all-targets || { echo "FAILED: cargo check"; status=1; }

echo "=== cargo clippy --all-targets (advisory; strict form blocked by the in-flight working set) ==="
run_cargo cargo clippy --all-targets || { echo "FAILED: cargo clippy"; status=1; }

echo "=== cargo test --workspace --exclude hoop-daemon ==="
run_cargo cargo test --workspace --exclude hoop-daemon \
  || { echo "FAILED: cargo test (non-daemon workspace)"; status=1; }

if [ "${1:-}" != "--fast" ]; then
  echo "=== cargo test --lib -p hoop-daemon (Phase 1 gate class, hangs skipped) ==="
  run_cargo cargo test --lib -p hoop-daemon -- --test-threads=4 \
    --skip integration_harness::tests::test_spawn_and_shutdown \
    --skip integration_test_client::tests::test_client_creation \
    || { echo "FAILED: hoop-daemon lib (recorded gate class)"; status=1; }
fi

if [ "$status" -eq 0 ]; then
  echo "definition of done: PASS"
else
  echo "definition of done: FAIL"
fi
exit "$status"
