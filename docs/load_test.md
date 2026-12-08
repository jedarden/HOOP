# HOOP Load Test Infrastructure

HOOP's load test targets the Phase 2 exit gate (plan §10). The
ardenone-cluster CI port is pending under `declarat-33d4f455`; a successful
HOOP load-test workflow has not yet been verified in namespace `ci`.
Run the test locally until a real push proves the port.

## Overview

The load test driver generates concurrent synthetic event streams (20 projects × 5 workers × 300 beads) and drives the daemon. It asserts:

- **UI responsiveness budget**: <500ms API response time
- **Memory ceiling**: <400MB RSS (per plan §16.8)
- **WS fan-out lag**: <100ms broadcast to all clients

## Architecture

### Components

1. **LoadTestConfig** (`hoop-daemon/src/load_test.rs`)
   - Configurable via environment variables
   - Default: 20 projects × 5 workers × 300 beads

2. **EventGenerator** (`hoop-daemon/src/load_test.rs`)
   - Generates synthetic NEEDLE event streams
   - Realistic claim → dispatch → complete/close flow
   - 70% success, 30% failure rate

3. **PerformanceReport** (`hoop-daemon/src/load_test.rs`)
   - Tracks API latencies, WS fan-out lag, memory usage
   - Asserts budgets are satisfied

4. **run_load_test()** (`hoop-daemon/src/load_test.rs`)
   - Main test runner
   - Spawns daemon, makes API calls, measures performance

## Configuration

### Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `HOOP_LOAD_PROJECTS` | 20 | Number of synthetic projects |
| `HOOP_LOAD_WORKERS` | 5 | Workers per project |
| `HOOP_LOAD_BEADS` | 300 | Beads per worker |
| `HOOP_LOAD_CADENCE_MS` | 10 | Delay between events (ms) |
| `HOOP_LOAD_TEST_FULL_SCALE` | 0 | Set to 1 to enable full-scale test |

### Performance Budgets

| Metric | Budget | Description |
|--------|--------|-------------|
| API Latency | 500ms | Maximum API response time |
| WS Fan-out Lag | 100ms | Maximum WebSocket broadcast lag |
| Memory Ceiling | 400MB | Maximum RSS memory usage under canonical load (per plan §16.8) |

## Running Load Tests

### Local Development

```bash
# Quick smoke test (1×1×2)
cargo test --test load_test test_load_test_with_daemon -- --nocapture

# Medium-scale test (5×2×50)
cargo test --test load_test test_medium_scale_load_test -- --nocapture

# Full-scale test (20×5×300)
HOOP_LOAD_TEST_FULL_SCALE=1 cargo test --test load_test test_full_scale_load_test -- --ignored --nocapture
```

### Argo Workflows status

The GitOps source for any ported load-test step is
`declarative-config/k8s/ardenone-cluster/ci/`. It must follow the `ci` lane
header in `declarative-config/docs/spot-exit/ci-skeleton.md`. There is no
approved manual cluster submission path in this guide.

After a real code push, inspect the matching workflow read-only:
Set `workflow_name` to the matching HOOP run from the first command.

```bash
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get workflows --sort-by=.metadata.creationTimestamp
workflow_name='REPLACE_WITH_HOOP_WORKFLOW_NAME'
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get workflow "$workflow_name" -o yaml
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get pods -l "workflows.argoproj.io/workflow=$workflow_name"
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci logs -l "workflows.argoproj.io/workflow=$workflow_name" -c main --prefix=true
```

Match the revision and require `Succeeded` plus the full 20 × 5 × 300
performance budget before counting this as the Phase 2 exit gate.

## CI integration

The shared ardenone-cluster lane is triggered by Forgejo push events. Its
HOOP route is not yet installed. There is no GitHub Actions deployment path
or active local `.argo/` template for this test.

## Test Files

| File | Purpose |
|------|---------|
| `hoop-daemon/src/load_test.rs` | Load test library (config, generator, runner) |
| `hoop-daemon/tests/load_test.rs` | Integration tests |
| `declarative-config/k8s/ardenone-cluster/ci/` | GitOps CI source after port |

## Implementation Details

### Event Generation

The `EventGenerator` creates realistic event streams:

1. **Claim**: Worker claims a bead
2. **Dispatch**: Worker starts processing (with adapter/model info)
3. **Complete/Fail**: Worker finishes (70/30 split)
4. **Close/Release**: Bead closed or released back to pool

### Performance Measurement

- **API Latency**: Measured via HTTP request timing
- **WS Fan-out Lag**: Measured via multiple WS clients receiving broadcast events
- **Memory**: Measured via `/proc/self/status` (VmRSS)

### Budget Assertion

The `PerformanceReport::assert_budgets()` method checks:

1. Max API latency ≤ 500ms
2. Max WS fan-out lag ≤ 100ms
3. Max memory ≤ 400MB

If any budget is exceeded, the test fails with detailed error messages.

## Expected Runtime and Resource Requirements

### Medium Scale (5×2×50 = 500 beads)

- **Expected runtime**: 3-5 minutes
- **CPU requests**: 1000m (1 core)
- **CPU limits**: 4000m (4 cores)
- **Memory requests**: 2Gi
- **Memory limits**: 8Gi
- **Disk usage**: ~50MB for synthetic test data

### Full Scale (20×5×300 = 30,000 beads)

- **Expected runtime**: 10-15 minutes
- **CPU requests**: 1000m (1 core)
- **CPU limits**: 4000m (4 cores)
- **Memory requests**: 2Gi
- **Memory limits**: 8Gi
- **Disk usage**: ~3GB for synthetic test data

### Runtime Breakdown

The load test runtime consists of:

1. **Build phase** (2-3 min): `cargo build --release --bin hoop-daemon`
2. **Data generation** (1-2 min): Synthetic events/beads written to temp directory
3. **Daemon startup** (10-30s): Daemon boots with load test data
4. **Load test execution** (2-5 min for medium, 5-8 min for full): API calls, WS fan-out, memory sampling
5. **Playwright tests** (1-2 min): UI responsiveness validation (if available)

### CI Resource Limits

The pending Argo port must configure resource limits. The values below are
proposed for its HOOP load-test step and are not deployed yet:

```yaml
resources:
  requests:
    memory: "2Gi"
    cpu: "1000m"
  limits:
    memory: "8Gi"
    cpu: "4000m"
```

Validate these proposed limits with the full-scale test after the port. The
daemon must stay below the 400MB RSS ceiling during that run.

## CI job exit behavior

The local integration test must exit nonzero when a performance budget is
exceeded. The ported Argo workflow must preserve that exit status and report
a failed phase; this is not yet verified on ardenone-cluster. Record the
actual workflow result before counting it as a release or phase gate.

## Plan Reference

- **§10 Phase 2 exit gate**: Load test: 20 projects × 5 workers × 300 beads synthetic run completes within responsiveness budget
- **§14.2 bullet 5**: Load-test driver for performance budget verification

Feeds into hoop-ttb.7.11 performance budget verification.
