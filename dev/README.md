## Local development with Kind

Run the controller, runner, dependencies, and node-agent DaemonSet in a
dedicated Kind cluster:

```bash
./dev/pinglow kind dev@example.com
```

The helper creates the `pinglow-dev` Kind cluster if needed, or reuses it if
healthy. Because this cluster is disposable, it deletes and recreates it if
the control plane is unavailable or its node does not become ready. The helper
deploys Redis, TimescaleDB, and Keycloak in the cluster, then installs Pinglow's
CRDs, creates the `pinglow` namespace and an email-based viewer binding plus a
group-based admin binding, applies sample checks, deploys the controller, runner,
and node agents in Kind, and starts one more agent on your machine. Redis and TimescaleDB are rendered from the
Pinglow Helm chart and applied to Kind; only their templates are selected, so
dependencies, controller, runner and node agents are deployed in separate steps. Dependency image versions therefore stay defined in one place.
Keycloak is deployed from the local development manifests. The helper uses
ephemeral storage for Redis and TimescaleDB, so their data is lost if those
pods are recreated. If upgrading from a previous setup that used persistent
volumes, the helper recreates those StatefulSets to switch to ephemeral storage
and leaves their existing PVCs untouched. It port-forwards the dependencies to
localhost ports 6379, 5432, and 8081 while they are needed, and stops those
forwards when a forward or the local agent exits. Keycloak imports the local realm,
where user `dev` belongs to the `pinglow-admins` group and the `pinglow` client
includes groups in the ID token. This exercises group mapping and verifies
that the admin group binding takes precedence over the email viewer binding.
The heartbeat runs every minute without external dependencies, reports the
current UTC time, and records hour/minute metrics for the performance chart.
The agent runs an allowlisted copy of the heartbeat Check plus ping, HTTP,
disk, memory, and load collectors against the local machine. The host running
the local agent must have `ping` installed. Cluster examples also include
loopback ping and HTTP checks executed by the runner. Its API key is read from the
development cluster's generated Secret and written only to a temporary file
removed when the helper exits. The local agent config disables UID/GID
switching because developer-launched processes do not have
`CAP_SETUID`/`CAP_SETGID`; the runner and node agents in Kind do switch users. Environment clearing and the seccomp
process-inspection filter still apply; Landlock filesystem confinement is
temporarily disabled. Do not copy those development settings into a deployed
service.
The helper uses a temporary kubeconfig for this cluster and does not change the
current kubectl context. Both local execution components need Python 3 with
the `venv` module for the script examples. The user email must match the email
of a Keycloak user.

## Controller, runner, and node monitoring in Kind

`./dev/pinglow kind <user-email>` builds and loads local controller, runner,
and node-agent images, deploys them in Kind, and starts port-forwards for Redis,
TimescaleDB, Keycloak, and the Pinglow service. Local image tags match the chart
repositories (`localhost/pinglow:dev`, `localhost/pinglow-runner:dev`,
`localhost/pinglow-agent:dev`) used by Kind.
The frontend remains outside the helper and can be started manually in the
frontend repository.

The helper enables HTTP for node agents inside the cluster. A sidecar lets the
controller reach Keycloak at `localhost:8081`, the same URL as your browser. No
separate node-monitoring script or manual image build is required.

After the helper is running, inspect:

```bash
kubectl get nodes
kubectl get daemonset,pod -A -l app.kubernetes.io/name=pinglow-node-agent
kubectl get apikeybindings.pinglow.io -n pinglow-node-credentials
kubectl get secrets -n pinglow-node-credentials
kubectl get checks.pinglow.io -A
kubectl logs -n <agent-namespace> -l app.kubernetes.io/name=pinglow-node-agent
```

The helper enables memory, disk (`/`) and load collectors for every node.
Additional `nodeMonitoring.checks` are exact-name allowlist entries for
user-created `Check` resources; the helper does not create those resources.
Development HTTP is enabled only inside this helper. Production node agents must
use HTTPS.

Build or run an individual component with the same helper:

```bash
./dev/pinglow build all
./dev/pinglow build agent
./dev/pinglow run agent /path/to/agent.yaml
```

In a second terminal, run the frontend in Vite development mode:

```bash
cd ../pinglow-frontend/client
npm run dev
```

Open `http://localhost:5173` and sign in using Keycloak user `dev` / `dev`.
The local Keycloak client uses issuer `http://localhost:8081/realms/pinglow`
and redirect URI `http://localhost:5173/api/auth/callback`. The local
development dependency credentials are `pinglow` / `pinglow` for the database and controller Redis.
The helper uses a separate runner Redis password, `pinglow-runner` by default;
override it with `REDIS_RUNNER_PASSWORD`. Keycloak's admin credentials are
`admin` / `admin`. These credentials are for local development only.