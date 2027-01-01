#!/usr/bin/env bash
set -euo pipefail
umask 077

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
CONFIG_PATH=/etc/pinglow-agent/agent.yaml
KEY_PATH=/etc/pinglow-agent/api-key
SERVICE_PATH=/etc/systemd/system/pinglow-agent.service
INSTALL_BIN_PATH=/usr/local/bin

die() {
  echo "Error: $*" >&2
  exit 1
}

require_command() {
  command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

sudo_run() {
  sudo -n "$@"
}

if [[ $# -gt 1 ]]; then
  die "usage: $0 [--rotate-api-key]"
fi
rotate_api_key=false
case "${1:-}" in
  "")
    ;;
  --rotate-api-key)
    rotate_api_key=true
    ;;
  *)
    die "usage: $0 [--rotate-api-key]"
    ;;
esac

for command in cut getent install mktemp setfacl sudo systemctl useradd; do
  require_command "$command"
done

for asset in pinglow-agent pinglow-check-launcher pinglow-agent-update pinglow-agent.service agent.example.yaml; do
  [[ -f "$SCRIPT_DIR/$asset" ]] || die "release archive is missing $asset"
done

[[ "$EUID" -ne 0 ]] || die "run this script as your regular user, not as root"
[[ -t 0 ]] || die "run this installer interactively to enter configuration and the API key securely"

if ! sudo -n true 2>/dev/null; then
  sudo -v
fi

first_install=false
config_state="$(
  sudo_run sh -c '
    if [ -L "$1" ]; then
      printf symlink
    elif [ -f "$1" ]; then
      printf regular
    elif [ -e "$1" ]; then
      printf other
    else
      printf missing
    fi
  ' sh "$CONFIG_PATH"
)" || die "could not check the existing agent configuration: $CONFIG_PATH"

case "$config_state" in
  regular)
    echo "Existing agent configuration found; it will be preserved."
    ;;
  missing)
    first_install=true
    read -r -p "Agent ID [nas]: " agent_id
    agent_id="${agent_id:-nas}"

    read -r -p "Controller HTTPS URL: " controller_url
    [[ "$controller_url" == https://?* && "$controller_url" != *[$' \t\n']* ]] \
      || die "controller URL must be an HTTPS URL without whitespace"

    read -r -p "Allowed Check names (comma-separated): " check_list
    [[ -n "$check_list" ]] || die "at least one allowed Check is required"
    IFS=',' read -r -a checks <<< "$check_list"
    for index in "${!checks[@]}"; do
      check="${checks[$index]}"
      check="${check#"${check%%[![:space:]]*}"}"
      check="${check%"${check##*[![:space:]]}"}"
      [[ -n "$check" ]] || die "allowed Check names must not be empty"
      checks[$index]="$check"
    done
    ;;
  *)
    die "existing agent configuration is not a regular file: $CONFIG_PATH"
    ;;
esac

key_state="$(
  sudo_run sh -c '
    if [ -L "$1" ]; then
      printf symlink
    elif [ -f "$1" ] && [ -s "$1" ]; then
      printf valid
    elif [ -f "$1" ]; then
      printf empty
    elif [ -e "$1" ]; then
      printf other
    else
      printf missing
    fi
  ' sh "$KEY_PATH"
)" || die "could not check the existing agent API key: $KEY_PATH"

case "$key_state" in
  valid)
    if [[ "$rotate_api_key" == true ]]; then
      echo "Existing API key found; it will be replaced."
    else
      echo "Existing API key found; it will be preserved."
    fi
    ;;
  missing|empty)
    ;;
  *)
    die "existing agent API key is not a regular file: $KEY_PATH"
    ;;
esac

tmp_key=""
tmp_config=""
cleanup() {
  if [[ -n "$tmp_key" ]]; then
    rm -f -- "$tmp_key"
  fi
  if [[ -n "$tmp_config" ]]; then
    rm -f -- "$tmp_config"
  fi
}
trap cleanup EXIT

if [[ "$key_state" != valid || "$rotate_api_key" == true ]]; then
  tmp_key="$(mktemp)"
  read -r -s -p "Agent API key: " api_key || die "could not read the API key"
  printf '\n'
  [[ -n "$api_key" ]] || die "API key must not be empty"
  printf '%s' "$api_key" > "$tmp_key"
  unset api_key
  [[ -s "$tmp_key" ]] || die "API key input was empty"
fi

yaml_quote() {
  local value="$1"
  value="${value//\\/\\\\}"
  value="${value//\"/\\\"}"
  printf '"%s"' "$value"
}

if [[ "$first_install" == true ]]; then
  tmp_config="$(mktemp)"
  {
    printf 'agentId: %s\n' "$(yaml_quote "$agent_id")"
    printf 'controllerUrl: %s\n' "$(yaml_quote "$controller_url")"
    printf 'apiKeyFile: %s\n' "$KEY_PATH"
    printf 'allowedChecks:\n'
    for check in "${checks[@]}"; do
      printf '  - %s\n' "$(yaml_quote "$check")"
    done
    printf 'checksBasePath: /var/lib/pinglow-agent/checks\n'
    printf 'executionTimeoutSeconds: 120\n'
  } > "$tmp_config"
fi

nologin=/usr/sbin/nologin
if [[ ! -x "$nologin" ]]; then
  nologin=/sbin/nologin
fi
[[ -x "$nologin" ]] || die "could not find nologin shell at /usr/sbin/nologin or /sbin/nologin"

if ! getent passwd pinglow-agent >/dev/null; then
  sudo_run useradd -r -U -d /var/lib/pinglow-agent -s "$nologin" -m pinglow-agent
fi
if ! getent passwd pinglow-check >/dev/null; then
  sudo_run useradd -r -U -M -d /nonexistent -s "$nologin" pinglow-check
fi

agent_uid="$(getent passwd pinglow-agent | cut -d: -f3)"
agent_gid="$(getent passwd pinglow-agent | cut -d: -f4)"
check_uid="$(getent passwd pinglow-check | cut -d: -f3)"
check_gid="$(getent passwd pinglow-check | cut -d: -f4)"
getent group pinglow-agent >/dev/null || die "agent account is missing its private group"
getent group pinglow-check >/dev/null || die "Check account is missing its private group"
agent_group_gid="$(getent group pinglow-agent | cut -d: -f3)"
check_group_gid="$(getent group pinglow-check | cut -d: -f3)"
[[ "$agent_uid" != 0 && "$check_uid" != 0 ]] || die "agent and Check accounts must be non-root"
[[ "$agent_uid" != "$check_uid" && "$agent_gid" != "$check_gid" ]] \
  || die "agent and Check accounts must have distinct UIDs and GIDs"
[[ "$agent_gid" == "$agent_group_gid" && "$check_gid" == "$check_group_gid" ]] \
  || die "agent and Check accounts must use their matching private groups"

sudo_run install -d -o root -g pinglow-agent -m 0750 /etc/pinglow-agent
sudo_run install -d -o pinglow-agent -g pinglow-agent -m 0750 \
  /var/lib/pinglow-agent/checks
sudo_run install -o root -g root -m 0755 "$SCRIPT_DIR/pinglow-agent" \
  "$INSTALL_BIN_PATH/pinglow-agent"
sudo_run install -o root -g pinglow-agent -m 0750 \
  "$SCRIPT_DIR/pinglow-check-launcher" "$INSTALL_BIN_PATH/pinglow-check-launcher"
sudo_run install -d -o root -g root -m 0755 /usr/local/libexec
sudo_run install -o root -g root -m 0755 \
  "$SCRIPT_DIR/pinglow-agent-update" /usr/local/libexec/pinglow-agent-update
sudo_run sh -c 'cat > /etc/sudoers.d/pinglow-agent-update <<EOF
pinglow-agent ALL=(root) NOPASSWD: /usr/local/libexec/pinglow-agent-update
EOF
chmod 0440 /etc/sudoers.d/pinglow-agent-update'
if [[ "$first_install" == true ]]; then
  sudo_run install -o root -g root -m 0644 "$tmp_config" "$CONFIG_PATH"
else
  sudo_run chown root:root "$CONFIG_PATH"
  sudo_run chmod 0644 "$CONFIG_PATH"
fi
if [[ -n "$tmp_key" ]]; then
  sudo_run install -o root -g root -m 0600 "$tmp_key" "$KEY_PATH"
else
  sudo_run chown root:root "$KEY_PATH"
  sudo_run chmod 0600 "$KEY_PATH"
fi
sudo_run setfacl -m u:pinglow-agent:r "$KEY_PATH"
sudo_run install -o root -g root -m 0644 "$SCRIPT_DIR/pinglow-agent.service" \
  "$SERVICE_PATH"

sudo_run systemctl daemon-reload
if [[ "$first_install" == true ]]; then
  sudo_run systemctl enable --now pinglow-agent
else
  sudo_run systemctl enable pinglow-agent
  sudo_run systemctl restart pinglow-agent
fi

echo "Pinglow agent installed and started."
echo "Configuration: $CONFIG_PATH"
echo "Review allowedChecks and controllerUrl before relying on this agent."
