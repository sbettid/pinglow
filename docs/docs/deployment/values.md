---
sidebar_position: 5
---

# Helm values reference

All the options of the chart, with their defaults, as found in `charts/pinglow/values.yaml`.

## Controller (`pinglow`)

| Value | Default | Description |
| --- | --- | --- |
| `pinglow.db.secretName` | `pinglow-db-credentials` | Secret with `DB_HOST`, `DB_USER` and `DB_USER_PASSWORD` of an external database. Ignored when `timescaledb.enabled=true`. |
| `pinglow.dbRetentionCheckResults` | `"7 days"` | Retention of check results. Any PostgreSQL `INTERVAL`, see [data retention](/docs/deployment/#data-retention-configuration). |
| `pinglow.dbRetentionPerfData` | `"7 days"` | Retention of performance data. |
| `pinglow.OidcEnvFromSecret` | `pinglow-oidc` | Secret with the OIDC settings. Optional: if the Secret does not exist OIDC is disabled. See [OIDC authentication](/docs/deployment/oidc). |
| `pinglow.extraCAConfigMap` | `""` | ConfigMap with a `ca.crt` key, trusted when contacting the OIDC provider. |
| `pinglow.resources` | requests `250m` / `256Mi`, limits `500m` / `512Mi` | CPU and memory of the controller. |

## Runner (`runner`)

The runners execute the checks. Their number is only adjusted automatically when `keda.enabled=true`; otherwise `minReplicas` replicas are run.
The runner container starts as UID `0` with only `SETUID` and `SETGID` added and all other Linux capabilities dropped. It switches script Checks to the image's dedicated `pinglow-check` account (UID/GID `10001`), clears supplementary groups and capabilities, and installs a seccomp filter blocking cross-process inspection syscalls. **Landlock filesystem confinement is temporarily disabled, with no runtime option to enable it.** Checks share the `pinglow-check` identity and can access files and process information available to that account, including data belonging to other Checks. Only run trusted Checks; do not treat per-Check secrets or workspaces as isolated from other Checks. The runner keeps privilege escalation disabled and uses a read-only root filesystem; its own GID is `10000` for the runner work volume. Clusters with Pod Security policies must allow a root container and `SETUID`/`SETGID` for the runner. Script workspaces use POSIX ACLs and require ACL support on the mounted filesystem. Network access is retained for checks, so use a NetworkPolicy or node firewall to block cloud metadata and other credential endpoints.

| Value | Default | Description |
| --- | --- | --- |
| `runner.namespace` | `<release-name>-runner` | Dedicated namespace for the runner Deployment and KEDA resources. Must differ from the release namespace. |
| `runner.createNamespace` | `true` | Create the runner namespace. Set to `false` if it is provisioned separately. |
| `runner.redis.secretName` | `<release-name>-runner-redis-password` | Runner-only Secret with `REDIS_PASSWORD`, required in both namespaces so Redis can configure its ACL and the runner/KEDA can authenticate. When empty, the chart creates matching Secrets in both namespaces with a distinct password. |
| `runner.minReplicas` | `1` | Minimum (and, without KEDA, fixed) number of runners. |
| `runner.maxReplicas` | `10` | Maximum number of runners. |
| `runner.queueLengthThreshold` | `10` | Number of pending checks in the queue that triggers scaling out. |
| `runner.activationThreshold` | `1` | Number of pending checks needed to activate scaling. |
| `runner.maxConcurrentChecks` | `1` | Maximum checks executing concurrently in each runner pod. |
| `runner.pollingInterval` | `15` | How often, in seconds, KEDA checks the queue. |
| `runner.cooldownPeriod` | `300` | Seconds to wait before scaling down. |
| `runner.resources` | requests `500m` / `256Mi`, limits `1000m` / `512Mi` | CPU and memory of each runner. |

## Agent gateway (`agentGateway`)

| Value | Default | Description |
| --- | --- | --- |
| `agentGateway.service.enabled` | `true` | Creates an internal `ClusterIP` Service for the controller's agent endpoints. The chart does not create an Ingress or LoadBalancer. |

## Node monitoring (`nodeMonitoring`)

Node monitoring deploys a `pinglow-agent` container as a DaemonSet and is
disabled by default. The chart can enroll nodes through projected Kubernetes
ServiceAccount tokens or node pods can use pre-generated API credentials.

| Value | Default | Description |
| --- | --- | --- |
| `nodeMonitoring.enabled` | `false` | Deploys the node agents and creates the node checks. |
| `nodeMonitoring.controllerUrl` | `""` | Base URL node agents use to reach the controller. See [Controller URL](#controller-url). |
| `nodeMonitoring.allowInsecureHttp` | `false` | Allows plain HTTP. Required when `controllerUrl` is empty or starts with `http://`. |
| `nodeMonitoring.extraCAConfigMap` | `""` | ConfigMap in the agent namespace with a `ca.crt` key, trusted by node agents when contacting the controller. |
| `nodeMonitoring.credentialsNamespace` | `pinglow-node-credentials` | Namespace the chart creates for per-node API keys. It must not exist already, and must differ from the release namespace. |
| `nodeMonitoring.agentNamespace` | release namespace | Namespace of the agent DaemonSet. A different one must already exist. |
| `nodeMonitoring.image.repository` | `ghcr.io/sbettid/pinglow-agent` | Node agent image repository. |
| `nodeMonitoring.image.tag` | chart `appVersion` | Node agent image tag. |
| `nodeMonitoring.image.pullPolicy` | `IfNotPresent` | Node agent image pull policy. |
| `nodeMonitoring.intervalSeconds` | `60` | How often each node check runs. |
| `nodeMonitoring.keyTtlHours` | `24` | Age after which a node API key is replaced. `0` disables rotation. |
| `nodeMonitoring.collectors` | `[]` | `memory`, `disk` and `load` collectors. One check is created per collector and node, named `<node-name>-<collector>` and grouped by node. |
| `nodeMonitoring.extraDiskPaths` | `[]` | Extra node paths for disk checks you create yourself. |
| `nodeMonitoring.checks` | `[]` | Names of checks you create yourself that node agents may run. |
| `nodeMonitoring.tolerations` | tolerate everything | Tolerations of the agent pods. |
| `nodeMonitoring.nodeSelector` | `{}` | Node selector of the agent pods. Checks are still created for excluded nodes. |
| `nodeMonitoring.resources` | requests `20m`/`32Mi`, limits `200m`/`128Mi` | Resources of each agent pod. |

### Controller URL

Either set `controllerUrl` to an HTTPS endpoint that you provide in front of the
controller Service (the chart creates no ingress), or leave it empty and set
`allowInsecureHttp: true` to use the in-cluster Service over plain HTTP. In that
case tokens, API keys and check secrets are unencrypted on the cluster network
unless something else, such as a service mesh, encrypts it. If a private CA
signed the endpoint's certificate, put the CA certificate in a ConfigMap in the
agent namespace and set `nodeMonitoring.extraCAConfigMap`:

```bash
kubectl create configmap pinglow-agent-ca -n <agent-namespace> --from-file=ca.crt=./my-ca.crt
```

Agents read it at startup, so restart the DaemonSet after replacing it.

### Checks you write yourself

Add the check's name to `nodeMonitoring.checks` and set `runOn: agent/<node-name>`,
with any dot in the node name replaced by a hyphen, or `agent/kube-cluster` for any
node.

### Disk paths

For each disk path, the agent mounts only an empty `<path>/.pinglow-probe`
directory, which reports the usage of the filesystem it is on. A missing path is
created on the node. Memory and load collectors need no host mounts.

The chart's enrollment uses the agent pod's projected ServiceAccount token, which
the controller validates together with the pod, its DaemonSet and its node. To run
an agent with a pre-generated API key instead, see [Pinglow agent](/docs/deployment/agent).

## Autoscaling (`keda`)

| Value | Default | Description |
| --- | --- | --- |
| `keda.enabled` | `false` | Creates a KEDA `ScaledObject` for the runners, based on the Redis queue. Requires [KEDA](https://keda.sh/docs/latest/deploy/) installed in the cluster. |

## Redis (`redis`)

| Value | Default | Description |
| --- | --- | --- |
| `redis.secretName` | `""` | Controller Secret with a `REDIS_PASSWORD` key. When empty, the chart generates it as `pinglow-redis-password` by default. The runner has a separate ACL user and password. |
| `redis.streamMaxLen` | `10000` | Approximate maximum number of entries in each Redis stream. When a backlog exceeds it, the oldest entries are dropped. |
| `redis.resources` | requests `100m`/`128Mi`, limits `500m`/`512Mi` | Resource requests and limits of the bundled Redis. |

## Bundled TimescaleDB (`timescaledb`)

Single instance for development and testing, see [Deployment](/docs/deployment/#option-b-database-bundled-with-the-chart-development-and-testing).

| Value | Default | Description |
| --- | --- | --- |
| `timescaledb.enabled` | `false` | Deploys TimescaleDB together with Pinglow. |
| `timescaledb.image.repository` | `timescale/timescaledb-ha` | Image repository. |
| `timescaledb.image.tag` | `pg18` | Image tag. |
| `timescaledb.image.pullPolicy` | `IfNotPresent` | Image pull policy. |
| `timescaledb.secretName` | `""` | Own credentials Secret, with `POSTGRES_USER` and the password key. When empty, the chart generates `pinglow-db-credentials`. |
| `timescaledb.username` | `postgres` | Database user of the generated Secret. |
| `timescaledb.database` | `pinglow` | Name of the database. |
| `timescaledb.passwordKey` | `POSTGRES_PASSWORD` | Key holding the password in the credentials Secret. Change it only together with `timescaledb.secretName`: the generated Secret always uses `POSTGRES_PASSWORD`. |
| `timescaledb.persistence.enabled` | `true` | Store the data on a PersistentVolumeClaim. |
| `timescaledb.persistence.storageClassName` | `""` | Storage class of the PVC (cluster default when empty). |
| `timescaledb.persistence.accessModes` | `[ReadWriteOnce]` | PVC access modes. |
| `timescaledb.persistence.size` | `10Gi` | PVC size. |
| `timescaledb.resources` | requests `250m` / `512Mi`, limits `1000m` / `1Gi` | CPU and memory of the database. |
