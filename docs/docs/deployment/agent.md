---
sidebar_position: 5
---

import useBaseUrl from '@docusaurus/useBaseUrl';

# Pinglow agent

The agent is a Linux service that connects outbound to Pinglow's controller using HTTPS long-polling. It does not connect to Redis or TimescaleDB. To reach a remote host, expose the controller API through a private VPN or an operator-managed HTTPS reverse proxy.

Updates to deployed agents can then be managed centrally, as outlined in the [associated section](#central-updates).

## Create an agent identity

Create a separate `ApiKeyBinding` for each installed agent. Pinglow creates the API-key Secret (by default `<binding-name>-api-key`, with an `API_KEY` key). Agent-scoped keys can only use the agent endpoints and cannot be used as operator API keys.

```yaml
apiVersion: pinglow.io/v1alpha1
kind: ApiKeyBinding
metadata:
  name: nas-agent
  namespace: pinglow
spec:
  role: operator
  agent_targets:
    - nas
    - linux-hosts
```

`agent_targets` lists every queue the agent may consume. The binding above authorizes this agent for both `agent/nas` and `agent/linux-hosts`. A Check's `runOn: agent/<target>` selects its queue; this agent can run Checks for either target as long as their names are in `allowedChecks`. To share a target such as `linux-hosts` across machines, give each agent its own binding and key with that target. The agents then compete for jobs in the shared queue, with at-least-once delivery.

The `agentId` in the agent YAML is only a local logging label, not a queue target or limit. For example, the agent can keep `agentId: nas` while consuming both `agent/nas` and `agent/linux-hosts`; `runOn` and the API-key binding determine the target.

## Installation

The agent can be installed as a Linux systemd service or run as a container.
The Linux method is the most complete supported installation today, including
the Check privilege-drop and workspace sandbox. The container method needs
additional review and configuration for Check isolation.

### Common setup

Create the agent's `ApiKeyBinding` and make sure the host/container can reach
the controller over HTTPS. The API-key Secret is shared by both installation
methods:

- Linux installer: enter or configure the key for `/etc/pinglow-agent/api-key`.
- Container: mount the `API_KEY` Secret key read-only and set `apiKeyFile`.

Configure the exact allowed Check names for the agent and make sure each Check
uses `runOn: agent/<target>`, where `<target>` is listed in the binding.

### Method 1: Linux binary and systemd service

Before installing, have the binding's API key available. You will need
`curl`, `tar`, `sha256sum`, `sudo`, and `systemd`. Install your distribution's
`acl` package if `setfacl` is not already available.

#### 1. Download and verify the release

Set `VERSION` to the release tag you want to install. The commands below detect `amd64` or `arm64`, download the matching archive and checksum file, verify the archive, and extract it:

```bash
VERSION=vX.Y.Z # replace with the release tag, for example v0.17.0

case "$(uname -m)" in
  x86_64) ARCH=amd64 ;;
  aarch64|arm64) ARCH=arm64 ;;
  *) echo "Unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac

ARCHIVE="pinglow-agent-${VERSION}-linux-${ARCH}.tar.gz"
RELEASE_URL="https://github.com/sbettid/pinglow/releases/download/${VERSION}"
mkdir -p "$HOME/pinglow-agent-install"
cd "$HOME/pinglow-agent-install"
curl --fail --location --remote-name "$RELEASE_URL/$ARCHIVE"
curl --fail --location --remote-name "$RELEASE_URL/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf "$ARCHIVE"
```

The archive contains the agent binary, Check sandbox launcher, example configuration, interactive installer, systemd unit, and a copy of these installation instructions.

#### 2. Install with the bundled script

From the extracted archive directory, run:

```bash
bash ./install-agent.sh
```

Run the installer as your regular user, not with `sudo`; it first checks whether non-interactive `sudo` already works, then authenticates once in the terminal if needed. Privileged operations reuse that authorization.

It checks for existing configuration and API-key files with elevated permissions, so root-owned, unreadable files are preserved instead of mistaken for a first install. The API key is requested without echoing only when no non-empty key exists. On a first install, the script also prompts for the agent ID, controller URL, and allowed Check names. Review the prompts and ensure the allowed names match Checks authorized for that agent.

On subsequent runs the script preserves the existing configuration and API key, updates the binaries and service unit, and restarts the agent service. To rotate the API key, run `bash ./install-agent.sh --rotate-api-key`; it prompts for the replacement without echoing it. The installer does not modify existing service accounts. To change the agent configuration, edit `/etc/pinglow-agent/agent.yaml` yourself.

Check the installed agent version with:

```bash
/usr/local/bin/pinglow-agent -v
```

#### 3. Manual installation

If you prefer not to use the installer, or need to adapt the process for your distribution, follow these steps from the extracted archive directory.

##### Create accounts and install files

Create the service and Check accounts, then install the binaries, example configuration, and systemd unit:

```bash
sudo -A bash -eu <<'EOF'
useradd -r -U -d /var/lib/pinglow-agent -s /usr/sbin/nologin -m pinglow-agent
useradd -r -U -M -d /nonexistent -s /usr/sbin/nologin pinglow-check
install -d -o root -g pinglow-agent -m 0750 /etc/pinglow-agent
install -d -o pinglow-agent -g pinglow-agent -m 0750 \
  /var/lib/pinglow-agent/checks
install -o root -g root -m 0755 pinglow-agent /usr/local/bin/pinglow-agent
install -o root -g pinglow-agent -m 0750 pinglow-check-launcher \
  /usr/local/bin/pinglow-check-launcher
install -o root -g root -m 0644 agent.example.yaml /etc/pinglow-agent/agent.yaml
install -o root -g root -m 0644 pinglow-agent.service \
  /etc/systemd/system/pinglow-agent.service
EOF
```

##### Configure the API key and agent

Enter the API key without echoing it, write it to `/etc/pinglow-agent/api-key` with owner `root:root` and mode `0600`, then grant read access only to the agent service account with an ACL:

```bash
read -r -s -p "Agent API key: " API_KEY
printf '\n'
printf '%s' "$API_KEY" | sudo -A install -o root -g root -m 0600 \
  /dev/stdin /etc/pinglow-agent/api-key
unset API_KEY
sudo -A setfacl -m u:pinglow-agent:r /etc/pinglow-agent/api-key
```

Do not put the key in the YAML file or command-line arguments. The ACL keeps the key unavailable to Check subprocesses.

Example `/etc/pinglow-agent/agent.yaml`:

```yaml
agentId: nas
controllerUrl: https://pinglow.example.net
apiKeyFile: /etc/pinglow-agent/api-key
allowedChecks:
  - nas-disk
  - nas-memory
checksBasePath: /var/lib/pinglow-agent/checks
executionTimeoutSeconds: 120
```

##### Start and check the service

Use the systemd unit from the release archive, review it for your distribution, then enable it:

```bash
sudo -A systemctl daemon-reload
sudo -A systemctl enable --now pinglow-agent
sudo -A journalctl -u pinglow-agent -f
```

#### 4. Linux runtime and security requirements

For the Linux installation, use the HTTPS controller URL reachable from this host, and allow only the exact Check names approved for it. Each Check must also use `runOn: agent/<target>`, where `<target>` is listed in this agent's `ApiKeyBinding`.

Keep `dropPrivileges` enabled in service deployments. Each script Check runs
as the dedicated `pinglow-check` account, separate from `pinglow-agent`.
Supplementary groups, capabilities, and inherited non-standard file
descriptors are cleared. A seccomp filter blocks cross-process inspection
syscalls, but it does not replace filesystem confinement. Outbound networking
remains available for monitoring and Python package installation.

Only run trusted Checks. Per-Check secrets and workspaces are not isolated from
one another.

The <a href={useBaseUrl('/downloads/pinglow-agent.service')} download>systemd
unit</a> is available to download and is also included in each agent release
archive.

### Method 2: Container with pre-generated credentials

The container is an alternative installation method, not an exact equivalent
of the Linux systemd service. It needs additional review for filesystem,
network, and privilege isolation.

Create the binding using the common setup above. For example:

```yaml
apiVersion: pinglow.io/v1alpha1
kind: ApiKeyBinding
metadata:
  name: node-agent
spec:
  role: operator
  agent_targets:
    - node-target
```

Mount the binding's API-key Secret read-only and configure the agent:

```yaml
agentId: node-agent
controllerUrl: https://pinglow.example.net
apiKeyFile: /var/run/secrets/pinglow-agent/API_KEY
allowedChecks:
  - node-memory
  - node-disk
checksBasePath: /var/lib/pinglow-agent/checks
executionTimeoutSeconds: 120
dropPrivileges: false
```

The usual Secret key is `API_KEY`. Mount it as a file rather than passing it as
a command-line argument or environment variable.

`dropPrivileges: false` is suitable only for controlled development or a
runtime whose Check isolation is separately designed and tested. It is not
equivalent to the Linux systemd setuid/ACL sandbox. In particular, do not
enable scripts in a container that lacks a reviewed privilege-drop/sandbox
design.

The container also needs:

- HTTPS access to the controller (or an explicitly isolated development-only
  HTTP exception);
- the exact `runOn: agent/<target>` target authorized by the binding;
- exact `allowedChecks` entries;
- read-only host proc/fs mounts for host collectors; and
- `pinglow-check-launcher` if script execution is enabled.

The API-key Secret is mounted into the agent container only; Kubernetes RBAC
should not grant the agent pod read access to unrelated Secrets.

## Central updates

Central updates are available to Linux service agents running Pinglow agent
0.21.0 or later. Administrators can see connected agents in the frontend's
**Agents** panel and queue a release for an older Linux service agent. The
agent polls the controller periodically, then asks the bundled privileged
helper to perform the update.

The helper is a compiled, root-owned executable. It receives only a validated
release tag from the agent. It downloads the matching archive and
`SHA256SUMS` file, verifies the checksum, safely extracts the known assets,
and atomically replaces the agent binary, Check launcher, and systemd unit.
It then restarts only `pinglow-agent.service`. Previous files are retained
until the restart succeeds. If installation or restart fails, the helper
restores the previous files and restarts the previous service.

The helper is granted through a narrow sudoers rule:

```text
pinglow-agent ALL=(root) NOPASSWD: /usr/local/libexec/pinglow-agent-update
```

The helper does not accept an arbitrary archive path or execute commands
controlled by the agent.

Container agents are shown for visibility, but they must be updated through
their container platform. An older Linux installation must first be upgraded
manually with the 0.21.0 installer. That installer adds the helper and sudoers
rule, after which later updates can be queued from the controller.

The update helper targets Linux distributions that use systemd and sudo,
including Debian/Ubuntu, Fedora/RHEL-family, Arch Linux, and openSUSE.
Local SELinux, AppArmor, or sudo policies can still prevent it from running.
If that happens, continue using the manual release-installation procedure.
Non-systemd distributions should use their native service and package
management or the manual installation procedure.

:::note
Central updates require an agent running **Pinglow agent 0.21.0 or later**.
The 0.21.0 release is the first release to include controller polling for
central update jobs and the privileged update helper. Before an older agent
can receive updates from the controller, upgrade it manually once with the
0.21.0 installer.
:::

## Exposure of the enrollment endpoint

`POST /agent/enroll` is only meant for node agents running in the cluster. It takes
a ServiceAccount token instead of an API key, and each call makes the controller
query the Kubernetes API. If you publish the controller through an ingress or
gateway, block this path there (`/agent/enroll`, including any prefix your proxy
adds) and keep `nodeMonitoring.controllerUrl` pointing at an internal address.
The chart does not create an ingress, so it cannot enforce this for you.

## Controller certificates from a private CA

Set `extraCaCertFile` in the agent configuration to a PEM file holding the CA
certificate. It is trusted in addition to the system store, for connections to the
controller only, and must be readable by the agent's user:

```yaml
extraCaCertFile: /etc/pinglow-agent/ca.crt
```
