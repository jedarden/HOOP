# HOOP Forgejo CI webhook

HOOP's source of truth is Forgejo. Its ardenone-cluster CI port is tracked by
`declarat-33d4f455` and is not yet live. The `ci-generic-sensor` has no HOOP
route, so pushing `main` currently does not demonstrate a HOOP CI run.

## Configure the port

Use `declarative-config/docs/spot-exit/ci-skeleton.md` for the maintained
procedure. In `declarative-config`, add `jedarden/HOOP` to the appropriate
repository filter of
`k8s/ardenone-cluster/argo-events/ci-generic-sensor.yml`, and add the
HOOP-specific workflow steps under `k8s/ardenone-cluster/ci/`. Shared
`argo-ci-templates` steps should be reused for Rust, Node, and container
builds. The workflow runs in namespace `ci` with the required lane policy.

Register a **Forgejo push webhook** for the HOOP repository. Its endpoint is
`https://webhooks-ardenone-cluster.ardenone.com/ci-push`; use the bearer header
and secret handoff described in the CI skeleton. Never print or paste the
token into a shell command, document, or log. The Sensor filters events to
`main`; a push that only changes `.beads/`, `docs/`, or Markdown files may be
intentionally ignored by the lane's path filters.

## Verify delivery

After a real code push to `main`, check the Forgejo webhook delivery status,
then inspect the workflow and logs through the read-only cluster proxy:

```bash
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get workflows --sort-by=.metadata.creationTimestamp
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get workflow <workflow-name> -o yaml
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get pods -l workflows.argoproj.io/workflow=<workflow-name>
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci logs <pod-name> -c main
```

Match the workflow's repository and revision to the push, and require
`Succeeded`. If no workflow appears, inspect the Sensor's status and logs in
the `argo-events` namespace with read-only `kubectl get` and `kubectl logs`.
Do not treat a successful webhook response alone as test success.
