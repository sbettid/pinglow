use std::{collections::HashMap, sync::Arc};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use futures::StreamExt;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use k8s_openapi::{
    api::{
        authentication::v1::{TokenReview, TokenReviewSpec, TokenReviewStatus},
        core::v1::{Node, Pod, Secret},
    },
    ByteString,
};
use kube::{
    api::{Patch, PatchParams},
    runtime::{
        controller::{Action, Controller},
        finalizer::{finalizer, Event},
        watcher,
    },
    Api, Client, Resource, ResourceExt,
};
use log::warn;
use rand::{distr::Alphanumeric, RngExt};
use redis::{AsyncCommands, Client as RedisClient};
use rocket::{
    get,
    http::{Cookie, CookieJar, SameSite, Status},
    post,
    request::{FromRequest, Outcome},
    response::Redirect,
    serde::json::Json,
    Request, State,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::RwLock;

use crate::check::Check;
use crate::config::{OidcConfig, PinglowConfig};
use crate::node_monitoring::resource_name;
use pinglow_common::{redis::check_stream_for_target, ApiKeyBinding, PinglowUserBinding, UserRole};

#[derive(Clone, Debug)]
struct BindingPermissions {
    role: UserRole,
    check_groups: Option<Vec<String>>,
}

type BindingCache = Arc<RwLock<HashMap<String, HashMap<String, BindingPermissions>>>>;
type ApiKeyCache = Arc<RwLock<HashMap<String, ApiKeyCredential>>>;

#[derive(Clone)]
struct ApiKeyCredential {
    binding: String,
    role: UserRole,
    check_groups: Option<Vec<String>>,
    agent_targets: Option<Vec<String>>,
    /// Set for keys handed out by node enrollment.
    node_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "scope", content = "groups", rename_all = "snake_case")]
pub enum CheckGroupAccess {
    Unrestricted,
    Included(Vec<String>),
}

#[derive(Clone)]
pub struct AuthState {
    pub redis: RedisClient,
    bindings: BindingCache,
    api_keys: ApiKeyCache,
    pub oidc: Option<OidcConfig>,
    pub cookie_secure: bool,
    http_client: reqwest::Client,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionUser {
    pub user: String,
    pub role: UserRole,
    pub check_groups: CheckGroupAccess,
}

impl SessionUser {
    pub fn can_access_check_group(&self, group_id: Option<&str>) -> bool {
        if matches!(self.role, UserRole::Admin) {
            return true;
        }

        match &self.check_groups {
            CheckGroupAccess::Unrestricted => true,
            CheckGroupAccess::Included(allowed_groups) => group_id
                .is_some_and(|group_id| allowed_groups.iter().any(|allowed| allowed == group_id)),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Discovery {
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    id_token: String,
}

#[derive(Debug, Deserialize)]
struct Claims {
    aud: Value,
    sub: String,
    email: Option<String>,
    nonce: String,
    #[serde(flatten)]
    additional: serde_json::Map<String, Value>,
}

#[cfg(test)]
impl AuthState {
    /// State with no bindings, built without reaching Kubernetes.
    pub(crate) fn for_tests(redis: RedisClient) -> Arc<Self> {
        Arc::new(Self {
            redis,
            bindings: Default::default(),
            api_keys: Default::default(),
            oidc: None,
            cookie_secure: false,
            http_client: reqwest::Client::new(),
        })
    }
}

pub async fn create_auth_state(
    config: &PinglowConfig,
    redis: RedisClient,
) -> Result<Arc<AuthState>, Box<dyn std::error::Error + Send + Sync>> {
    let http_client = build_oidc_http_client(config.oidc.as_ref())?;
    let state = Arc::new(AuthState {
        redis,
        bindings: Arc::new(RwLock::new(HashMap::new())),
        api_keys: Arc::new(RwLock::new(HashMap::new())),
        oidc: config.oidc.clone(),
        cookie_secure: config.oidc_cookie_secure,
        http_client,
    });
    refresh_bindings(config, &state).await?;
    Ok(state)
}

/// Builds the HTTP client used for OIDC provider calls. If
/// `oidc.extra_ca_cert_path` is set, the referenced PEM file is added as an
/// additional trusted root on top of the system's default CA bundle -
/// existing public-CA-issued endpoints keep working unchanged.
fn build_oidc_http_client(
    oidc: Option<&OidcConfig>,
) -> Result<reqwest::Client, Box<dyn std::error::Error + Send + Sync>> {
    let mut builder = reqwest::Client::builder();
    if let Some(path) = oidc.and_then(|oidc| oidc.extra_ca_cert_path.as_ref()) {
        let pem = std::fs::read(path)
            .map_err(|e| format!("failed to read OIDC_EXTRA_CA_CERT_PATH '{path}': {e}"))?;
        let cert = reqwest::Certificate::from_pem(&pem)
            .map_err(|e| format!("failed to parse OIDC_EXTRA_CA_CERT_PATH '{path}' as PEM: {e}"))?;
        // Merges with the platform's native/built-in roots rather than
        // replacing them, so public-CA-issued endpoints keep working too.
        builder = builder.tls_certs_merge([cert]);
    }
    Ok(builder.build()?)
}

#[derive(Clone)]
struct ApiKeyContext {
    use_finalizer: bool,
    client: Client,
    state: Arc<AuthState>,
    namespace: String,
}

#[derive(Debug, thiserror::Error)]
enum ApiKeyReconcileError {
    #[error("Kubernetes error: {0}")]
    Kubernetes(#[from] kube::Error),
    #[error("reconciliation error: {0}")]
    Message(String),
    #[error("finalizer error: {0}")]
    Finalizer(String),
}

pub async fn reconcile_api_keys(
    config: PinglowConfig,
    state: Arc<AuthState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_api_key_controller(config.target_namespace, state, true).await
}

/// Keys of node agents. Their bindings carry no finalizer: Helm deletes their
/// namespace while removing the controller, which would leave it Terminating.
pub async fn reconcile_node_api_keys(
    namespace: String,
    state: Arc<AuthState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tokio::spawn(evict_deleted_keys(namespace.clone(), state.clone()));
    run_api_key_controller(namespace, state, false).await
}

/// Revokes cached keys whose binding is gone.
async fn evict_deleted_keys(namespace: String, state: Arc<AuthState>) {
    use kube::runtime::WatchStreamExt;
    let client = match Client::try_default().await {
        Ok(client) => client,
        Err(error) => {
            warn!("Cannot watch node bindings: {error}");
            return;
        }
    };
    let bindings = Api::<ApiKeyBinding>::namespaced(client, &namespace);
    let mut listed = std::collections::HashSet::new();
    watcher(bindings, watcher::Config::default())
        .default_backoff()
        .for_each(|event| {
            let gone = match event {
                Ok(watcher::Event::Delete(binding)) => Some((binding.name_any(), false)),
                Ok(watcher::Event::Init) => {
                    listed.clear();
                    None
                }
                Ok(watcher::Event::InitApply(binding)) => {
                    listed.insert(binding.name_any());
                    None
                }
                // Catches deletions missed while the watch was interrupted.
                Ok(watcher::Event::InitDone) => Some((String::new(), true)),
                Ok(watcher::Event::Apply(_)) => None,
                Err(error) => {
                    warn!("Node binding watch error: {error}");
                    None
                }
            };
            let listed = listed.clone();
            let state = state.clone();
            async move {
                let Some((name, relisted)) = gone else {
                    return;
                };
                state.api_keys.write().await.retain(|_, credential| {
                    credential.node_name.is_none()
                        || if relisted {
                            listed.contains(&credential.binding)
                        } else {
                            credential.binding != name
                        }
                });
            }
        })
        .await;
}

async fn run_api_key_controller(
    namespace: String,
    state: Arc<AuthState>,
    use_finalizer: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let client = Client::try_default().await?;
    let bindings = Api::<ApiKeyBinding>::namespaced(client.clone(), &namespace);
    let context = Arc::new(ApiKeyContext {
        client,
        state,
        namespace,
        use_finalizer,
    });
    let secrets = Api::<Secret>::namespaced(context.client.clone(), &context.namespace);
    Controller::new(bindings, watcher::Config::default())
        // Recreate a key as soon as its Secret is deleted.
        .owns(secrets, watcher::Config::default())
        .run(reconcile_api_key, api_key_error_policy, context)
        .for_each(|result| async move {
            if let Err(error) = result {
                warn!("API key reconciliation error: {error}");
            }
        })
        .await;
    Ok(())
}

const API_KEY_FINALIZER: &str = "pinglow.io/api-key-finalizer";

async fn reconcile_api_key(
    binding: Arc<ApiKeyBinding>,
    context: Arc<ApiKeyContext>,
) -> Result<Action, ApiKeyReconcileError> {
    let binding_api = Api::<ApiKeyBinding>::namespaced(context.client.clone(), &context.namespace);
    if !context.use_finalizer {
        // Bindings created by earlier builds still have the finalizer.
        if binding
            .finalizers()
            .iter()
            .any(|name| name == API_KEY_FINALIZER)
        {
            let others: Vec<_> = binding
                .finalizers()
                .iter()
                .filter(|name| *name != API_KEY_FINALIZER)
                .collect();
            let patch = serde_json::json!({ "metadata": {
                "finalizers": others,
                "resourceVersion": binding.resource_version()
            }});
            binding_api
                .patch(
                    &binding.name_any(),
                    &PatchParams::default(),
                    &Patch::Merge(patch),
                )
                .await?;
        }
        if binding.metadata.deletion_timestamp.is_none() {
            apply_api_key(binding, &context).await?;
        }
        // Restores a key that a concurrent cache cleanup may have dropped.
        return Ok(Action::requeue(std::time::Duration::from_secs(300)));
    }
    finalizer(&binding_api, API_KEY_FINALIZER, binding, |event| {
        let context = context.clone();
        async move {
            match event {
                Event::Apply(binding) => apply_api_key(binding, &context).await?,
                Event::Cleanup(binding) => remove_api_key(binding, &context).await,
            }
            Ok::<_, ApiKeyReconcileError>(Action::await_change())
        }
    })
    .await
    .map_err(
        |error: kube::runtime::finalizer::Error<ApiKeyReconcileError>| {
            ApiKeyReconcileError::Finalizer(error.to_string())
        },
    )
}

fn secret_name_of(binding: &ApiKeyBinding) -> String {
    binding
        .spec
        .secret_name
        .clone()
        .unwrap_or_else(|| format!("{}-api-key", binding.name_any()))
}

async fn apply_api_key(
    binding: Arc<ApiKeyBinding>,
    context: &ApiKeyContext,
) -> Result<(), ApiKeyReconcileError> {
    let binding_name = binding.name_any();
    let agent_targets = resolve_agent_targets(
        binding.spec.agent_target.as_deref(),
        binding.spec.agent_targets.as_deref(),
    )
    .map_err(ApiKeyReconcileError::Message)?;
    let secret_name = secret_name_of(&binding);
    let secrets = Api::<Secret>::namespaced(context.client.clone(), &context.namespace);
    let secret = match secrets.get_opt(&secret_name).await? {
        Some(secret) => secret,
        None => {
            let key = random_value();
            let owner = binding
                .controller_owner_ref(&())
                .ok_or_else(|| ApiKeyReconcileError::Message("missing owner reference".into()))?;
            let secret = Secret {
                metadata: kube::api::ObjectMeta {
                    name: Some(secret_name.clone()),
                    namespace: Some(context.namespace.clone()),
                    owner_references: Some(vec![owner]),
                    ..Default::default()
                },
                type_: Some("Opaque".into()),
                data: Some(
                    [(String::from("API_KEY"), ByteString(key.as_bytes().to_vec()))]
                        .into_iter()
                        .collect(),
                ),
                ..Default::default()
            };
            secrets
                .patch(
                    &secret_name,
                    &PatchParams::apply("pinglow"),
                    &Patch::Apply(secret),
                )
                .await?
        }
    };
    context
        .state
        .api_keys
        .write()
        .await
        .retain(|_, credential| credential.binding != binding_name);
    if let Some(data) = secret.data.and_then(|data| data.get("API_KEY").cloned()) {
        let key = String::from_utf8_lossy(&data.0).to_string();
        context.state.api_keys.write().await.insert(
            key,
            ApiKeyCredential {
                binding: binding_name.clone(),
                role: binding.spec.role.clone(),
                check_groups: binding.spec.check_groups.clone(),
                agent_targets: agent_targets.clone(),
                node_name: binding.annotations().get(NODE_NAME_ANNOTATION).cloned(),
            },
        );
    }
    Ok(())
}

async fn remove_api_key(binding: Arc<ApiKeyBinding>, context: &ApiKeyContext) {
    let binding_name = binding.name_any();
    let secret_name = secret_name_of(&binding);
    let secrets = Api::<Secret>::namespaced(context.client.clone(), &context.namespace);
    let _ = secrets.delete(&secret_name, &Default::default()).await;
    context
        .state
        .api_keys
        .write()
        .await
        .retain(|_, credential| credential.binding != binding_name);
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentEnrollmentRequest {
    token: String,
    node_name: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentEnrollmentResponse {
    api_key: String,
    allowed_checks: Vec<String>,
    /// Allowed only because of the node monitoring label, so never run as scripts.
    collector_only_checks: Vec<String>,
}

pub(crate) const NODE_NAME_ANNOTATION: &str = "pinglow.io/node-name";

/// What a node agent may receive for a Check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NodeAccess {
    /// Listed by the administrator in `nodeMonitoring.checks`.
    Full,
    /// Allowed only by the node monitoring label: no script and no secrets.
    CollectorOnly,
    Denied,
}

pub(crate) fn node_access(check: &Check, node_name: &str, listed: &[String]) -> NodeAccess {
    let run_on = check.spec.runOn.as_deref();
    if run_on != Some(format!("agent/{}", resource_name(node_name)).as_str())
        && run_on != Some("agent/kube-cluster")
    {
        return NodeAccess::Denied;
    }
    let name = check.metadata.name.as_deref().unwrap_or_default();
    if listed.iter().any(|allowed| allowed == name) {
        return NodeAccess::Full;
    }
    let labelled = check
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get("pinglow.io/node-monitoring"))
        .is_some_and(|value| value == "true");
    if labelled {
        NodeAccess::CollectorOnly
    } else {
        NodeAccess::Denied
    }
}

fn review_accepts_audience(status: Option<&TokenReviewStatus>, expected: &str) -> bool {
    status.is_some_and(|status| {
        status.authenticated == Some(true)
            && status
                .audiences
                .as_ref()
                .is_some_and(|audiences| audiences.iter().any(|audience| audience == expected))
    })
}

#[derive(Debug)]
struct ClaimedPod<'a> {
    name: &'a str,
    uid: Option<&'a str>,
}

/// Checks the claims of a token that TokenReview has already verified.
fn validate_agent_claims<'a>(
    claims: &'a Value,
    namespace: &str,
    service_account: &str,
    node_name: &str,
) -> Result<ClaimedPod<'a>, Status> {
    let claim = |pointer: &str| claims.pointer(pointer).and_then(Value::as_str);
    let pod_name = claim("/kubernetes.io/pod/name").ok_or(Status::Unauthorized)?;
    let pod_namespace = claim("/kubernetes.io/namespace")
        .or_else(|| claim("/kubernetes.io/pod/namespace"))
        .ok_or(Status::Unauthorized)?;
    let claimed_node = claim("/kubernetes.io/node/name").ok_or(Status::Unauthorized)?;
    let claimed_account =
        claim("/kubernetes.io/serviceaccount/name").ok_or(Status::Unauthorized)?;
    if pod_namespace != namespace || claimed_account != service_account || claimed_node != node_name
    {
        return Err(Status::Forbidden);
    }
    Ok(ClaimedPod {
        name: pod_name,
        uid: claim("/kubernetes.io/pod/uid"),
    })
}

fn validate_agent_pod(
    pod: &Pod,
    claimed_uid: Option<&str>,
    daemonset: &str,
    node_name: &str,
) -> Result<(), Status> {
    let on_node = pod.spec.as_ref().and_then(|spec| spec.node_name.as_deref()) == Some(node_name);
    let same_pod = pod.metadata.uid.is_none() || pod.metadata.uid.as_deref() == claimed_uid;
    let from_daemonset = pod
        .metadata
        .owner_references
        .as_ref()
        .is_some_and(|owners| {
            owners
                .iter()
                .any(|owner| owner.kind == "DaemonSet" && owner.name == daemonset)
        });
    if on_node && same_pod && from_daemonset {
        Ok(())
    } else {
        Err(Status::Forbidden)
    }
}

#[post("/agent/enroll", data = "<request>")]
pub async fn agent_enroll(
    config: &State<PinglowConfig>,
    request: Json<AgentEnrollmentRequest>,
) -> Result<Json<AgentEnrollmentResponse>, Status> {
    if !config.node_monitoring_enabled {
        return Err(Status::NotFound);
    }

    let client = Client::try_default()
        .await
        .map_err(|_| Status::InternalServerError)?;
    let review: TokenReview = Api::<TokenReview>::all(client.clone())
        .create(
            &Default::default(),
            &TokenReview {
                metadata: Default::default(),
                spec: TokenReviewSpec {
                    audiences: Some(vec![config.node_enrollment_audience.clone()]),
                    token: request.token.clone(),
                },
                status: None,
            },
        )
        .await
        .map_err(|_| Status::Unauthorized)?;
    if !review_accepts_audience(review.status.as_ref(), &config.node_enrollment_audience) {
        return Err(Status::Unauthorized);
    }

    let claims = decode_unverified_sa_claims(&request.token).ok_or(Status::Unauthorized)?;
    let claimed_pod = validate_agent_claims(
        &claims,
        &config.node_agent_namespace,
        &config.node_agent_service_account,
        &request.node_name,
    )?;

    let pod_api: Api<Pod> = Api::namespaced(client.clone(), &config.node_agent_namespace);
    let pod = pod_api
        .get(claimed_pod.name)
        .await
        .map_err(|_| Status::Unauthorized)?;
    validate_agent_pod(
        &pod,
        claimed_pod.uid,
        &config.node_agent_daemonset,
        &request.node_name,
    )?;
    let node_api: Api<Node> = Api::all(client.clone());
    node_api
        .get(&request.node_name)
        .await
        .map_err(|_| Status::Forbidden)?;

    let binding_name = format!("pinglow-node-{}", resource_name(&request.node_name));
    // Never hand a node the key of another node whose name maps to the same target.
    let binding =
        Api::<ApiKeyBinding>::namespaced(client.clone(), &config.node_credentials_namespace)
            .get(&binding_name)
            .await
            .map_err(|_| Status::NotFound)?;
    if binding.annotations().get(NODE_NAME_ANNOTATION) != Some(&request.node_name) {
        return Err(Status::Forbidden);
    }
    let secret_api: Api<Secret> =
        Api::namespaced(client.clone(), &config.node_credentials_namespace);
    let secret = secret_api
        .get(&format!("{binding_name}-api-key"))
        .await
        .map_err(|_| Status::NotFound)?;
    let api_key = secret
        .data
        .as_ref()
        .and_then(|data| data.get("API_KEY"))
        .map(|value| String::from_utf8_lossy(&value.0).to_string())
        .ok_or(Status::NotFound)?;

    let checks_api: Api<Check> = Api::namespaced(client.clone(), &config.target_namespace);
    let mut allowed_checks = Vec::new();
    let mut collector_only_checks = Vec::new();
    for check in checks_api
        .list(&Default::default())
        .await
        .map_err(|_| Status::InternalServerError)?
    {
        let access = node_access(&check, &request.node_name, &config.node_monitoring_checks);
        let name = check.metadata.name.unwrap_or_default();
        match access {
            NodeAccess::Full => allowed_checks.push(name),
            NodeAccess::CollectorOnly => {
                collector_only_checks.push(name.clone());
                allowed_checks.push(name);
            }
            NodeAccess::Denied => {}
        }
    }
    allowed_checks.sort();
    allowed_checks.dedup();
    Ok(Json(AgentEnrollmentResponse {
        api_key,
        allowed_checks,
        collector_only_checks,
    }))
}

fn decode_unverified_sa_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn api_key_error_policy(
    _: Arc<ApiKeyBinding>,
    _: &ApiKeyReconcileError,
    _: Arc<ApiKeyContext>,
) -> Action {
    Action::requeue(std::time::Duration::from_secs(30))
}

pub async fn watch_bindings(
    config: PinglowConfig,
    state: Arc<AuthState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let client = Client::try_default().await?;
    let api: Api<PinglowUserBinding> = Api::namespaced(client, &config.target_namespace);
    watcher(api, watcher::Config::default())
        .for_each(|event| {
            let state = state.clone();
            async move {
                match event {
                    Ok(watcher::Event::Apply(binding) | watcher::Event::InitApply(binding)) => {
                        let mut cache = state.bindings.write().await;
                        replace_binding(&mut cache, &binding);
                    }
                    Ok(watcher::Event::Delete(binding)) => {
                        let mut cache = state.bindings.write().await;
                        remove_binding(&mut cache, &binding.name_any());
                    }
                    Ok(watcher::Event::Init) => state.bindings.write().await.clear(),
                    Ok(watcher::Event::InitDone) => {}
                    Err(error) => warn!("User binding watch error: {error}"),
                }
            }
        })
        .await;
    Ok(())
}

async fn refresh_bindings(config: &PinglowConfig, state: &AuthState) -> Result<(), kube::Error> {
    let client = Client::try_default().await?;
    let api: Api<PinglowUserBinding> = Api::namespaced(client, &config.target_namespace);
    let bindings = api.list(&Default::default()).await?;
    let mut cache = state.bindings.write().await;
    cache.clear();
    for binding in bindings {
        insert_binding(&mut cache, &binding);
    }
    Ok(())
}

fn replace_binding(
    cache: &mut HashMap<String, HashMap<String, BindingPermissions>>,
    binding: &PinglowUserBinding,
) {
    let name = binding.name_any();
    remove_binding(cache, &name);
    insert_binding(cache, binding);
}

fn remove_binding(cache: &mut HashMap<String, HashMap<String, BindingPermissions>>, name: &str) {
    for entries in cache.values_mut() {
        entries.remove(name);
    }
    cache.retain(|_, entries| !entries.is_empty());
}

fn insert_binding(
    cache: &mut HashMap<String, HashMap<String, BindingPermissions>>,
    binding: &PinglowUserBinding,
) {
    let name = binding.name_any();
    for identity in [binding.spec.subject.clone(), binding.spec.email.clone()]
        .into_iter()
        .flatten()
        .chain(binding.spec.groups.clone().unwrap_or_default())
    {
        cache.entry(identity).or_default().insert(
            name.clone(),
            BindingPermissions {
                role: binding.spec.role.clone(),
                check_groups: binding.spec.check_groups.clone(),
            },
        );
    }
}

fn role_priority(role: &UserRole) -> u8 {
    match role {
        UserRole::Viewer => 0,
        UserRole::Operator => 1,
        UserRole::Admin => 2,
    }
}

fn group_claims(claims: &Claims, claim_path: &str) -> Vec<String> {
    let root = Value::Object(claims.additional.clone());
    let mut value = &root;
    for segment in claim_path.split('.') {
        let Some(next) = value.get(segment) else {
            return Vec::new();
        };
        value = next;
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn resolve_permissions(
    bindings: &HashMap<String, HashMap<String, BindingPermissions>>,
    claims: &Claims,
    groups_claim: &str,
) -> Option<(UserRole, Option<Vec<String>>)> {
    // A binding can match any one of the user's subject, email, or identity-provider groups.
    let groups = group_claims(claims, groups_claim);
    let matching_bindings: Vec<_> = std::iter::once(claims.sub.as_str())
        .chain(claims.email.as_deref())
        .chain(groups.iter().map(String::as_str))
        .filter_map(|claim| bindings.get(claim))
        .flat_map(|binding_roles| binding_roles.values())
        .cloned()
        .collect();
    // No matching binding means the user has no Pinglow role.
    let role = matching_bindings
        .iter()
        .map(|binding| &binding.role)
        .max_by_key(|role| role_priority(role))?
        .clone();

    // Admin access is always unrestricted, regardless of any configured group allowlist.
    if matches!(role, UserRole::Admin) {
        return Some((role, None));
    }

    // Only bindings at the user's highest effective role contribute group access.
    let highest_role_bindings = matching_bindings
        .iter()
        .filter(|binding| binding.role == role);
    // An unscoped binding at that role makes the effective access unrestricted.
    if highest_role_bindings
        .clone()
        .any(|binding| binding.check_groups.is_none())
    {
        return Some((role, None));
    }

    // Otherwise, combine the allowlists from all highest-role bindings.
    let mut check_groups: Vec<_> = highest_role_bindings
        .filter_map(|binding| binding.check_groups.as_ref())
        .flatten()
        .cloned()
        .collect();
    check_groups.sort();
    check_groups.dedup();

    Some((role, Some(check_groups)))
}

fn random_value() -> String {
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(48)
        .map(char::from)
        .collect()
}

fn session_cookie(state: &AuthState, value: String) -> Cookie<'static> {
    Cookie::build(("pinglow_session", value))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.cookie_secure)
        .path("/")
        .build()
}

async fn redis_get(state: &AuthState, key: &str) -> Option<SessionUser> {
    let mut connection = state.redis.get_multiplexed_async_connection().await.ok()?;
    let value: Option<String> = connection.get(key).await.ok()?;
    serde_json::from_str(&value?).ok()
}

pub struct Authenticated(pub SessionUser);
pub struct Operator(pub SessionUser);
pub struct Admin(pub SessionUser);
pub struct OperatorApiKey;
pub struct AgentApiKey {
    pub binding: String,
    pub targets: Vec<String>,
    pub node_name: Option<String>,
    pub agent_id: String,
    pub version: String,
    pub container: bool,
}

fn resolve_agent_targets(
    agent_target: Option<&str>,
    agent_targets: Option<&[String]>,
) -> Result<Option<Vec<String>>, String> {
    let targets = match (agent_target, agent_targets) {
        (Some(_), Some(_)) => {
            return Err("agent_target and agent_targets cannot both be set".to_owned())
        }
        (Some(target), None) => vec![target.to_owned()],
        (None, Some(targets)) if !targets.is_empty() => targets.to_vec(),
        (None, Some(_)) => return Err("agent_targets must not be empty".to_owned()),
        (None, None) => return Ok(None),
    };

    let mut unique_targets = std::collections::HashSet::new();
    for target in &targets {
        let run_on = format!("agent/{target}");
        if check_stream_for_target(&run_on).is_none() {
            return Err(format!("invalid agent target '{target}'"));
        }
        if !unique_targets.insert(target) {
            return Err(format!("duplicate agent target '{target}'"));
        }
    }
    Ok(Some(targets))
}

async fn api_key_role(request: &Request<'_>) -> Outcome<UserRole, ()> {
    let state = match request.rocket().state::<Arc<AuthState>>() {
        Some(state) => state,
        None => return Outcome::Error((Status::ServiceUnavailable, ())),
    };
    let keys: Vec<_> = request.headers().get("x-api-key").collect();
    if keys.len() != 1 {
        return Outcome::Error((Status::Unauthorized, ()));
    }
    match state
        .api_keys
        .read()
        .await
        .get(keys[0])
        .filter(|credential| credential.agent_targets.is_none())
        .map(|credential| credential.role.clone())
    {
        Some(role) => Outcome::Success(role),
        None => Outcome::Error((Status::Unauthorized, ())),
    }
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for OperatorApiKey {
    type Error = ();
    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        match api_key_role(request).await {
            Outcome::Success(UserRole::Operator | UserRole::Admin) => {
                Outcome::Success(OperatorApiKey)
            }
            Outcome::Success(_) => Outcome::Error((Status::Forbidden, ())),
            Outcome::Error(error) => Outcome::Error(error),
            Outcome::Forward(status) => Outcome::Forward(status),
        }
    }
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for AgentApiKey {
    type Error = ();

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        let Some(state) = request.rocket().state::<Arc<AuthState>>() else {
            return Outcome::Error((Status::ServiceUnavailable, ()));
        };
        let keys: Vec<_> = request.headers().get("x-api-key").collect();
        if keys.len() != 1 {
            return Outcome::Error((Status::Unauthorized, ()));
        }
        match state.api_keys.read().await.get(keys[0]) {
            Some(credential) => match &credential.agent_targets {
                Some(targets) => Outcome::Success(AgentApiKey {
                    binding: credential.binding.clone(),
                    targets: targets.clone(),
                    node_name: credential.node_name.clone(),
                    agent_id: request
                        .headers()
                        .get_one("x-pinglow-agent-id")
                        .unwrap_or("unknown")
                        .to_owned(),
                    version: request
                        .headers()
                        .get_one("x-pinglow-agent-version")
                        .unwrap_or("unknown")
                        .to_owned(),
                    container: request
                        .headers()
                        .get_one("x-pinglow-agent-container")
                        .is_some_and(|value| value == "true"),
                }),
                None => Outcome::Error((Status::Forbidden, ())),
            },
            None => Outcome::Error((Status::Unauthorized, ())),
        }
    }
}

async fn authenticated(request: &Request<'_>) -> Outcome<SessionUser, ()> {
    let state = match request.rocket().state::<Arc<AuthState>>() {
        Some(state) => state,
        None => return Outcome::Error((Status::ServiceUnavailable, ())),
    };
    if let Some(cookie) = request.cookies().get("pinglow_session") {
        if let Some(user) = redis_get(state, &format!("pinglow:session:{}", cookie.value())).await {
            return Outcome::Success(user);
        }
    }
    let keys: Vec<_> = request.headers().get("x-api-key").collect();
    if keys.len() == 1 {
        if let Some(credential) = state
            .api_keys
            .read()
            .await
            .get(keys[0])
            .filter(|credential| credential.agent_targets.is_none())
        {
            return Outcome::Success(SessionUser {
                user: credential.binding.clone(),
                role: credential.role.clone(),
                check_groups: credential
                    .check_groups
                    .clone()
                    .map_or(CheckGroupAccess::Unrestricted, CheckGroupAccess::Included),
            });
        }
    }
    Outcome::Error((Status::Unauthorized, ()))
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for Authenticated {
    type Error = ();
    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        authenticated(request).await.map(Authenticated)
    }
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for Operator {
    type Error = ();
    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        match authenticated(request).await {
            Outcome::Success(user) if matches!(user.role, UserRole::Operator | UserRole::Admin) => {
                Outcome::Success(Operator(user))
            }
            Outcome::Success(_) => Outcome::Error((Status::Forbidden, ())),
            Outcome::Error(error) => Outcome::Error(error),
            Outcome::Forward(status) => Outcome::Forward(status),
        }
    }
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for Admin {
    type Error = ();
    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, ()> {
        match authenticated(request).await {
            Outcome::Success(user) if matches!(user.role, UserRole::Admin) => {
                Outcome::Success(Admin(user))
            }
            Outcome::Success(_) => Outcome::Error((Status::Forbidden, ())),
            Outcome::Error(error) => Outcome::Error(error),
            Outcome::Forward(status) => Outcome::Forward(status),
        }
    }
}

#[get("/auth/login")]
pub async fn login(
    state: &State<Arc<AuthState>>,
    cookies: &CookieJar<'_>,
) -> Result<Redirect, Status> {
    let oidc = state.oidc.as_ref().ok_or(Status::NotFound)?;
    let discovery = discover(state.inner()).await.map_err(|error| {
        warn!("OIDC discovery failed: {error}");
        Status::ServiceUnavailable
    })?;
    let oauth_state = random_value();
    let nonce = random_value();
    let mut connection = state
        .redis
        .get_multiplexed_async_connection()
        .await
        .map_err(|_| Status::ServiceUnavailable)?;
    let _: () = redis::cmd("SETEX")
        .arg(format!("pinglow:oidc:{}", oauth_state))
        .arg(300)
        .arg(&nonce)
        .query_async(&mut connection)
        .await
        .map_err(|_| Status::ServiceUnavailable)?;
    let url = format!("{}?response_type=code&client_id={}&redirect_uri={}&scope=openid%20profile%20email&state={}&nonce={}", discovery.authorization_endpoint, urlencoding::encode(&oidc.client_id), urlencoding::encode(&oidc.redirect_url), oauth_state, nonce);
    cookies.add(session_cookie(state.inner(), oauth_state));
    Ok(Redirect::to(url))
}

#[get("/auth/callback?<code>&<state>")]
pub async fn callback(
    auth_state: &State<Arc<AuthState>>,
    cookies: &CookieJar<'_>,
    code: String,
    state: String,
) -> Result<Redirect, Status> {
    let oidc = auth_state.oidc.as_ref().ok_or(Status::NotFound)?;
    let login_cookie = cookies.get("pinglow_session").ok_or(Status::Unauthorized)?;
    if login_cookie.value() != state {
        return Err(Status::Unauthorized);
    }
    let mut connection = auth_state
        .redis
        .get_multiplexed_async_connection()
        .await
        .map_err(|_| Status::ServiceUnavailable)?;
    let nonce: Option<String> = connection
        .get_del(format!("pinglow:oidc:{}", state))
        .await
        .map_err(|_| Status::Unauthorized)?;
    let nonce = nonce.ok_or(Status::Unauthorized)?;
    let discovery = discover(auth_state.inner()).await.map_err(|error| {
        warn!("OIDC discovery failed: {error}");
        Status::ServiceUnavailable
    })?;
    let token: TokenResponse = auth_state
        .http_client
        .post(&discovery.token_endpoint)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", oidc.redirect_url.as_str()),
            ("client_id", oidc.client_id.as_str()),
            ("client_secret", oidc.client_secret.as_str()),
        ])
        .send()
        .await
        .map_err(|_| Status::Unauthorized)?
        .error_for_status()
        .map_err(|_| Status::Unauthorized)?
        .json()
        .await
        .map_err(|_| Status::Unauthorized)?;
    let claims = verify_id_token(auth_state.inner(), &discovery, &token.id_token, &nonce)
        .await
        .map_err(|_| Status::Unauthorized)?;
    let (role, check_groups) = {
        let bindings = auth_state.bindings.read().await;
        resolve_permissions(&bindings, &claims, &oidc.groups_claim)
    }
    .ok_or(Status::Forbidden)?;
    let session_id = random_value();
    let user = SessionUser {
        user: claims.email.unwrap_or(claims.sub),
        role,
        check_groups: check_groups
            .map_or(CheckGroupAccess::Unrestricted, CheckGroupAccess::Included),
    };
    let _: () = redis::cmd("SETEX")
        .arg(format!("pinglow:session:{}", session_id))
        .arg(28800)
        .arg(serde_json::to_string(&user).map_err(|_| Status::InternalServerError)?)
        .query_async(&mut connection)
        .await
        .map_err(|_| Status::ServiceUnavailable)?;
    cookies.remove(Cookie::build("pinglow_session").path("/").build());
    cookies.add(session_cookie(auth_state.inner(), session_id));
    Ok(Redirect::to("/"))
}

#[get("/auth/me")]
pub async fn me(user: Authenticated) -> rocket::serde::json::Json<SessionUser> {
    rocket::serde::json::Json(user.0)
}

#[post("/auth/logout")]
pub async fn logout(state: &State<Arc<AuthState>>, cookies: &CookieJar<'_>) -> Status {
    if let Some(cookie) = cookies.get("pinglow_session") {
        if let Ok(mut connection) = state.redis.get_multiplexed_async_connection().await {
            let _: Result<(), _> = connection
                .del(format!("pinglow:session:{}", cookie.value()))
                .await;
        }
    }
    cookies.remove(Cookie::build("pinglow_session").path("/").build());
    Status::NoContent
}

async fn discover(
    state: &AuthState,
) -> Result<Discovery, Box<dyn std::error::Error + Send + Sync>> {
    let oidc = state.oidc.as_ref().ok_or("OIDC is disabled")?;
    Ok(state
        .http_client
        .get(format!(
            "{}/.well-known/openid-configuration",
            oidc.issuer.trim_end_matches('/')
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn verify_id_token(
    state: &AuthState,
    discovery: &Discovery,
    token: &str,
    nonce: &str,
) -> Result<Claims, Box<dyn std::error::Error + Send + Sync>> {
    let header = decode_header(token)?;
    let key_set: Value = state
        .http_client
        .get(&discovery.jwks_uri)
        .send()
        .await?
        .json()
        .await?;
    let key = key_set["keys"]
        .as_array()
        .and_then(|keys| {
            keys.iter()
                .find(|key| key["kid"].as_str() == header.kid.as_deref())
        })
        .ok_or("signing key not found")?;
    let decoding_key = DecodingKey::from_rsa_components(
        key["n"].as_str().ok_or("missing modulus")?,
        key["e"].as_str().ok_or("missing exponent")?,
    )?;
    let mut validation = Validation::new(Algorithm::RS256);
    let oidc = state.oidc.as_ref().ok_or("OIDC is disabled")?;
    validation.set_issuer(&[oidc.issuer.as_str()]);
    validation.set_audience(&[oidc.client_id.as_str()]);
    let claims = decode::<Claims>(token, &decoding_key, &validation)?.claims;
    if claims.nonce != nonce || !claims.aud.to_string().contains(&oidc.client_id) {
        return Err("invalid nonce or audience".into());
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_access_follows_the_administrator_list_and_label() {
        let check = |name: &str, run_on: &str, labelled: bool| -> Check {
            let labels = if labelled {
                serde_json::json!({ "pinglow.io/node-monitoring": "true" })
            } else {
                serde_json::json!({})
            };
            serde_json::from_value(serde_json::json!({
                "apiVersion": "pinglow.io/v1alpha1",
                "kind": "Check",
                "metadata": { "name": name, "labels": labels },
                "spec": { "runOn": run_on, "passive": false }
            }))
            .unwrap()
        };
        let listed = ["listed".to_string()];
        let access = |check: Check| node_access(&check, "node-a", &listed);
        assert_eq!(
            access(check("listed", "agent/node-a", false)),
            NodeAccess::Full
        );
        assert_eq!(
            access(check("listed", "agent/kube-cluster", false)),
            NodeAccess::Full
        );
        assert_eq!(
            access(check("auto", "agent/node-a", true)),
            NodeAccess::CollectorOnly
        );
        assert_eq!(
            access(check("other", "agent/kube-cluster", false)),
            NodeAccess::Denied
        );
        assert_eq!(
            access(check("listed", "agent/node-b", true)),
            NodeAccess::Denied
        );
    }

    fn agent_claims() -> Value {
        serde_json::json!({ "kubernetes.io": {
            "namespace": "pinglow",
            "pod": { "name": "agent-abc", "uid": "pod-uid" },
            "node": { "name": "node-a" },
            "serviceaccount": { "name": "pinglow-node-agent" }
        }})
    }

    fn agent_pod() -> Pod {
        serde_json::from_value(serde_json::json!({
            "metadata": {
                "uid": "pod-uid",
                "ownerReferences": [{
                    "apiVersion": "apps/v1", "kind": "DaemonSet",
                    "name": "pinglow-node-agent", "uid": "daemonset-uid"
                }]
            },
            "spec": { "nodeName": "node-a", "containers": [] }
        }))
        .unwrap()
    }

    #[test]
    fn enrollment_requires_an_authenticated_token_for_our_audience() {
        let status = |authenticated, audience: &str| TokenReviewStatus {
            authenticated: Some(authenticated),
            audiences: Some(vec![audience.to_string()]),
            ..Default::default()
        };
        assert!(review_accepts_audience(
            Some(&status(true, "agent")),
            "agent"
        ));
        assert!(!review_accepts_audience(
            Some(&status(false, "agent")),
            "agent"
        ));
        assert!(!review_accepts_audience(
            Some(&status(true, "other")),
            "agent"
        ));
        assert!(!review_accepts_audience(None, "agent"));
    }

    #[test]
    fn enrollment_rejects_wrong_namespace_service_account_or_node() {
        let claims = agent_claims();
        let check = |namespace, account, node| {
            validate_agent_claims(&claims, namespace, account, node).map(|_| ())
        };
        assert_eq!(check("pinglow", "pinglow-node-agent", "node-a"), Ok(()));
        for (namespace, account, node) in [
            ("other", "pinglow-node-agent", "node-a"),
            ("pinglow", "other", "node-a"),
            ("pinglow", "pinglow-node-agent", "node-b"),
        ] {
            assert_eq!(check(namespace, account, node), Err(Status::Forbidden));
        }
    }

    #[test]
    fn enrollment_rejects_a_pod_that_is_not_the_claimed_agent() {
        let pod = agent_pod();
        let check = |uid, daemonset, node| validate_agent_pod(&pod, uid, daemonset, node);
        assert_eq!(
            check(Some("pod-uid"), "pinglow-node-agent", "node-a"),
            Ok(())
        );
        for (uid, daemonset, node) in [
            (Some("old-uid"), "pinglow-node-agent", "node-a"),
            (Some("pod-uid"), "other", "node-a"),
            (Some("pod-uid"), "pinglow-node-agent", "node-b"),
        ] {
            assert_eq!(check(uid, daemonset, node), Err(Status::Forbidden));
        }
    }

    fn test_claims(additional: Value) -> Claims {
        Claims {
            aud: Value::String("client".to_string()),
            sub: "user-123".to_string(),
            email: Some("alice@example.com".to_string()),
            nonce: "nonce".to_string(),
            additional: additional.as_object().unwrap().clone(),
        }
    }

    #[test]
    fn test_group_claims_support_nested_paths() {
        let claims = test_claims(serde_json::json!({
            "realm_access": { "roles": ["operators", "employees"] }
        }));

        assert_eq!(
            group_claims(&claims, "realm_access.roles"),
            vec!["operators", "employees"]
        );
    }

    #[test]
    fn test_group_claims_ignore_missing_or_non_string_values() {
        let claims = test_claims(serde_json::json!({
            "groups": ["operators", 42]
        }));

        assert_eq!(group_claims(&claims, "groups"), vec!["operators"]);
        assert!(group_claims(&claims, "missing").is_empty());
    }

    #[test]
    fn test_resolve_permissions_uses_highest_role_and_admin_scope() {
        let claims = test_claims(serde_json::json!({
            "groups": ["operators", "admins"]
        }));
        let bindings = HashMap::from([
            (
                "user-123".to_string(),
                HashMap::from([(
                    "user-binding".to_string(),
                    BindingPermissions {
                        role: UserRole::Viewer,
                        check_groups: Some(vec!["home".to_string()]),
                    },
                )]),
            ),
            (
                "operators".to_string(),
                HashMap::from([(
                    "operator-binding".to_string(),
                    BindingPermissions {
                        role: UserRole::Operator,
                        check_groups: Some(vec!["services".to_string()]),
                    },
                )]),
            ),
            (
                "admins".to_string(),
                HashMap::from([(
                    "admin-binding".to_string(),
                    BindingPermissions {
                        role: UserRole::Admin,
                        check_groups: Some(vec!["restricted".to_string()]),
                    },
                )]),
            ),
        ]);

        assert_eq!(
            resolve_permissions(&bindings, &claims, "groups"),
            Some((UserRole::Admin, None))
        );
    }

    #[test]
    fn test_resolve_permissions_unions_highest_role_scopes() {
        let claims = test_claims(serde_json::json!({ "groups": ["operators"] }));
        let bindings = HashMap::from([
            (
                "user-123".to_string(),
                HashMap::from([(
                    "viewer-binding".to_string(),
                    BindingPermissions {
                        role: UserRole::Viewer,
                        check_groups: None,
                    },
                )]),
            ),
            (
                "operators".to_string(),
                HashMap::from([
                    (
                        "operator-home".to_string(),
                        BindingPermissions {
                            role: UserRole::Operator,
                            check_groups: Some(vec!["home".to_string()]),
                        },
                    ),
                    (
                        "operator-services".to_string(),
                        BindingPermissions {
                            role: UserRole::Operator,
                            check_groups: Some(vec!["services".to_string(), "home".to_string()]),
                        },
                    ),
                ]),
            ),
        ]);

        assert_eq!(
            resolve_permissions(&bindings, &claims, "groups"),
            Some((
                UserRole::Operator,
                Some(vec!["home".to_string(), "services".to_string()])
            ))
        );
    }

    #[test]
    fn test_resolve_permissions_unrestricted_highest_role_binding_wins() {
        let claims = test_claims(serde_json::json!({ "groups": ["operators"] }));
        let bindings = HashMap::from([(
            "operators".to_string(),
            HashMap::from([
                (
                    "operator-scoped".to_string(),
                    BindingPermissions {
                        role: UserRole::Operator,
                        check_groups: Some(vec!["home".to_string()]),
                    },
                ),
                (
                    "operator-unrestricted".to_string(),
                    BindingPermissions {
                        role: UserRole::Operator,
                        check_groups: None,
                    },
                ),
            ]),
        )]);

        assert_eq!(
            resolve_permissions(&bindings, &claims, "groups"),
            Some((UserRole::Operator, None))
        );
    }

    #[test]
    fn test_random_value_length() {
        let value = random_value();
        assert_eq!(
            value.len(),
            48,
            "random_value should generate 48 characters"
        );
    }

    #[test]
    fn test_random_value_uniqueness() {
        let value1 = random_value();
        let value2 = random_value();
        assert_ne!(
            value1, value2,
            "random_value should generate different values on each call"
        );
    }

    #[test]
    fn test_random_value_alphanumeric() {
        let value = random_value();
        assert!(
            value.chars().all(|c| c.is_alphanumeric()),
            "random_value should contain only alphanumeric characters"
        );
    }

    #[test]
    fn test_session_user_serialization() {
        let user = SessionUser {
            user: "alice@example.com".to_string(),
            role: UserRole::Admin,
            check_groups: CheckGroupAccess::Unrestricted,
        };
        let json = serde_json::to_string(&user).expect("serialization failed");
        let deserialized: SessionUser =
            serde_json::from_str(&json).expect("deserialization failed");
        assert_eq!(deserialized.user, user.user);
        assert_eq!(deserialized.role, user.role);
        assert_eq!(deserialized.check_groups, user.check_groups);
    }

    #[test]
    fn test_legacy_session_requires_reauthentication() {
        assert!(serde_json::from_str::<SessionUser>(
            r#"{"user":"alice@example.com","role":"viewer"}"#
        )
        .is_err());
    }

    #[test]
    fn test_check_group_access_respects_scope_and_admin_bypass() {
        let scoped_viewer = SessionUser {
            user: "viewer@example.com".to_string(),
            role: UserRole::Viewer,
            check_groups: CheckGroupAccess::Included(vec!["home".to_string()]),
        };
        assert!(scoped_viewer.can_access_check_group(Some("home")));
        assert!(!scoped_viewer.can_access_check_group(Some("services")));
        assert!(!scoped_viewer.can_access_check_group(None));

        let admin = SessionUser {
            user: "admin@example.com".to_string(),
            role: UserRole::Admin,
            check_groups: CheckGroupAccess::Included(vec!["home".to_string()]),
        };
        assert!(admin.can_access_check_group(Some("services")));
        assert!(admin.can_access_check_group(None));
    }

    #[test]
    fn test_api_key_credential_creation() {
        let credential = ApiKeyCredential {
            binding: "test-binding".to_string(),
            role: UserRole::Operator,
            check_groups: Some(vec!["home".to_string()]),
            agent_targets: None,
            node_name: None,
        };
        assert_eq!(credential.binding, "test-binding");
        assert_eq!(credential.role, UserRole::Operator);
        assert_eq!(credential.check_groups, Some(vec!["home".to_string()]));
    }

    #[test]
    fn resolves_single_and_multiple_agent_targets() {
        assert_eq!(
            resolve_agent_targets(Some("nas"), None).unwrap(),
            Some(vec!["nas".to_owned()])
        );
        assert_eq!(
            resolve_agent_targets(None, Some(&["nas".to_owned(), "linux-hosts".to_owned()]))
                .unwrap(),
            Some(vec!["nas".to_owned(), "linux-hosts".to_owned()])
        );
        assert_eq!(resolve_agent_targets(None, None).unwrap(), None);
    }

    #[test]
    fn rejects_invalid_agent_target_bindings() {
        assert!(resolve_agent_targets(Some("nas"), Some(&["linux-hosts".to_owned()])).is_err());
        assert!(resolve_agent_targets(None, Some(&[])).is_err());
        assert!(resolve_agent_targets(None, Some(&["../nas".to_owned()])).is_err());
        assert!(resolve_agent_targets(None, Some(&["nas".to_owned(), "nas".to_owned()])).is_err());
    }

    #[test]
    fn test_user_role_equality() {
        assert_eq!(UserRole::Admin, UserRole::Admin);
        assert_ne!(UserRole::Admin, UserRole::Operator);
        assert_ne!(UserRole::Operator, UserRole::Viewer);
    }

    #[test]
    fn test_session_user_role_matching() {
        let admin_user = SessionUser {
            user: "admin@test.com".to_string(),
            role: UserRole::Admin,
            check_groups: CheckGroupAccess::Included(vec!["limited".to_string()]),
        };
        let operator_user = SessionUser {
            user: "op@test.com".to_string(),
            role: UserRole::Operator,
            check_groups: CheckGroupAccess::Unrestricted,
        };
        let viewer_user = SessionUser {
            user: "view@test.com".to_string(),
            role: UserRole::Viewer,
            check_groups: CheckGroupAccess::Unrestricted,
        };

        assert!(matches!(admin_user.role, UserRole::Admin));
        assert!(matches!(operator_user.role, UserRole::Operator));
        assert!(matches!(viewer_user.role, UserRole::Viewer));
    }
}
