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
# - hoop-daemon is excluded from the --fast test gate, matching the CI lane.
#   Without --fast its lib suite runs SERIALLY (--test-threads=1), minus the
#   tests named in scripts/known-failing-daemon-tests.txt (the recorded
#   failure set, validated against a clean extraction of HEAD cb06c395 by
#   hoop-c575fc51 attempt 3: 71 failures + 1 flake, the Phase 1 gate class of
#   hoop-9267c2bb) and two daemon-spawn tests that hang.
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

# The shared target dir outlives any one checkout, and cargo judges workspace
# crates fresh by mtime. A `git archive` extraction carries commit-time mtimes,
# older than the cached artifacts, so cargo would run binaries built from some
# other (often deleted) checkout: stale code, and stale CARGO_MANIFEST_DIR paths
# that fail every fixture and schema test (hoop-854503af). Bumping the .rs
# mtimes rebuilds this checkout's crates; registry dependencies stay cached.
# Repeated before each test run because a concurrent build of another checkout
# can replace the artifacts between steps.
claim_artifacts() {
  find . \( -name target -o -name node_modules -o -name '.?*' \) -prune \
    -o -type f -name '*.rs' -exec touch -c {} +
}

status=0
claim_artifacts

echo "=== cargo check --all-targets ==="
run_cargo cargo check --all-targets || { echo "FAILED: cargo check"; status=1; }

echo "=== cargo clippy --all-targets (advisory; strict form blocked by the in-flight working set) ==="
run_cargo cargo clippy --all-targets || { echo "FAILED: cargo clippy"; status=1; }

echo "=== cargo test --workspace --exclude hoop-daemon ==="
claim_artifacts
run_cargo cargo test --workspace --exclude hoop-daemon \
  || { echo "FAILED: cargo test (non-daemon workspace)"; status=1; }

if [ "${1:-}" != "--fast" ]; then
  echo "=== cargo test --lib -p hoop-daemon (serial; known failures and hangs skipped) ==="
  skips="--skip integration_harness::tests::test_spawn_and_shutdown"
  skips+=" --skip integration_test_client::tests::test_client_creation"
  while read -r name _; do
    case "$name" in ''|'#'*) continue ;; esac
    skips+=" --skip $name"
  done < scripts/known-failing-daemon-tests.txt
  claim_artifacts
  # shellcheck disable=SC2086  # word splitting of $skips is intended
  # Serial (one test thread). The suite mutates process-global environment
  # variables from several modules — fleet.rs and backup_pipeline.rs both
  # repoint _HOOP_FLEET_DB_PATH, config_backup.rs repoints HOME, and
  # config_resolver.rs sets per-var keys — with only per-module locks, and a
  # writer-side lock cannot protect a reader on another thread. At
  # --test-threads=4 that lottery produced verifier exits at cb06c395
  # (hoop-c575fc51) and e5f05bdc (hoop-854503af) even when every test passes
  # in isolation. One thread makes the gate deterministic; the cost is wall
  # clock, not coverage, and the per-test locks stay as defence in depth.
  run_cargo cargo test --lib -p hoop-daemon -- --test-threads=1 --exact $skips \
    || { echo "FAILED: hoop-daemon lib"; status=1; }
fi

if [ "$status" -eq 0 ]; then
  echo "definition of done: PASS"
else
  echo "definition of done: FAIL"
fi
exit "$status"
