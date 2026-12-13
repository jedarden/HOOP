# Load test CI gate status

The plan's Phase 2 exit gate requires a synthetic 20 projects × 5 workers ×
300 beads run within the responsiveness budget (plan §10 and §16.8).

The earlier template review documented intended assertions but did not prove
an active CI path. HOOP push CI is installed on ardenone-cluster, but it does
not include a load-test workflow. This gate remains **unproven** until a
load-test workflow is added in
`declarative-config/k8s/ardenone-cluster/ci/` and the full run succeeds on the
same commit used for the phase gate.

## Evidence required

1. A real Forgejo push to `main` creates a HOOP workflow in namespace `ci`.
2. The workflow records the expected HOOP revision and completes as
   `Succeeded`.
3. The full 20 × 5 × 300 run measures API latency, WebSocket fan-out lag,
   and daemon RSS against the plan budgets.
4. Failing a budget causes a nonzero test step and a failed workflow.
5. Record the workflow name, commit, configuration, metrics, and outcome on
   the owning bead.

Read-only inspection:
Set `workflow_name` to the matching HOOP run from the first command.

```bash
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get workflows --sort-by=.metadata.creationTimestamp
workflow_name='REPLACE_WITH_HOOP_WORKFLOW_NAME'
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get workflow "$workflow_name" -o yaml
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get pods -l "workflows.argoproj.io/workflow=$workflow_name"
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci logs -l "workflows.argoproj.io/workflow=$workflow_name" -c main --prefix=true
```

Until then, use [local load-test instructions](load-test.md) and report
their actual result without calling the CI gate complete.
