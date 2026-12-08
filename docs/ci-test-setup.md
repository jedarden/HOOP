# HOOP CI test setup

HOOP's CI target is Argo Workflows on **ardenone-cluster**, namespace `ci`.
The HOOP push route and workflow are not yet installed there. The port is tracked
by `declarat-33d4f455` (move-list row 34). Until a real push produces a successful
HOOP workflow, verify code locally; a push is not evidence that CI ran.

## Port contract

The GitOps source is `declarative-config`. Follow
`docs/spot-exit/ci-skeleton.md` there. The shared `argo-ci-templates` library
provides `rust-verify`, `node-verify`, and `container-build`; put HOOP-specific
steps such as Playwright and security scanning in narrowly scoped templates.
The single `k8s/ardenone-cluster/argo-events/ci-generic-sensor.yml` Sensor
routes Forgejo push events. Add a HOOP push dependency with a `jedarden/HOOP`
repository filter and a matching trigger that submits the HOOP workflow;
the existing `rust-run` dependency handles on-demand requests, not pushes.
Filter the new dependency to `main` and decide its code-change filter as part
of the port. Configure the Forgejo push webhook at
`https://webhooks-ardenone-cluster.ardenone.com/ci-push` using the documented
secret handoff. Do not copy a webhook secret into a command or document.

Every HOOP workflow must run in `ci` with `ci-workflow` service account,
`ci-runner` priority class, the `ardenone.com/ci-runner` toleration, the
`dell-micro-bravo` node selector, a `ci-lanes` semaphore, and explicit resource
requests and limits. Keep the GitOps manifest as the source of truth.

## Inspect a run after a real push

These commands are read-only and use the ardenone-cluster proxy:
Set `workflow_name` to the matching HOOP run from the first command.

```bash
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get workflows --sort-by=.metadata.creationTimestamp
workflow_name='REPLACE_WITH_HOOP_WORKFLOW_NAME'
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get workflow "$workflow_name" -o yaml
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci get pods -l "workflows.argoproj.io/workflow=$workflow_name"
kubectl --server=http://traefik-ardenone-cluster:8001 -n ci logs -l "workflows.argoproj.io/workflow=$workflow_name" -c main --prefix=true
```

Confirm the workflow belongs to the HOOP push commit, has phase `Succeeded`,
and includes the required Rust, Node, browser, and security checks before
recording it as CI evidence. If no HOOP workflow appears, inspect the Forgejo
webhook delivery and the Sensor route in `declarative-config`; keep local
verification as the gate until the port is live.
