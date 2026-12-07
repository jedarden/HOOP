# HOOP quickstart

HOOP is pre-release. Build it from the Forgejo source checkout and verify
the current Phase 1 gate before treating the daemon as an installed service.
See [repository status](../AGENTS.md#current-repository-state) and the
[build instructions](../README.md#building).

## Build from source

On the Debian build host, install the web dependencies and compile the
workspace from the HOOP repository:

```bash
cd /home/coding/HOOP/hoop-ui/web
pnpm install --frozen-lockfile
pnpm build
cd /home/coding/HOOP
cargo build --release
```

Build output is managed by the host's Cargo wrapper under `/build/hoop`.
Run `cargo test` and the phase gate checks before installing a binary.
See [operations](operations.md) for service management and recovery.

## CI status

The shared CI lane is on ardenone-cluster, namespace `ci`. HOOP's Forgejo
push route has not yet been ported, so a push currently does not prove CI
coverage. See [CI setup](ci-test-setup.md) for the read-only workflow checks.
Use only a versioned container image whose published tag or digest has been
verified for the intended release.
