---
sidebar_position: 2
---

# Architecture

Pinglow follows a controller-workers architecture:

![Pinglow Architecture](/img/pinglow_architecture.svg)

## Components

- **Controller:** watches the Pinglow custom resources, schedules Checks, processes results, stores them in TimescaleDB and sends Telegram notifications. It also serves the REST API and the agent gateway, on the same Service.
- **Runners:** consume jobs for the cluster from a Redis stream, execute Scripts or built-in collectors, and publish the results to a second stream. Jobs reference their Script by name; the controller keeps one copy of each Script in Redis.
- **Agents:** connect outbound to the controller with long polling, execute allowlisted Checks assigned to their target, and submit the results. They never connect to Redis.
- **Redis:** carries jobs and results between the controller and the runners, and holds the queued agent jobs.
- **TimescaleDB:** stores Check results and performance data.
- **[Web frontend](https://github.com/sbettid/pinglow-frontend):** uses the REST API, with OIDC login through your identity provider.

Passive Checks are not executed by Pinglow: external systems submit their results to the REST API.

## Where Checks run

Active Checks have exactly one execution type, a referenced Script or a typed built-in collector (`ping`, `http`, `disk`, `memory` or `load`). Runners and agents use the same executor. `runOn` selects the environment:

| `runOn` | Executed by |
| --- | --- |
| `cluster` (default) | a runner |
| `agent/<id>` | the agent with that target: a host agent, or a node agent (`<id>` is the node name, with dots replaced by hyphens) |
| `agent/kube-cluster` | any one node agent |

## Agents

**Host agents** run as a systemd service on Linux machines, inside or outside the cluster. They use a pre-generated API key, and their allowlist is part of their local configuration. The chart creates no Ingress or other external exposure, so remote agents need a private HTTPS path that you configure, such as a VPN or an authenticated reverse proxy.

**Node agents** are deployed by the chart when `nodeMonitoring.enabled` is set. Each one enrolls with its pod's ServiceAccount token, which the controller verifies, and receives a key for its node. The keys are kept in a separate namespace and rotated. The controller creates the configured `memory`, `disk` and `load` Checks for every node, grouped by node. A node agent may also run Checks listed in `nodeMonitoring.checks`; only those can run Scripts or receive Secrets, and the controller enforces this when it hands out jobs. See [Node monitoring](/docs/deployment/values#node-monitoring-nodemonitoring).

## Security boundaries

- Runners live in a dedicated namespace, separate from the controller and its Secrets, and have no Kubernetes API token.
- Redis stays private in the controller namespace. The runner has its own Redis ACL user, limited to the check and result streams and read access to Scripts.
- Scripts run as a user separate from the runner or agent process.
- Node agents mount no node files. For disk collectors they mount only an empty directory on each monitored filesystem.
- The chart generates distinct passwords and Secrets when credentials are not externally managed.
