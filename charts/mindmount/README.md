# mindmount

![Version: 0.1.0](https://img.shields.io/badge/Version-0.1.0-informational?style=flat-square) ![Type: application](https://img.shields.io/badge/Type-application-informational?style=flat-square) ![AppVersion: 0.1.0](https://img.shields.io/badge/AppVersion-0.1.0-informational?style=flat-square)

The mindmount server, a shared file system for AI agents, on Postgres and an S3-compatible store. Back to the [docs index](../../docs/guide/README.md).

The chart installs the **server only**. Postgres 17+ and an S3-compatible bucket are yours:
you point the chart at them. The mount stays a sidecar in the pod that needs files, see
[the mount on Kubernetes](../../docs/guide/deploy/kubernetes.md).

## Requirements

- Kubernetes: `>=1.29.0-0`, Helm 3.8 or later.
- A Postgres database with two login roles: an owner role for the migrations, and a separate
  non-owner role for the server (see [production setup](../../docs/guide/production.md#production-setup)).
- An S3-compatible bucket and credentials for it.
- A server image. No public image is published yet, so build it from the repo root
  (`docker build -t <registry>/mindmount-server .`) and set `image.repository`.

## Install

Make the Secrets first. The chart creates none, because the migrate Job runs before the chart's
own resources exist and a Secret made from values would sit in Helm's release history.

```bash
kubectl create secret generic mindmount-migrate \
  --from-literal=MINDMOUNT_MIGRATE_DATABASE_URL='postgres://owner:…@db:5432/mindmount'
kubectl create secret generic mindmount-server \
  --from-literal=MINDMOUNT_DATABASE_URL='postgres://mindmount_server:…@db:5432/mindmount' \
  --from-literal=AWS_ACCESS_KEY_ID=… --from-literal=AWS_SECRET_ACCESS_KEY=…
```

```bash
helm install mindmount ./charts/mindmount \
  --set image.repository=<registry>/mindmount-server \
  --set existingSecret.secretName=mindmount-server \
  --set migrations.existingSecret.secretName=mindmount-migrate \
  --set-file config=mindmount.toml
```

## Settings

The server reads a TOML file and every key as a `MINDMOUNT_*` variable, the variable first
(see [configuration](../../docs/guide/production.md#configuration)). The chart passes them any
of these ways, together or apart:

- **`config`:** the TOML as one string, run through `tpl`, kept in a ConfigMap and mounted at
  `/etc/mindmount/mindmount.toml`. It is a string, not a map: Helm's `toToml` turns the integer
  `4` into `4.0`. Empty means no file. Change it and the pods roll.
- **`env`:** one entry per variable, with a `value` or a `valueFrom` (`secretKeyRef`,
  `configMapKeyRef`). Each value can come from a different Secret.
- **`envFrom`** and **`existingSecret.secretName`:** load every key of a ConfigMap or a Secret.
- **Your own file:** mount it with `extraVolumes` and `extraVolumeMounts` and set
  `MINDMOUNT_CONFIG` in `env`.

Never put a password in `config`. Settings that are not secret (the bucket, the issuers, the
limits) go in `config` or in env. A token issuer's public key is not a secret: use `jwks_url`,
or mount the key file. `containerPorts` must match `listen_addr` and `metrics_listen_addr`.

## Deploying

1. **Migrate once, then roll the server.** The migrate Job is a Helm hook
   (`pre-install,pre-upgrade`): `helm install` and `helm upgrade` run it to the end, then roll
   the server. A first install needs the install hook (the database is empty), and Helm runs
   only that one on a first install, also with `helm upgrade --install`. A failed Job fails
   the upgrade and the old pods keep running. Two runs at once are safe.
2. **Roll the server.** `/ready` is the readiness probe and `/health` the liveness probe. On
   SIGTERM `/ready` turns 503 and the pod keeps serving for `shutdown_drain_secs` (5), so
   `terminationGracePeriodSeconds` (30) must exceed it plus your longest request.
3. **Check.** `/ready` answers 200, `/metrics` answers on the metrics port (it is not
   authenticated; keep it inside the cluster), and the `job_runs` table shows the background
   jobs running. The server does not check the schema when it starts: a server started before
   the migrations ran fails on the first query that needs them.

Several copies share one database and one bucket: set `replicaCount` or `autoscaling`, the same
`config` on every copy. Connections per copy, the lock table and PgBouncer are explained under
[several instances](../../docs/guide/production.md#production-setup).

### Argo CD and Flux

- **Flux** runs Helm hooks as Helm does.
- **Argo CD** maps both hooks to `PreSync` and runs the Job on every sync. A Secret that
  External Secrets makes in the same application appears only after `PreSync` unless you order
  it with sync waves.
- **`migrations.useHelmHooks: false`** renders the Job as a plain resource named with the
  release revision. Nothing then orders it before the rollout: your pipeline must wait for the
  Job to finish before it rolls the server. Without that the server starts on an old schema.

## Optional resources

Off by default: `ingress`, `httpRoute` (Gateway API), `autoscaling`, `podDisruptionBudget`,
`serviceMonitor` (Prometheus Operator, scrapes a second Service for `/metrics`), `networkPolicy`.
`extraObjects` installs any other object with the release.

## Extending

`extraContainers`, `extraInitContainers`, `extraVolumes` and `extraVolumeMounts` take plain
lists, run through `tpl`. A native sidecar (an init container with `restartPolicy: Always`)
goes in `extraInitContainers`. The migrate Job has its own four under `migrations`: a sidecar
meant for the server must not keep the Job from finishing.

## Tests

```bash
helm lint --strict -f charts/mindmount/ci/default-values.yaml charts/mindmount
helm unittest charts/mindmount
```

CI also checks every `ci/*-values.yaml` with `kubeconform` and installs the chart on kind.

## Values

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| affinity | object | `{}` | Affinity. |
| autoscaling.behavior | object | `{}` | Scaling behavior, in autoscaling/v2 form. |
| autoscaling.enabled | bool | `false` | Add a HorizontalPodAutoscaler. |
| autoscaling.maxReplicas | int | `5` | Highest number of pods. |
| autoscaling.metrics | list | `[]` | Extra metrics, in autoscaling/v2 form. Replaces the CPU target when set. |
| autoscaling.minReplicas | int | `2` | Lowest number of pods. |
| autoscaling.targetCPUUtilizationPercentage | int | `80` | Target average CPU use, as a percentage of the CPU request. The pods need `resources.requests.cpu`. A value above 100 is valid. |
| commonLabels | object | `{}` | Labels added to every resource. |
| config | string | `""` | The server settings as a TOML file (see mindmount.example.toml), run through `tpl` and mounted at `/etc/mindmount/mindmount.toml`. Empty: no file, and the server runs on its defaults plus the environment. Secrets do not belong here: pass them with `env`, `envFrom` or `existingSecret`. An environment variable overrides the file. |
| configMountPath | string | `"/etc/mindmount"` | Where the rendered `config` file is mounted. `MINDMOUNT_CONFIG` points at it. |
| containerPorts | object | `{"http":7070,"metrics":9464}` | Ports inside the container. They must match `listen_addr` and `metrics_listen_addr` in the settings (the defaults are 7070 and 9464). |
| deploymentAnnotations | object | `{}` | Annotations on the Deployment (not the pods). |
| dnsConfig | object | `{}` | DNS config of the pod, as in the Kubernetes Pod. |
| dnsPolicy | string | `""` | DNS policy of the pod. |
| env | list | `[]` | Environment variables of the server: a list of `name` with `value` or `valueFrom` (`secretKeyRef`, `configMapKeyRef`). Run through `tpl`. |
| envFrom | list | `[]` | Sources of environment variables of the server: a list of `secretRef` or `configMapRef`. Run through `tpl`. |
| existingSecret.secretName | string | `""` | Name of a Secret you made; all its keys become environment variables of the server (for example `MINDMOUNT_DATABASE_URL`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`). The chart creates no Secret. |
| extraContainers | list | `[]` | Extra containers (sidecars) in the server pod. Run through `tpl`. |
| extraInitContainers | list | `[]` | Extra init containers in the server pod. A native sidecar (`restartPolicy: Always`) works here too. Run through `tpl`. |
| extraObjects | list | `[]` | Extra objects to install with the release: a list of objects, or of strings run through `tpl`. |
| extraVolumeMounts | list | `[]` | Extra mounts of the server container. Run through `tpl`. |
| extraVolumes | list | `[]` | Extra pod volumes. Run through `tpl`. |
| fullnameOverride | string | `""` | Replaces the whole resource name prefix. |
| hostAliases | list | `[]` | Extra `/etc/hosts` entries, as in the Kubernetes Pod. |
| httpRoute.annotations | object | `{}` | Annotations on the HTTPRoute. |
| httpRoute.enabled | bool | `false` | Add a Gateway API HTTPRoute (the Gateway API CRDs must be installed). |
| httpRoute.hostnames | list | `[]` | Host names the route answers to. |
| httpRoute.parentRefs | list | `[]` | Gateways the route attaches to. |
| httpRoute.rules | list | `[]` | Rules. Empty: one rule that sends every path to the Service. |
| image.digest | string | `""` | Image digest (`sha256:...`). Wins over `tag` when set. |
| image.pullPolicy | string | `"IfNotPresent"` | Image pull policy. |
| image.repository | string | `""` | Server image repository. Required: no public image is published yet. |
| image.tag | string | `""` | Image tag. Defaults to the chart's `appVersion`. |
| imagePullSecrets | list | `[]` | Secrets that hold registry credentials, for example `[{name: regcred}]`. |
| ingress.annotations | object | `{}` | Annotations on the Ingress. |
| ingress.className | string | `""` | Ingress class name. |
| ingress.enabled | bool | `false` | Add an Ingress. |
| ingress.hosts | list | `[{"host":"mindmount.example.com","paths":[{"path":"/","pathType":"Prefix"}]}]` | Hosts and their paths. |
| ingress.tls | list | `[]` | TLS blocks, as in the Kubernetes Ingress. |
| lifecycle | object | `{}` | Container lifecycle hooks. A `preStop` sleep keeps a pod in service a few seconds longer, for load balancers that remove it slowly. Keep `terminationGracePeriodSeconds` above it. |
| livenessProbe | object | `{"failureThreshold":3,"httpGet":{"path":"/health","port":"http"},"periodSeconds":10,"timeoutSeconds":2}` | Probes. Full objects, so you can replace any field. `/health` says the process is up; `/ready` turns 503 on SIGTERM, so a pod that is shutting down leaves the load balancer. |
| metrics.service.enabled | bool | `false` | Create a second Service for `/metrics`. It is also created when `serviceMonitor.enabled`. `/metrics` is unauthenticated: keep it inside the cluster. |
| metrics.service.port | int | `9464` | Port of the metrics Service. |
| migrations.activeDeadlineSeconds | int | `600` | Deadline of the Job. |
| migrations.annotations | object | `{}` | Annotations on the Job itself, for example Argo CD hook annotations. With `useHelmHooks: true` they are added to the Helm hook annotations. |
| migrations.backoffLimit | int | `3` | Retries of a failed run. Two runs at once are safe. |
| migrations.env | list | `[]` | Environment variables of the Job, as for `env`. |
| migrations.envFrom | list | `[]` | Environment sources of the Job, as for `envFrom`. |
| migrations.existingSecret.secretName | string | `""` | Secret with `MINDMOUNT_MIGRATE_DATABASE_URL`, the owner role's connection string, straight to Postgres (not through PgBouncer). It must exist before the install. The chart creates no Secret. |
| migrations.extraContainers | list | `[]` | Extra containers in the Job pod. A container that never exits keeps the Job from finishing. |
| migrations.extraInitContainers | list | `[]` | Extra init containers in the Job pod. |
| migrations.extraVolumeMounts | list | `[]` | Extra mounts of the Job container. |
| migrations.extraVolumes | list | `[]` | Extra volumes of the Job pod. |
| migrations.podAnnotations | object | `{}` | Annotations on the Job pod. |
| migrations.resources | object | `{}` | Resources of the Job container. |
| migrations.serviceAccountName | string | `""` | Service account of the Job. A hook Job runs before the chart's service account exists, so the default is the namespace's. With `useHelmHooks: false` the chart's account is used. |
| migrations.ttlSecondsAfterFinished | int | `3600` | Seconds a finished Job stays before Kubernetes removes it. |
| migrations.useHelmHooks | bool | `true` | Run the migrations as a Helm hook (`pre-install,pre-upgrade`): the server rolls out after the Job succeeds. Set `false` for tools that do not run Helm hooks well: the Job is then a plain resource named with the release revision, and your pipeline must wait for it before the rollout. |
| nameOverride | string | `""` | Replaces the chart name in resource names. |
| networkPolicy.enabled | bool | `false` | Add a NetworkPolicy for the server pods. |
| networkPolicy.extraIngress | list | `[]` | Extra ingress rules, as in the Kubernetes NetworkPolicy. |
| networkPolicy.ingressFrom | list | `[]` | Allowed sources for the API port, as `from` entries. Empty: from anywhere. |
| networkPolicy.metricsFrom | list | `[]` | Allowed sources for the metrics port, as `from` entries. Empty: from anywhere. |
| nodeSelector | object | `{}` | Node selector. |
| podAnnotations | object | `{}` | Annotations on the server pods. |
| podDisruptionBudget.enabled | bool | `false` | Add a PodDisruptionBudget. |
| podDisruptionBudget.maxUnavailable | int | `1` | Pods that may be down at once. |
| podDisruptionBudget.minAvailable | string | `""` | Pods that must stay up. Set one of `minAvailable` and `maxUnavailable`. |
| podDisruptionBudget.unhealthyPodEvictionPolicy | string | `""` | `IfHealthyBudget` or `AlwaysAllow`. |
| podLabels | object | `{}` | Labels on the server pods. |
| podSecurityContext | object | `{"runAsGroup":10001,"runAsNonRoot":true,"runAsUser":10001,"seccompProfile":{"type":"RuntimeDefault"}}` | Pod security context: non-root, as the image's user. |
| priorityClassName | string | `""` | Priority class name. |
| readinessProbe.failureThreshold | int | `3` |  |
| readinessProbe.httpGet.path | string | `"/ready"` |  |
| readinessProbe.httpGet.port | string | `"http"` |  |
| readinessProbe.periodSeconds | int | `5` |  |
| readinessProbe.timeoutSeconds | int | `2` |  |
| replicaCount | int | `1` | Number of server pods. Ignored when `autoscaling.enabled`. The server supports several copies on one database and one bucket. |
| resources | object | `{}` | Resources of the server container. Empty: none set. |
| revisionHistoryLimit | int | `3` | Old ReplicaSets kept. |
| runtimeClassName | string | `""` | Runtime class name (for example `gvisor`). |
| securityContext | object | `{"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"]},"readOnlyRootFilesystem":true}` | Container security context. The server writes no files while it runs. |
| service.annotations | object | `{}` | Annotations on the Service. |
| service.labels | object | `{}` | Labels on the Service. |
| service.port | int | `7070` | Service port of the API. |
| service.type | string | `"ClusterIP"` | Service type. |
| serviceAccount.annotations | object | `{}` | Annotations on the service account, for example an IRSA role ARN. |
| serviceAccount.automountServiceAccountToken | bool | `false` | Mount the service account token. The server does not call the Kubernetes API. |
| serviceAccount.create | bool | `true` | Create a service account for the server pods. |
| serviceAccount.name | string | `""` | Name of the service account. Generated when empty and `create` is true. |
| serviceMonitor.enabled | bool | `false` | Add a Prometheus Operator ServiceMonitor for `/metrics`. |
| serviceMonitor.honorLabels | bool | `false` | Keep the labels of the scraped metrics when they clash with the target's labels. |
| serviceMonitor.interval | string | `"30s"` | Scrape interval. |
| serviceMonitor.labels | object | `{}` | Extra labels on the ServiceMonitor, for example the `release` label that a Prometheus selects on. |
| serviceMonitor.metricRelabelings | list | `[]` | Metric relabelings, as in the ServiceMonitor endpoint. |
| serviceMonitor.namespace | string | `""` | Namespace of the ServiceMonitor. Empty: the release namespace. |
| serviceMonitor.relabelings | list | `[]` | Relabelings, as in the ServiceMonitor endpoint. |
| serviceMonitor.scrapeTimeout | string | `""` | Scrape timeout. Empty: the Prometheus default. |
| startupProbe.failureThreshold | int | `30` |  |
| startupProbe.httpGet.path | string | `"/ready"` |  |
| startupProbe.httpGet.port | string | `"http"` |  |
| startupProbe.periodSeconds | int | `2` |  |
| strategy | object | `{"rollingUpdate":{"maxSurge":"25%","maxUnavailable":0},"type":"RollingUpdate"}` | Deployment update strategy. |
| terminationGracePeriodSeconds | int | `30` | Time Kubernetes waits before it kills a pod. It must exceed `shutdown_drain_secs` (default 5) plus the longest request in flight. |
| tolerations | list | `[]` | Tolerations. |
| topologySpreadConstraints | list | `[]` | Topology spread constraints. `labelSelector` defaults to the chart's selector labels. |
