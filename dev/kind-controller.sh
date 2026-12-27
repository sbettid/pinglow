#!/usr/bin/env bash
set -euo pipefail
umask 077

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CLUSTER_NAME="${KIND_CLUSTER_NAME:-pinglow-dev}"
NAMESPACE="${NAMESPACE:-pinglow}"
USER_EMAIL="${1:-}"

if [[ ! "$CLUSTER_NAME" =~ ^[a-z0-9][a-z0-9.-]*$ ]]; then
  echo "Invalid KIND_CLUSTER_NAME: $CLUSTER_NAME" >&2
  exit 2
fi

if [[ ! "$NAMESPACE" =~ ^[a-z0-9]([a-z0-9-]*[a-z0-9])?$ ]]; then
  echo "Invalid NAMESPACE: $NAMESPACE" >&2
  exit 2
fi

if [[ ! "$USER_EMAIL" =~ ^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$ ]]; then
  echo "Usage: $0 user-email@example.com" >&2
  exit 2
fi

for command in kind kubectl helm cargo rustup base64 docker python3; do
  if ! command -v "$command" >/dev/null 2>&1; then
    echo "Required command not found: $command" >&2
    exit 2
  fi
done
if ! command -v cross >/dev/null 2>&1; then
  echo "Installing cross for local musl builds."
  cargo install cross --locked
fi

KUBECONFIG_FILE="$(mktemp)"
RUNNER_PID=""
CONTROLLER_PID=""
AGENT_PID=""
PORT_FORWARD_PIDS=()
AGENT_TMP_DIR="$(mktemp -d)"
AGENT_KEY_FILE="$AGENT_TMP_DIR/api-key"
AGENT_CONFIG_FILE="$AGENT_TMP_DIR/agent.yaml"

cleanup() {
  for pid in "${PORT_FORWARD_PIDS[@]}" "$AGENT_PID" "$RUNNER_PID" "$CONTROLLER_PID"; do
    if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid"
    fi
  done

  for pid in "${PORT_FORWARD_PIDS[@]}" "$AGENT_PID" "$RUNNER_PID" "$CONTROLLER_PID"; do
    if [[ -n "$pid" ]]; then
      wait "$pid" 2>/dev/null || true
    fi
  done

  rm -f "$KUBECONFIG_FILE" "$AGENT_KEY_FILE" "$AGENT_CONFIG_FILE"
  rmdir "$AGENT_TMP_DIR" 2>/dev/null || true
}

trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export KUBECONFIG="$KUBECONFIG_FILE"

create_cluster() {
  kind create cluster --name "$CLUSTER_NAME" --kubeconfig "$KUBECONFIG_FILE"
  kubectl --context "kind-$CLUSTER_NAME" wait \
    --for=condition=Ready \
    nodes \
    --all \
    --timeout=120s
}

cluster_is_healthy() {
  kind export kubeconfig --name "$CLUSTER_NAME" --kubeconfig "$KUBECONFIG_FILE" \
    && kubectl --context "kind-$CLUSTER_NAME" get nodes --request-timeout=10s >/dev/null 2>&1 \
    && kubectl --context "kind-$CLUSTER_NAME" wait \
      --for=condition=Ready \
      nodes \
      --all \
      --timeout=90s >/dev/null 2>&1
}

if kind get clusters | grep -Fxq "$CLUSTER_NAME"; then
  if ! cluster_is_healthy; then
    echo "Kind cluster '$CLUSTER_NAME' is unavailable or unhealthy; recreating this disposable dev cluster."
    kind delete cluster --name "$CLUSTER_NAME"
    create_cluster
  fi
else
  create_cluster
fi

KIND_DOCKER_GATEWAY="$(
  docker network inspect kind 2>/dev/null |
    python3 -c '
import json
import sys

data = json.load(sys.stdin)
networks = data if isinstance(data, list) else [data]
network = networks[0] if networks else {}

ipam = network.get("IPAM") or network.get("Ipam") or {}
configs = ipam.get("Config") or ipam.get("config") or []
if isinstance(configs, dict):
    configs = [configs]
ipam_gateways = []
for config in configs:
    gateway = config.get("Gateway") or config.get("gateway")
    if gateway:
        ipam_gateways.append(gateway)
ipv4_gateways = [gateway for gateway in ipam_gateways if ":" not in gateway]
if ipv4_gateways:
    print(ipv4_gateways[0])
    raise SystemExit
if ipam_gateways:
    print(ipam_gateways[0])
    raise SystemExit

for key in ("subnets", "Subnets"):
    subnets = network.get(key) or []
    if isinstance(subnets, dict):
        subnets = [subnets]
    subnet_gateways = []
    for subnet in subnets:
        gateway = subnet.get("gateway") or subnet.get("Gateway")
        if gateway:
            subnet_gateways.append(gateway)
    ipv4_gateways = [gateway for gateway in subnet_gateways if ":" not in gateway]
    if ipv4_gateways:
        print(ipv4_gateways[0])
        raise SystemExit
    if subnet_gateways:
        print(subnet_gateways[0])
        raise SystemExit

gateway = network.get("gateway") or network.get("Gateway")
if gateway:
    print(gateway)
'
)"
if [[ -z "$KIND_DOCKER_GATEWAY" ]]; then
  echo "Could not determine the Kind Docker network gateway." >&2
  exit 1
fi

kubectl --context "kind-$CLUSTER_NAME" apply -f "$ROOT_DIR/charts/pinglow/crds/"
kubectl --context "kind-$CLUSTER_NAME" wait \
  --for=condition=Established \
  crd/checks.pinglow.io \
  crd/scripts.pinglow.io \
  crd/pinglowuserbindings.pinglow.io \
  crd/apikeybindings.pinglow.io \
  crd/telegramchannels.pinglow.io
kubectl --context "kind-$CLUSTER_NAME" create namespace "$NAMESPACE" \
  --dry-run=client -o yaml | kubectl --context "kind-$CLUSTER_NAME" apply -f -

export DB_USER="${DB_USER:-pinglow}"
export DB_USER_PASSWORD="${DB_USER_PASSWORD:-pinglow}"
export DB="${DB:-pinglow}"
export REDIS_PASSWORD="${REDIS_PASSWORD:-pinglow}"
export REDIS_RUNNER_PASSWORD="${REDIS_RUNNER_PASSWORD:-pinglow-runner}"
export KC_BOOTSTRAP_ADMIN_USERNAME="${KC_BOOTSTRAP_ADMIN_USERNAME:-admin}"
export KC_BOOTSTRAP_ADMIN_PASSWORD="${KC_BOOTSTRAP_ADMIN_PASSWORD:-admin}"
if [[ "$REDIS_PASSWORD" == "$REDIS_RUNNER_PASSWORD" ]]; then
  echo "Controller and runner Redis passwords must be different." >&2
  exit 1
fi

kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
  create secret generic pinglow-dev-dependencies \
  --from-literal=DB_USER="$DB_USER" \
  --from-literal=DB_USER_PASSWORD="$DB_USER_PASSWORD" \
  --from-literal=POSTGRES_DB="$DB" \
  --from-literal=POSTGRES_USER="$DB_USER" \
  --from-literal=POSTGRES_PASSWORD="$DB_USER_PASSWORD" \
  --from-literal=REDIS_PASSWORD="$REDIS_PASSWORD" \
  --from-literal=KC_BOOTSTRAP_ADMIN_USERNAME="$KC_BOOTSTRAP_ADMIN_USERNAME" \
  --from-literal=KC_BOOTSTRAP_ADMIN_PASSWORD="$KC_BOOTSTRAP_ADMIN_PASSWORD" \
  --dry-run=client -o yaml | \
  kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" apply -f -
kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
  create secret generic pinglow-dev-dependencies-runner-redis-password \
  --from-literal=REDIS_PASSWORD="$REDIS_RUNNER_PASSWORD" \
  --dry-run=client -o yaml | \
  kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" apply -f -

for release in pinglow-dev-dependencies pinglow-dev; do
  if helm --kube-context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
    status "$release" >/dev/null 2>&1; then
    echo "Removing the previous Helm release '$release'."
    helm --kube-context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
      uninstall "$release" --wait
  fi
done

recreate_statefulset_with_pvc_template() {
  local name="$1"
  local claim_name

  claim_name="$(kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
    get statefulset "$name" --ignore-not-found \
    -o jsonpath='{.spec.volumeClaimTemplates[0].metadata.name}')"
  if [[ -n "$claim_name" ]]; then
    echo "Recreating StatefulSet '$name' to switch its data volume to ephemeral storage."
    echo "Leaving existing PVC '${claim_name}-${name}-0' untouched."
    kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
      delete statefulset "$name" --wait
  fi
}

recreate_statefulset_with_pvc_template redis
recreate_statefulset_with_pvc_template pinglow-dev-dependencies-timescaledb

helm template pinglow-dev-dependencies "$ROOT_DIR/charts/pinglow" \
  --namespace "$NAMESPACE" \
  --show-only templates/redis-statefulset.yaml \
  --show-only templates/timescaledb-statefulset.yaml \
  --show-only templates/timescaledb-service.yaml \
  --set-string redis.secretName=pinglow-dev-dependencies \
  --set-string runner.redis.secretName=pinglow-dev-dependencies-runner-redis-password \
  --set redis.persistence.enabled=false \
  --set timescaledb.enabled=true \
  --set timescaledb.persistence.enabled=false \
  --set-string timescaledb.secretName=pinglow-dev-dependencies \
  --set-string timescaledb.username="$DB_USER" \
  --set-string timescaledb.database="$DB" | \
  kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" apply -f -
kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
  apply -k "$ROOT_DIR/dev"
kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
  rollout status statefulset/redis --timeout=5m
kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
  rollout status statefulset/pinglow-dev-dependencies-timescaledb --timeout=5m
kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
  rollout status deployment/keycloak --timeout=180s
if kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
  get checks.pinglow.io pinglow-dev-host-cpu --ignore-not-found -o name | grep -q .; then
  # This legacy demo Check may be terminating while its local controller is stopped.
  kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
    patch checks.pinglow.io pinglow-dev-host-cpu \
    --type=merge -p '{"metadata":{"finalizers":[]}}'
  kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
    delete checks.pinglow.io pinglow-dev-host-cpu --ignore-not-found --wait=false
fi
kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
  apply -f "$ROOT_DIR/dev/demo-checks.yaml"
kubectl --context "kind-$CLUSTER_NAME" apply -f - <<EOF
apiVersion: pinglow.io/v1alpha1
kind: PinglowUserBinding
metadata:
  name: local-development-user
  namespace: $NAMESPACE
spec:
  email: $USER_EMAIL
  role: viewer
---
apiVersion: pinglow.io/v1alpha1
kind: PinglowUserBinding
metadata:
  name: local-development-admin-group
  namespace: $NAMESPACE
spec:
  groups:
    - pinglow-admins
  role: admin
EOF

export DB_HOST="${DB_HOST:-localhost}"
export REDIS_HOST="${REDIS_HOST:-localhost}"
export NAMESPACE
export OIDC_ISSUER_URL="${OIDC_ISSUER_URL:-http://localhost:8081/realms/pinglow}"
export OIDC_CLIENT_ID="${OIDC_CLIENT_ID:-pinglow}"
export OIDC_CLIENT_SECRET="${OIDC_CLIENT_SECRET:-pinglow-dev-secret}"
export OIDC_REDIRECT_URL="${OIDC_REDIRECT_URL:-http://localhost:5173/api/auth/callback}"
export OIDC_GROUPS_CLAIM="${OIDC_GROUPS_CLAIM:-groups}"
export OIDC_COOKIE_SECURE=false
export RUNNER_NAME="${RUNNER_NAME:-pinglow-dev-runner}"
export RUNNER_DROP_PRIVILEGES="${RUNNER_DROP_PRIVILEGES:-false}"
export CHECKS_BASE_PATH="${CHECKS_BASE_PATH:-${TMPDIR:-/tmp}/pinglow-dev-checks}"

start_port_forward() {
  local service="$1"
  local local_port="$2"
  local remote_port="$3"
  local pid

  kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
    port-forward --address 0.0.0.0 "service/$service" "$local_port:$remote_port" &
  pid=$!
  PORT_FORWARD_PIDS+=("$pid")

  for _ in {1..60}; do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "Port-forward for service '$service' exited unexpectedly." >&2
      return 1
    fi
    if (echo >"/dev/tcp/127.0.0.1/$local_port") >/dev/null 2>&1; then
      return
    fi
    sleep 1
  done

  echo "Timed out waiting for port-forward to service '$service' on port $local_port." >&2
  return 1
}

start_port_forward redis 6379 6379
start_port_forward pinglow-dev-dependencies-timescaledb 5432 5432
start_port_forward keycloak 8081 8080

echo "Building local Pinglow images."
rustup target add x86_64-unknown-linux-musl
cross build --release --target x86_64-unknown-linux-musl -p pinglow
cross build --release --target x86_64-unknown-linux-musl -p pinglow-runner
cross build --release --target x86_64-unknown-linux-musl -p pinglow-agent
cross build --release --target x86_64-unknown-linux-musl -p pinglow-executor --bin pinglow-check-launcher

build_dev_image() {
  local name="$1"
  local dockerfile="$2"
  local musl_dir="$ROOT_DIR/target/x86_64-unknown-linux-musl/release"
  docker buildx build \
    --platform linux/amd64 \
    --load \
    --build-context bin_amd64="$musl_dir" \
    --build-context bin_arm64="$musl_dir" \
    --build-arg BINARY_NAME="$name" \
    -t "$name:dev" \
    -f "$dockerfile" \
    "$ROOT_DIR"
  kind load docker-image "$name:dev" --name "$CLUSTER_NAME"
}

build_dev_image pinglow "$ROOT_DIR/src/pinglow/Dockerfile.multiarch"
build_dev_image pinglow-runner "$ROOT_DIR/src/pinglow-runner/Dockerfile.multiarch"
build_dev_image pinglow-agent "$ROOT_DIR/src/pinglow-agent/Dockerfile.multiarch"

kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" create secret generic pinglow-db-credentials \
  --from-literal=DB_HOST=pinglow-dev-dependencies-timescaledb \
  --from-literal=DB_USER="$DB_USER" \
  --from-literal=DB_USER_PASSWORD="$DB_USER_PASSWORD" \
  --dry-run=client -o yaml | kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" apply -f -

kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" create secret generic pinglow-oidc \
  --from-literal=OIDC_ISSUER_URL="http://localhost:8081/realms/pinglow" \
  --from-literal=OIDC_CLIENT_ID=pinglow \
  --from-literal=OIDC_CLIENT_SECRET=pinglow-dev-secret \
  --from-literal=OIDC_REDIRECT_URL=http://localhost:5173/api/auth/callback \
  --from-literal=OIDC_GROUPS_CLAIM=groups \
  --from-literal=OIDC_COOKIE_SECURE=false \
  --dry-run=client -o yaml | kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" apply -f -

kubectl --context "kind-$CLUSTER_NAME" create namespace pinglow-dev-runner \
  --dry-run=client -o yaml | kubectl --context "kind-$CLUSTER_NAME" apply -f -
RUNNER_REDIS_PASSWORD="$(kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
  get secret pinglow-dev-dependencies-runner-redis-password \
  -o jsonpath='{.data.REDIS_PASSWORD}' | base64 --decode)"
kubectl --context "kind-$CLUSTER_NAME" --namespace pinglow-dev-runner \
  create secret generic pinglow-dev-dependencies-runner-redis-password \
  --from-literal=REDIS_PASSWORD="$RUNNER_REDIS_PASSWORD" \
  --dry-run=client -o yaml |
  kubectl --context "kind-$CLUSTER_NAME" --namespace pinglow-dev-runner apply -f -

kubectl --context "kind-$CLUSTER_NAME" create namespace pinglow-node-credentials \
  --dry-run=client -o yaml |
  kubectl --context "kind-$CLUSTER_NAME" apply -f -
kubectl --context "kind-$CLUSTER_NAME" wait namespace/pinglow-node-credentials \
  --for=jsonpath='{.status.phase}'=Active \
  --timeout=30s

helm template pinglow-dev "$ROOT_DIR/charts/pinglow" \
  --namespace "$NAMESPACE" \
  --show-only templates/deployment.yaml \
  --show-only templates/service.yaml \
  --show-only templates/service-account.yaml \
  --show-only templates/runner-namespace.yaml \
  --show-only templates/runner-deployment.yaml \
  --show-only templates/node-agent.yaml \
  --set-string pinglow.image.repository=localhost/pinglow \
  --set-string pinglow.image.tag=dev \
  --set-string pinglow.image.pullPolicy=Never \
  --set-string runner.image.repository=localhost/pinglow-runner \
  --set-string runner.image.tag=dev \
  --set-string runner.image.pullPolicy=Never \
  --set-string runner.namespace=pinglow-dev-runner \
  --set-string runner.redis.secretName=pinglow-dev-dependencies-runner-redis-password \
  --set-string redis.secretName=pinglow-dev-dependencies \
  --set-string pinglow.db.secretName=pinglow-db-credentials \
  --set timescaledb.enabled=false \
  --set nodeMonitoring.enabled=true \
  --set nodeMonitoring.credentialsNamespace=pinglow-node-credentials \
  --set nodeMonitoring.agentNamespace="$NAMESPACE" \
  --set-string nodeMonitoring.controllerUrl="http://pinglow-dev.pinglow.svc.cluster.local:80" \
  --set nodeMonitoring.allowInsecureHttp=true \
  --set-string nodeMonitoring.image.repository=localhost/pinglow-agent \
  --set-string nodeMonitoring.image.tag=dev \
  --set-string nodeMonitoring.image.pullPolicy=Never \
  --set-string nodeMonitoring.collectors[0].type=memory \
  --set nodeMonitoring.collectors[0].warningPercent=80 \
  --set nodeMonitoring.collectors[0].criticalPercent=90 \
  --set-string 'nodeMonitoring.collectors[1].type=disk' \
  --set-string 'nodeMonitoring.collectors[1].paths[0]=/' \
  --set 'nodeMonitoring.collectors[1].warningPercent=80' \
  --set 'nodeMonitoring.collectors[1].criticalPercent=90' \
  --set-string 'nodeMonitoring.collectors[2].type=load' \
  --set 'nodeMonitoring.collectors[2].warningLoad=4' \
  --set 'nodeMonitoring.collectors[2].criticalLoad=8' |
  kubectl --context "kind-$CLUSTER_NAME" apply -f -

# TODO: this can be improved as soon as we move also the frontend deployment inside the cluster for dev
# Lets the controller reach Keycloak at the same URL as the browser (dev only).
kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" \
  patch deployment pinglow-dev --type=strategic -p '{"spec":{"template":{"spec":{"containers":[{
    "name":"keycloak-proxy",
    "image":"alpine/socat:1.8.0.3",
    "args":["TCP4-LISTEN:8081,bind=127.0.0.1,fork,reuseaddr","TCP4:keycloak:8080"]
  }]}}}}'

kubectl --context "kind-$CLUSTER_NAME" --namespace "$NAMESPACE" rollout status deployment/pinglow-dev --timeout=5m
kubectl --context "kind-$CLUSTER_NAME" --namespace pinglow-dev-runner rollout status deployment/pinglow-dev-runner --timeout=5m

start_port_forward pinglow-dev 8000 80

# Agent running on laptop to simulate a monitored host
cargo build -p pinglow-executor --bin pinglow-check-launcher
kubectl --context "kind-$CLUSTER_NAME" -n "$NAMESPACE" wait --for=create \
  secret/pinglow-agent-dev-host-api-key --timeout=120s
kubectl --context "kind-$CLUSTER_NAME" -n "$NAMESPACE" get secret pinglow-agent-dev-host-api-key \
  -o jsonpath='{.data.API_KEY}' | base64 --decode >"$AGENT_KEY_FILE"

cat >"$AGENT_CONFIG_FILE" <<EOF
agentId: dev-host
controllerUrl: http://127.0.0.1:8000
apiKeyFile: "$AGENT_KEY_FILE"
allowedChecks:
  - pinglow-dev-agent-heartbeat
  - pinglow-dev-host-ping
  - pinglow-dev-host-http
  - pinglow-dev-host-disk
  - pinglow-dev-host-memory
  - pinglow-dev-host-load
checksBasePath: "${TMPDIR:-/tmp}/pinglow-dev-agent-checks"
dropPrivileges: false
EOF
cargo run -p pinglow-agent -- "$AGENT_CONFIG_FILE" &
AGENT_PID=$!

echo "Pinglow controller is exposed at http://127.0.0.1:8000."
echo "Start the frontend manually outside Kind, for example:"
echo "  cd $ROOT_DIR/../pinglow-frontend/client && SERVER_URL=http://127.0.0.1:8000 npm run dev"

set +e
wait -n "${PORT_FORWARD_PIDS[@]}" "$AGENT_PID"
status=$?
set -e
exit "$status"
