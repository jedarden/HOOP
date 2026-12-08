# HOOP Forgejo CI webhook

HOOP's source of truth is Forgejo. Its ardenone-cluster CI port is tracked by
`declarat-33d4f455` and is not yet live. The `ci-generic-sensor` has no HOOP
route, so pushing `main` currently does not demonstrate a HOOP CI run.

## Configure the port

Use `declarative-config/docs/spot-exit/ci-skeleton.md` for the maintained
procedure. In `declarative-config`, add `jedarden/HOOP` to the appropriate
push dependency filter in
`k8s/ardenone-cluster/argo-events/ci-generic-sensor.yml` and add a matching
trigger that submits the HOOP workflow. The existing `rust-run` dependency
handles on-demand requests, not pushes. Add the HOOP-specific workflow steps
under `k8s/ardenone-cluster/ci/`. Shared
`argo-ci-templates` steps should be reused for Rust, Node, and container
builds. The workflow runs in namespace `ci` with the required lane policy.

Register a **Forgejo push webhook** for the HOOP repository. Its endpoint is
`https://webhooks-ardenone-cluster.ardenone.com/ci-push`; use the bearer header
and secret handoff described in the CI skeleton. Never print or paste the
token into a shell command, document, or log. The planned HOOP push dependency
must filter events to `main`; its code-change filter must be set during the
port. Use a code push for verification, since a docs-only push may be filtered
out once that policy is installed.

## Verify delivery

After a real code push to `main`, check the Forgejo webhook delivery status,
then inspect the workflow and logs through the read-only cluster proxy:
Set `workflow_name` to the matching HOOP run from the first command.

```bash
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get workflows --sort-by=.metadata.creationTimestamp
workflow_name='REPLACE_WITH_HOOP_WORKFLOW_NAME'
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get workflow "$workflow_name" -o yaml
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get pods -l "workflows.argoproj.io/workflow=$workflow_name"
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci logs -l "workflows.argoproj.io/workflow=$workflow_name" -c main --prefix=true
```

Match the workflow's repository and revision to the push, and require
`Succeeded`. If no workflow appears, inspect the Sensor's status and logs in
the `argo-events` namespace with read-only `kubectl get` and `kubectl logs`.
Do not treat a successful webhook response alone as test success.
