# Argo CI manifests

The deployable HOOP workflows belong in `declarative-config/k8s/ardenone-cluster/ci/`, with push routing in `declarative-config/k8s/ardenone-cluster/argo-events/ci-generic-sensor.yml`. ArgoCD reconciles those manifests. The old templates in this repository were duplicate, undeployed copies, so they were removed.

Use the shared `rust-verify`, `node-verify`, and `container-build` WorkflowTemplates for common checks. Put HOOP-specific browser tests and security scans in the GitOps repository, with the `ci` lane header and explicit resource limits. A HOOP push route must be installed and proven by a successful workflow before treating a push as CI verification.
