use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use crate::{
    auth::{self, Admin, AgentApiKey, Authenticated, Operator, SessionUser},
    check::{Check, SharedPinglowChecks},
    config::PinglowConfig,
    load_single_runnable_check, notification_mute_state,
    scheduler::enqueue_check,
};
use chrono::{DateTime, FixedOffset, Utc};
use kube::{Api, Client as KubeClient};
use log::warn;
use pinglow_common::{
    redis::{ack_and_delete, check_stream_for_target, redis_client, resolve_script},
    CheckResult, CheckResultStatus, PinglowCheck, ScriptLanguage,
};
use redis::{Client as RedisClient, Value as RedisValue};
use rocket::{
    delete, get, http::Status, post, put, response::status, routes, serde::json::Json, Rocket,
    Shutdown, State,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::time::{sleep, Instant};
use tokio_postgres::Client;
use utoipa::{
    openapi::security::{ApiKeyValue, SecurityScheme},
    Modify, OpenApi, ToSchema,
};

pub async fn start_rocket(
    pinglow_config: PinglowConfig,
    shared_checks: SharedPinglowChecks,
    client: Arc<tokio_postgres::Client>,
) -> Result<(Rocket<rocket::Ignite>, Shutdown), Box<dyn std::error::Error + Send + Sync>> {
    let redis = redis_client()?;
    let auth_state = auth::create_auth_state(&pinglow_config, redis).await?;
    let gateway_state = AgentGatewayState {
        redis: auth_state.redis.clone(),
        next_target_index: Arc::new(AtomicUsize::new(0)),
        stream_max_len: pinglow_config.redis_stream_max_len,
    };
    tokio::spawn(auth::watch_bindings(
        pinglow_config.clone(),
        auth_state.clone(),
    ));
    tokio::spawn(auth::reconcile_api_keys(
        pinglow_config.clone(),
        auth_state.clone(),
    ));
    if pinglow_config.node_monitoring_enabled
        && pinglow_config.node_credentials_namespace != pinglow_config.target_namespace
    {
        tokio::spawn(auth::reconcile_node_api_keys(
            pinglow_config.node_credentials_namespace.clone(),
            auth_state.clone(),
        ));
    }
    let kube_client = kube::Client::try_default().await?;
    let rocket = build_rocket(
        pinglow_config,
        shared_checks,
        client,
        auth_state,
        gateway_state,
        kube_client,
    );

    let rocket = rocket.ignite().await?;

    let shutdown = rocket.shutdown();

    Ok((rocket, shutdown))
}

/// Every state a route asks for must be managed here, or Rocket refuses to start.
fn build_rocket(
    pinglow_config: PinglowConfig,
    shared_checks: SharedPinglowChecks,
    client: Arc<tokio_postgres::Client>,
    auth_state: Arc<auth::AuthState>,
    gateway_state: AgentGatewayState,
    kube_client: kube::Client,
) -> Rocket<rocket::Build> {
    let figment = rocket::Config::figment()
        .merge(("address", "0.0.0.0"))
        .merge(("port", 8000));

    rocket::custom(figment)
        .manage(pinglow_config)
        .manage(shared_checks)
        .manage(client)
        .manage(auth_state)
        .manage(gateway_state)
        .manage(kube_client)
        .mount(
            "/",
            routes![
                auth::login,
                auth::callback,
                auth::me,
                auth::logout,
                get_checks,
                get_check_status,
                get_check_history,
                get_performance_data,
                mute_check,
                unmute_check,
                process_check_result,
                schedule_now,
                auth::agent_enroll,
                agent_next_job,
                agent_submit_result,
                agent_next_update,
                list_agents,
                enqueue_agent_update
            ],
        )
}

#[derive(Clone)]
struct AgentGatewayState {
    redis: RedisClient,
    next_target_index: Arc<AtomicUsize>,
    stream_max_len: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentJob {
    id: String,
    target: String,
    expires_at: DateTime<Utc>,
    check: PinglowCheck,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentResultPayload {
    #[serde(default)]
    target: Option<String>,
    check_name: String,
    output: String,
    status: CheckResultStatus,
    timestamp: DateTime<Utc>,
}

const AGENT_HEARTBEAT_PREFIX: &str = "pinglow:agent-heartbeat:";
const AGENT_UPDATE_PREFIX: &str = "pinglow:agent-update:";

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentStatus {
    binding: String,
    agent_id: String,
    version: String,
    container: bool,
    targets: Vec<String>,
    last_seen: DateTime<Utc>,
    #[serde(default)]
    upgrade_available: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentsResponse {
    agents: Vec<AgentStatus>,
    current_version: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentUpdate {
    version: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentUpdatePayload {
    version: String,
}

#[get("/agent/update")]
async fn agent_next_update(
    agent: AgentApiKey,
    state: &State<AgentGatewayState>,
) -> Result<Json<AgentUpdate>, Status> {
    if agent.node_name.is_some() {
        return Err(Status::Forbidden);
    }
    let mut connection = state
        .redis
        .get_multiplexed_async_connection()
        .await
        .map_err(|_| Status::ServiceUnavailable)?;
    let stream = format!("{AGENT_UPDATE_PREFIX}{}", agent.binding);
    let update: RedisValue = redis::cmd("XREVRANGE")
        .arg(&stream)
        .arg("+")
        .arg("-")
        .arg("COUNT")
        .arg(1)
        .query_async(&mut connection)
        .await
        .map_err(|_| Status::ServiceUnavailable)?;
    let RedisValue::Array(entries) = update else {
        return Err(Status::ServiceUnavailable);
    };
    let Some(RedisValue::Array(entry)) = entries.first() else {
        return Err(Status::NoContent);
    };
    let Some(RedisValue::BulkString(id)) = entry.first() else {
        return Err(Status::ServiceUnavailable);
    };
    let version = entry
        .get(1)
        .and_then(|fields| parse_update_fields(fields))
        .ok_or(Status::ServiceUnavailable)?;
    redis::cmd("XDEL")
        .arg(&stream)
        .arg(id)
        .query_async::<()>(&mut connection)
        .await
        .map_err(|_| Status::ServiceUnavailable)?;
    Ok(Json(AgentUpdate { version }))
}

fn parse_update_fields(value: &RedisValue) -> Option<String> {
    let RedisValue::Array(fields) = value else {
        return None;
    };
    fields
        .chunks_exact(2)
        .find_map(|pair| match (&pair[0], &pair[1]) {
            (RedisValue::BulkString(key), RedisValue::BulkString(value)) if key == b"version" => {
                String::from_utf8(value.clone()).ok()
            }
            _ => None,
        })
}

#[get("/agents")]
async fn list_agents(
    _admin: Admin,
    state: &State<AgentGatewayState>,
) -> Result<Json<AgentsResponse>, Status> {
    let mut connection = state
        .redis
        .get_multiplexed_async_connection()
        .await
        .map_err(|_| Status::ServiceUnavailable)?;
    let mut cursor = 0;
    let mut keys = Vec::new();
    loop {
        let (next, page): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(format!("{AGENT_HEARTBEAT_PREFIX}*"))
            .arg("COUNT")
            .arg(100)
            .query_async(&mut connection)
            .await
            .map_err(|_| Status::ServiceUnavailable)?;
        keys.extend(page);
        cursor = next;
        if cursor == 0 {
            break;
        }
    }
    let mut agents = Vec::new();
    for key in keys {
        let payload: Option<String> = redis::cmd("GET")
            .arg(key)
            .query_async(&mut connection)
            .await
            .map_err(|_| Status::ServiceUnavailable)?;
        if let Some(payload) = payload {
            if let Ok(agent) = serde_json::from_str::<AgentStatus>(&payload) {
                agents.push(agent);
            }
        }
    }
    let current_version = env!("CARGO_PKG_VERSION").to_owned();
    for agent in &mut agents {
        agent.upgrade_available =
            !agent.container && upgrade_available(&agent.version, &current_version);
    }

    agents.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
    Ok(Json(AgentsResponse {
        agents,
        current_version,
    }))
}

fn upgrade_available(agent_version: &str, current_version: &str) -> bool {
    semver::Version::parse(agent_version.trim_start_matches('v')).is_ok_and(|agent| {
        semver::Version::parse(current_version).is_ok_and(|current| agent < current)
    })
}

#[post("/agents/<binding>/update", data = "<payload>")]
async fn enqueue_agent_update(
    _admin: Admin,
    state: &State<AgentGatewayState>,
    binding: &str,
    payload: Json<AgentUpdatePayload>,
) -> Result<Status, Status> {
    if payload.version.is_empty()
        || payload.version.len() > 64
        || !payload
            .version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(Status::BadRequest);
    }
    let mut connection = state
        .redis
        .get_multiplexed_async_connection()
        .await
        .map_err(|_| Status::ServiceUnavailable)?;
    redis::cmd("XADD")
        .arg(format!("{AGENT_UPDATE_PREFIX}{binding}"))
        .arg("*")
        .arg("version")
        .arg(&payload.version)
        .query_async::<()>(&mut connection)
        .await
        .map_err(|_| Status::ServiceUnavailable)?;
    Ok(Status::Accepted)
}

#[post("/agent/jobs/next")]
async fn agent_next_job(
    agent: AgentApiKey,
    state: &State<AgentGatewayState>,
    config: &State<PinglowConfig>,
    client: &State<kube::Client>,
) -> Result<Json<AgentJob>, Status> {
    if agent.node_name.is_none() {
        let status = AgentStatus {
            binding: agent.binding.clone(),
            agent_id: agent.agent_id.clone(),
            version: agent.version.clone(),
            container: agent.container,
            targets: agent.targets.clone(),
            last_seen: Utc::now(),
            upgrade_available: false,
        };
        if let Ok(mut connection) = state.redis.get_multiplexed_async_connection().await {
            let _ = redis::cmd("SET")
                .arg(format!("{AGENT_HEARTBEAT_PREFIX}{}", status.binding))
                .arg(serde_json::to_string(&status).unwrap_or_default())
                .arg("EX")
                .arg(120)
                .query_async::<()>(&mut connection)
                .await;
        }
    }
    let streams: Vec<(String, String)> = agent
        .targets
        .iter()
        .map(|target| {
            let run_on = format!("agent/{target}");
            let stream = check_stream_for_target(&run_on).ok_or(Status::BadRequest)?;
            Ok((target.clone(), stream))
        })
        .collect::<Result<_, Status>>()?;
    if streams.is_empty() {
        return Err(Status::Forbidden);
    }

    let mut connection = state
        .redis
        .get_multiplexed_async_connection()
        .await
        .map_err(|_| Status::ServiceUnavailable)?;

    for (target, stream) in &streams {
        match redis::cmd("XGROUP")
            .arg("CREATE")
            .arg(stream)
            .arg("agents")
            .arg("0")
            .arg("MKSTREAM")
            .query_async::<()>(&mut connection)
            .await
        {
            Ok(()) => {}
            Err(error) if error.to_string().contains("BUSYGROUP") => {}
            Err(error) => {
                log::error!("Failed to create stream group for {target}: {error}");
                return Err(Status::ServiceUnavailable);
            }
        }
    }

    let consumer = format!("agent-{}", agent.binding);
    let deadline = Instant::now() + Duration::from_secs(10);
    let initial_target = state.next_target_index.fetch_add(1, Ordering::Relaxed) % streams.len();
    'pending: for offset in 0..streams.len() {
        let (target, stream) = &streams[(initial_target + offset) % streams.len()];
        loop {
            if Instant::now() >= deadline {
                break 'pending;
            }

            let Some((id, fields)) = claim_agent_job(
                &mut connection,
                stream,
                &consumer,
                &format!("agent/{target}"),
            )
            .await
            .map_err(|error| {
                log::error!("Failed to recover pending job for agent target {target}: {error}");
                Status::ServiceUnavailable
            })?
            else {
                break;
            };

            if let Some(job) = parse_agent_job(&id, fields, target)? {
                let job = with_script(&mut connection, job).await?;
                return Ok(Json(restrict_node_job(job, &agent, config, client).await));
            }

            acknowledge_expired_agent_job(&mut connection, stream, &id, target).await?;
        }
    }

    'poll: loop {
        if Instant::now() >= deadline {
            return Err(Status::NoContent);
        }

        let start = state.next_target_index.fetch_add(1, Ordering::Relaxed) % streams.len();
        for offset in 0..streams.len() {
            let (target, stream) = &streams[(start + offset) % streams.len()];
            let response: Option<RedisValue> = redis::cmd("XREADGROUP")
                .arg("GROUP")
                .arg("agents")
                .arg(&consumer)
                .arg("COUNT")
                .arg(1)
                .arg("STREAMS")
                .arg(stream)
                .arg(">")
                .query_async(&mut connection)
                .await
                .map_err(|error| {
                    log::error!("Failed to read agent queue for {target}: {error}");
                    Status::ServiceUnavailable
                })?;
            if let Some(value) = response {
                let (id, fields) = pinglow_common::redis::parse_stream_payload(value)
                    .ok_or(Status::InternalServerError)?;
                if let Some(job) = parse_agent_job(&id, fields, target)? {
                    let job = with_script(&mut connection, job).await?;
                    return Ok(Json(restrict_node_job(job, &agent, config, client).await));
                }

                acknowledge_expired_agent_job(&mut connection, stream, &id, target).await?;
                continue 'poll;
            }
        }

        if Instant::now() >= deadline {
            return Err(Status::NoContent);
        }
        sleep(Duration::from_millis(200)).await;
    }
}

/// Agents have no Redis access, so the script is sent along with the job.
async fn with_script(
    connection: &mut redis::aio::MultiplexedConnection,
    mut job: AgentJob,
) -> Result<AgentJob, Status> {
    resolve_script(connection, &mut job.check)
        .await
        .map_err(|error| {
            log::error!("Failed to load the script of job {}: {error}", job.id);
            Status::ServiceUnavailable
        })?;
    Ok(job)
}

/// Enforces the node allowlist before a job leaves the controller. Keys that do not
/// belong to a node agent are not affected: their allowlist lives on their host.
async fn restrict_node_job(
    mut job: AgentJob,
    agent: &AgentApiKey,
    config: &PinglowConfig,
    client: &kube::Client,
) -> AgentJob {
    let Some(node_name) = agent.node_name.as_deref() else {
        return job;
    };
    let checks: Api<Check> = Api::namespaced(client.clone(), &config.target_namespace);
    let access = match checks.get_opt(&job.check.check_name).await {
        Ok(Some(check)) => auth::node_access(&check, node_name, &config.node_monitoring_checks),
        Ok(None) => auth::NodeAccess::Denied,
        Err(error) => {
            log::error!(
                "Cannot authorize job for Check {}: {error}",
                job.check.check_name
            );
            auth::NodeAccess::Denied
        }
    };
    redact_check(&mut job.check, access);
    job
}

/// The job is still delivered, so the agent can report why it did not run.
fn redact_check(check: &mut PinglowCheck, access: auth::NodeAccess) {
    if access == auth::NodeAccess::Full {
        return;
    }
    check.script = None;
    check.script_ref = None;
    check.secrets = None;
    if access == auth::NodeAccess::Denied {
        check.collector = None;
    }
}

fn parse_agent_job(
    id: &str,
    fields: HashMap<String, String>,
    target: &str,
) -> Result<Option<AgentJob>, Status> {
    let payload = fields.get("payload").ok_or(Status::InternalServerError)?;
    let mut check: PinglowCheck =
        serde_json::from_str(payload).map_err(|_| Status::InternalServerError)?;
    if check.run_on != format!("agent/{target}") {
        return Err(Status::InternalServerError);
    }
    let expires_at = check.expires_at.ok_or(Status::InternalServerError)?;
    if expires_at <= Utc::now() {
        return Ok(None);
    }

    check.telegram_channels.clear();
    Ok(Some(AgentJob {
        id: id.to_owned(),
        target: target.to_owned(),
        expires_at,
        check,
    }))
}

async fn acknowledge_expired_agent_job(
    connection: &mut redis::aio::MultiplexedConnection,
    stream: &str,
    id: &str,
    target: &str,
) -> Result<(), Status> {
    let acknowledged = ack_and_delete(connection, stream, "agents", id)
        .await
        .map_err(|error| {
            log::error!("Failed to discard expired job {id} for agent target {target}: {error}");
            Status::ServiceUnavailable
        })?;

    if !acknowledged {
        log::debug!("Expired job {id} for agent target {target} was already acknowledged");
    } else {
        log::debug!("Discarded expired job {id} for agent target {target}");
    }

    Ok(())
}

async fn claim_agent_job(
    connection: &mut redis::aio::MultiplexedConnection,
    stream: &str,
    consumer: &str,
    target: &str,
) -> anyhow::Result<Option<(String, HashMap<String, String>)>> {
    let response: RedisValue = redis::cmd("XAUTOCLAIM")
        .arg(stream)
        .arg("agents")
        .arg(consumer)
        .arg(3660000)
        .arg("0-0")
        .arg("COUNT")
        .arg(1)
        .query_async(connection)
        .await?;
    let RedisValue::Array(parts) = response else {
        anyhow::bail!("Invalid XAUTOCLAIM response");
    };
    let Some(RedisValue::Array(entries)) = parts.get(1) else {
        anyhow::bail!("Invalid XAUTOCLAIM entries");
    };
    let Some(entry) = entries.first() else {
        return Ok(None);
    };
    let (id, fields) = parse_stream_entry(entry.clone())?;
    let payload = fields
        .get("payload")
        .ok_or_else(|| anyhow::anyhow!("Missing task payload"))?;
    let check: PinglowCheck = serde_json::from_str(payload)?;
    if check.run_on != target {
        anyhow::bail!("Recovered task does not belong to this agent");
    }
    Ok(Some((id, fields)))
}

fn parse_stream_entry(value: RedisValue) -> anyhow::Result<(String, HashMap<String, String>)> {
    let RedisValue::Array(entry) = value else {
        anyhow::bail!("Invalid Redis stream entry");
    };
    let Some(RedisValue::BulkString(id)) = entry.first() else {
        anyhow::bail!("Missing Redis stream entry id");
    };
    let id = String::from_utf8_lossy(id).into_owned();
    let Some(RedisValue::Array(fields)) = entry.get(1) else {
        anyhow::bail!("Missing Redis stream entry fields");
    };
    let mut map = HashMap::new();
    let mut iter = fields.iter();
    while let (Some(RedisValue::BulkString(key)), Some(RedisValue::BulkString(value))) =
        (iter.next(), iter.next())
    {
        map.insert(
            String::from_utf8_lossy(key).into_owned(),
            String::from_utf8_lossy(value).into_owned(),
        );
    }
    Ok((id, map))
}

#[post("/agent/jobs/<job_id>/result", data = "<payload>")]
async fn agent_submit_result(
    agent: AgentApiKey,
    state: &State<AgentGatewayState>,
    job_id: &str,
    payload: Json<AgentResultPayload>,
) -> Result<(), status::Custom<String>> {
    let payload = payload.into_inner();
    let target = resolve_agent_result_target(payload.target, &agent.targets).map_err(|status| {
        let message = match status {
            Status::BadRequest => "Result target is required for a multi-target agent",
            _ => "Agent is not authorized for this target",
        };
        status::Custom(status, message.to_owned())
    })?;
    let run_on = format!("agent/{target}");
    let stream = check_stream_for_target(&run_on)
        .ok_or_else(|| status::Custom(Status::BadRequest, "Invalid agent target".to_owned()))?;
    let mut connection = state
        .redis
        .get_multiplexed_async_connection()
        .await
        .map_err(|error| {
            status::Custom(
                Status::ServiceUnavailable,
                format!("Cannot connect to job queue: {error}"),
            )
        })?;
    let entries: RedisValue = redis::cmd("XRANGE")
        .arg(&stream)
        .arg(job_id)
        .arg(job_id)
        .query_async(&mut connection)
        .await
        .map_err(|error| status::Custom(Status::InternalServerError, error.to_string()))?;
    let RedisValue::Array(entries) = entries else {
        return Err(status::Custom(
            Status::NotFound,
            "Job does not exist".to_owned(),
        ));
    };
    let Some(entry) = entries.first() else {
        // Completed jobs are deleted, so a retried submission only finds the marker.
        let completed: bool = redis::cmd("EXISTS")
            .arg(agent_result_key(&stream, job_id))
            .query_async(&mut connection)
            .await
            .map_err(|error| status::Custom(Status::InternalServerError, error.to_string()))?;
        if completed {
            return Ok(());
        }
        return Err(status::Custom(
            Status::NotFound,
            "Job does not exist".to_owned(),
        ));
    };
    let (_, fields) = parse_stream_entry(entry.clone())
        .map_err(|error| status::Custom(Status::InternalServerError, error.to_string()))?;
    let queued_check: PinglowCheck = fields
        .get("payload")
        .ok_or_else(|| status::Custom(Status::InternalServerError, "Job payload is missing".into()))
        .and_then(|value| {
            serde_json::from_str(value)
                .map_err(|error| status::Custom(Status::InternalServerError, error.to_string()))
        })?;
    if queued_check.run_on != run_on || queued_check.check_name != payload.check_name {
        return Err(status::Custom(
            Status::Forbidden,
            "Job does not belong to this agent or check".to_owned(),
        ));
    }

    let result = CheckResult {
        check_name: queued_check.check_name,
        output: payload.output.clone(),
        status: payload.status.clone(),
        timestamp: Some(payload.timestamp),
        telegram_channels: queued_check.telegram_channels.into(),
        mute_notifications: queued_check.mute_notifications,
        mute_notifications_until: queued_check.mute_notifications_until,
        notification_policy: queued_check.notification_policy,
    };
    let serialized = serde_json::to_string(&result)
        .map_err(|error| status::Custom(Status::InternalServerError, error.to_string()))?;
    let outcome = store_agent_result(
        &mut connection,
        &stream,
        job_id,
        serialized,
        state.stream_max_len,
    )
    .await
    .map_err(|error| status::Custom(Status::InternalServerError, error.to_string()))?;
    if outcome < 0 {
        return Err(status::Custom(
            Status::Conflict,
            "Job is not pending for this agent".to_owned(),
        ));
    }
    Ok(())
}

fn agent_result_key(stream: &str, job_id: &str) -> String {
    format!("pinglow:agent-result:{stream}:{job_id}")
}

/// Atomically publishes the result of a pending agent job and removes the job.
/// Returns 1 if stored, 0 if it had already been stored, -1 if not pending.
async fn store_agent_result(
    connection: &mut redis::aio::MultiplexedConnection,
    stream: &str,
    job_id: &str,
    serialized: String,
    max_len: usize,
) -> Result<i32, redis::RedisError> {
    let script = r#"
        if redis.call('GET', KEYS[3]) then return 0 end
        local pending = redis.call('XPENDING', KEYS[1], ARGV[1], ARGV[2], ARGV[2], 1)
        if #pending == 0 then return -1 end
        local result_id = redis.call('XADD', KEYS[2], 'MAXLEN', '~', ARGV[4], '*', 'payload', ARGV[3])
        redis.call('XACKDEL', KEYS[1], ARGV[1], 'IDS', 1, ARGV[2])
        redis.call('SET', KEYS[3], result_id, 'EX', 86400)
        return 1
    "#;
    redis::cmd("EVAL")
        .arg(script)
        .arg(3)
        .arg(stream)
        .arg("pinglow:results")
        .arg(agent_result_key(stream, job_id))
        .arg("agents")
        .arg(job_id)
        .arg(serialized)
        .arg(max_len)
        .query_async(connection)
        .await
}

fn resolve_agent_result_target(
    target: Option<String>,
    allowed_targets: &[String],
) -> Result<String, Status> {
    let target = match target {
        Some(target) => target,
        None if allowed_targets.len() == 1 => allowed_targets[0].clone(),
        None => return Err(Status::BadRequest),
    };
    if allowed_targets.iter().any(|allowed| allowed == &target) {
        Ok(target)
    } else {
        Err(Status::Forbidden)
    }
}

#[derive(Serialize, ToSchema, Debug)]
pub struct SimpleCheckDto {
    pub check_name: String,
    pub passive: bool,
    pub interval: Option<u64>,
    pub group_id: Option<String>,
    pub group_name: Option<String>,
    //pub language: Option<ScriptLanguage>,
}

impl From<&Arc<PinglowCheck>> for SimpleCheckDto {
    fn from(value: &Arc<PinglowCheck>) -> Self {
        Self {
            check_name: value.check_name.clone(),
            passive: value.passive,
            interval: value.interval,
            group_id: value.group_id.clone(),
            group_name: value.group_name.clone(),
            //language: value.as_ref().script.as_ref().map(|c| c.language.clone()),
        }
    }
}

fn check_group_is_accessible(user: &SessionUser, group_id: Option<&str>) -> bool {
    user.can_access_check_group(group_id)
}

fn find_accessible_check<'a>(
    user: &SessionUser,
    checks: &'a HashMap<String, Arc<PinglowCheck>>,
    target_check: &str,
) -> Option<&'a Arc<PinglowCheck>> {
    checks
        .get(target_check)
        .filter(|check| check_group_is_accessible(user, check.group_id.as_deref()))
}

fn invalid_target_check() -> status::Custom<String> {
    status::Custom(Status::NotFound, "Invalid target check".to_owned())
}

#[derive(Serialize, ToSchema)]
pub struct SimpleCheckResultDto {
    pub check_name: String,
    pub passive: bool,
    pub run_on: String,
    pub output: String,
    pub status: CheckResultStatus,
    pub timestamp: Option<DateTime<Utc>>,
    pub notifications_muted: Option<bool>,
    pub notifications_muted_until: Option<DateTime<Utc>>,
}

#[utoipa::path(
    get,
    path = "/checks",
    responses(
        (status = 200, description = "List of checks", body = [SimpleCheckDto])
    )
)]
#[get("/checks")]
pub async fn get_checks(
    user: Authenticated,
    checks: &State<SharedPinglowChecks>,
) -> Json<Vec<SimpleCheckDto>> {
    let runnable_checks = checks.read().await;

    let simple_checks_to_return: Vec<SimpleCheckDto> = runnable_checks
        .values()
        .filter(|check| check_group_is_accessible(&user.0, check.group_id.as_deref()))
        .map(|check| check.into())
        .collect();

    Json(simple_checks_to_return)
}

#[utoipa::path(
    get,
    path = "/check-status/{target_check}",
     params(
        ("target_check" = String, Path, description = "The check for which we would like to know the status")
    ),
    responses(
        (status = 200, description = "The last status of the check", body = [SimpleCheckResultDto])
    )
)]
#[get("/check-status/<target_check>")]
pub async fn get_check_status(
    user: Authenticated,
    checks: &State<SharedPinglowChecks>,
    client: &State<Arc<Client>>,
    pinglow_config: &State<PinglowConfig>,
    target_check: &str,
) -> Option<Json<SimpleCheckResultDto>> {
    let runnable_checks = checks.read().await;

    let check = find_accessible_check(&user.0, &runnable_checks, target_check)?;

    let notifications_muted = notification_mute_state(
        check.mute_notifications,
        check.mute_notifications_until,
        Utc::now(),
    );

    let last_check_result_from_db = client.query_opt("SELECT timestamp,status,output from check_result where check_name = $1 order by timestamp desc limit 1", &[&target_check]).await.ok()?;

    let last_check_result = if let Some(last_check_result) = last_check_result_from_db {
        last_check_result
    } else {
        let status = if pinglow_common::is_check_stale(
            None,
            check.created_at,
            check.interval,
            pinglow_config.stale_grace_seconds,
            Utc::now(),
        ) {
            CheckResultStatus::Stale
        } else {
            CheckResultStatus::Pending
        };
        return Some(Json(SimpleCheckResultDto {
            check_name: target_check.to_string(),
            passive: check.passive,
            run_on: check.run_on.clone(),
            output: "Check still needs to be executed".to_owned(),
            status,
            timestamp: None,
            notifications_muted,
            notifications_muted_until: check.mute_notifications_until,
        }));
    };

    let check_status: i16 = last_check_result.get("status");
    let timestamp: DateTime<Utc> = last_check_result.get("timestamp");
    let status = if pinglow_common::is_check_stale(
        Some(timestamp),
        check.created_at,
        check.interval,
        pinglow_config.stale_grace_seconds,
        Utc::now(),
    ) {
        CheckResultStatus::Stale
    } else {
        CheckResultStatus::from(check_status)
    };
    Some(Json(SimpleCheckResultDto {
        check_name: target_check.to_string(),
        passive: check.passive,
        run_on: check.run_on.clone(),
        output: last_check_result.get("output"),
        status,
        timestamp: Some(timestamp),
        notifications_muted,
        notifications_muted_until: check.mute_notifications_until,
    }))
}

#[derive(Serialize, ToSchema)]
pub struct CheckHistoryEntryDto {
    pub timestamp: DateTime<Utc>,
    pub status: CheckResultStatus,
    pub output: String,
}

#[derive(Serialize, ToSchema)]
pub struct CheckHistoryPageDto {
    #[schema(minimum = 1)]
    pub page: u32,
    #[schema(minimum = 1)]
    pub size: u32,
    pub total: i64,
    pub history: Vec<CheckHistoryEntryDto>,
}

fn validate_history_pagination(
    page: Option<u32>,
    size: Option<u32>,
) -> Result<(u32, u32, i64), status::Custom<String>> {
    let page = page.unwrap_or(1);
    let size = size.unwrap_or(10);

    if page == 0 || size == 0 {
        return Err(status::Custom(
            Status::BadRequest,
            "page and size must be greater than zero".to_owned(),
        ));
    }

    let offset = (i64::from(page) - 1)
        .checked_mul(i64::from(size))
        .ok_or(status::Custom(
            Status::BadRequest,
            "Requested page is too large".to_owned(),
        ))?;

    Ok((page, size, offset))
}

const STATE_CHANGE_HISTORY_CTE: &str = "WITH ordered AS (
    SELECT timestamp, status, output,
           LEAD(status) OVER (ORDER BY timestamp DESC) AS older_status
    FROM check_result
    WHERE check_name = $1
)";

const STATE_CHANGE_FILTER: &str = "older_status IS NULL OR status <> older_status";

#[utoipa::path(
    get,
    path = "/check-history/{target_check}",
    params(
        ("target_check" = String, Path, description = "The check whose status history is requested"),
        ("page" = Option<u32>, Query, description = "1-based page number", minimum = 1, example = 1),
        ("size" = Option<u32>, Query, description = "Number of history entries per page (defaults to 10)", minimum = 1, example = 10),
        ("state_changes" = Option<bool>, Query, description = "When true, return only the newest result in each consecutive run of the same status", example = true)
    ),
    responses(
        (status = 200, description = "Paginated status history for the check", body = CheckHistoryPageDto),
        (status = 400, description = "Invalid pagination parameters"),
        (status = 404, description = "The check does not exist"),
        (status = 500, description = "Failed to retrieve check history")
    )
)]
#[get("/check-history/<target_check>?<page>&<size>&<state_changes>")]
pub async fn get_check_history(
    user: Authenticated,
    checks: &State<SharedPinglowChecks>,
    client: &State<Arc<Client>>,
    target_check: &str,
    page: Option<u32>,
    size: Option<u32>,
    state_changes: Option<bool>,
) -> Result<Json<CheckHistoryPageDto>, status::Custom<String>> {
    let (page, size, offset) = validate_history_pagination(page, size)?;
    let state_changes = state_changes.unwrap_or(false);

    let runnable_checks = checks.read().await;
    let _check = find_accessible_check(&user.0, &runnable_checks, target_check)
        .cloned()
        .ok_or_else(invalid_target_check)?;
    drop(runnable_checks);

    let total_query = if state_changes {
        format!(
            "{STATE_CHANGE_HISTORY_CTE}
            SELECT COUNT(*) FROM ordered WHERE {STATE_CHANGE_FILTER}"
        )
    } else {
        "SELECT COUNT(*) FROM check_result WHERE check_name = $1".to_owned()
    };
    let total: i64 = client
        .query_one(&total_query, &[&target_check])
        .await
        .map_err(|e| {
            status::Custom(
                Status::InternalServerError,
                format!("Error retrieving check history count: {e}"),
            )
        })?
        .get(0);

    let history_query = if state_changes {
        format!(
            "{STATE_CHANGE_HISTORY_CTE}
            SELECT timestamp, status, output FROM ordered
            WHERE {STATE_CHANGE_FILTER}
            ORDER BY timestamp DESC LIMIT $2 OFFSET $3"
        )
    } else {
        "SELECT timestamp, status, output FROM check_result
        WHERE check_name = $1
        ORDER BY timestamp DESC LIMIT $2 OFFSET $3"
            .to_owned()
    };
    let rows = client
        .query(&history_query, &[&target_check, &i64::from(size), &offset])
        .await
        .map_err(|e| {
            status::Custom(
                Status::InternalServerError,
                format!("Error retrieving check history: {e}"),
            )
        })?;

    let history = rows
        .into_iter()
        .map(|row| {
            let status: i16 = row.get("status");
            CheckHistoryEntryDto {
                timestamp: row.get("timestamp"),
                status: CheckResultStatus::from(status),
                output: row.get("output"),
            }
        })
        .collect();

    Ok(Json(CheckHistoryPageDto {
        page,
        size,
        total,
        history,
    }))
}

#[derive(Debug, Deserialize)]
struct GroupedPerfData {
    timestamp: DateTime<Utc>,
    perf_data: HashMap<String, f32>,
}

#[utoipa::path(
    get,
    path = "/performance-data/{target_check}",
     params(
        ("target_check" = String, Path, description = "The check for which we would like to get the performance data")
    ),
    responses(
        (status = 200, description = "The performance data of the check", body = [BTreeMap<DateTime<Utc>, HashMap<String, f32>>])
    )
)]
#[get("/performance-data/<target_check>")]
pub async fn get_performance_data(
    user: Authenticated,
    checks: &State<SharedPinglowChecks>,
    client: &State<Arc<Client>>,
    target_check: &str,
) -> Option<Json<BTreeMap<DateTime<Utc>, HashMap<String, f32>>>> {
    let runnable_checks = checks.read().await;

    let _check = find_accessible_check(&user.0, &runnable_checks, target_check)?;

    let raw_perf_data_rows = client.query("SELECT timestamp, json_object_agg(perf_key, perf_value ORDER BY perf_key) AS perf_data FROM check_result_perf_data WHERE check_name = $1 GROUP BY timestamp ORDER BY timestamp;", &[&target_check]).await.ok()?;

    let mut perf_data = Vec::new();

    for raw_perf_data in raw_perf_data_rows {
        let timestamp: chrono::DateTime<Utc> = raw_perf_data.get("timestamp");
        let perf_data_json: Value = raw_perf_data.get("perf_data");

        // Convert JSON object to HashMap<String, f32>
        let perf_data_map: HashMap<String, f32> = serde_json::from_value(perf_data_json)
            .map_err(|e| {
                warn!("Failed to parse JSON perf_data: {e}");
                pinglow_common::error::SerializeError::DeserializationError(e.to_string())
            })
            .ok()?;

        perf_data.push(GroupedPerfData {
            timestamp,
            perf_data: perf_data_map,
        });
    }

    let map: BTreeMap<_, _> = perf_data
        .into_iter()
        .map(|entry| (entry.timestamp, entry.perf_data))
        .collect();

    Some(Json(map))
}

#[utoipa::path(
    put,
    path = "/check/{target_check}/mute?<until>",
     params(
        ("target_check" = String, Path, description = "The check we would like to mute")
    ),
    responses(
        (status = 200, description = "Whether the mute operation was successful")
    )
)]
#[put("/check/<target_check>/mute?<until>")]
pub async fn mute_check(
    user: Operator,
    checks: &State<SharedPinglowChecks>,
    pinglow_config: &State<PinglowConfig>,
    target_check: &str,
    until: Option<String>,
) -> Result<(), status::Custom<String>> {
    // Read actual shared checks
    let mut runnable_checks = checks.write().await;

    // Ensure we can find the target check
    let _check = find_accessible_check(&user.0, &runnable_checks, target_check)
        .ok_or_else(invalid_target_check)?;

    // Prepare the patch object
    let mut patch = serde_json::json!({
        "spec": {
            "muteNotifications": true
        }
    });

    // If until is specified try to parse it and set it in the patch object
    let mut until_date_time: Option<DateTime<FixedOffset>> = None;
    if let Some(until) = until {
        match chrono::DateTime::parse_from_rfc3339(&until) {
            Ok(until) => {
                until_date_time = Some(until);
                if let Some(spec) = patch.get_mut("spec").and_then(Value::as_object_mut) {
                    spec.insert(
                        "muteNotificationsUntil".to_string(),
                        json!(until.to_rfc3339()),
                    );
                }
            }
            Err(e) => {
                return Err(status::Custom(
                    Status::BadRequest,
                    format!("Invalid datetime format: {e}"),
                ))
            }
        }
    }

    // Get the checks Kube Api
    let client = kube::Client::try_default().await.map_err(|e| {
        status::Custom(
            Status::InternalServerError,
            format!("Error retrieving the Kube client: {e}"),
        )
    })?;
    let checks_api: Api<Check> = Api::namespaced(client.clone(), &pinglow_config.target_namespace);

    checks_api
        .patch(
            target_check,
            &kube::api::PatchParams::apply("pinglow"),
            &kube::api::Patch::Merge(&patch),
        )
        .await
        .map_err(|e| {
            status::Custom(
                Status::InternalServerError,
                format!("Error setting mute status: {e}"),
            )
        })?;

    let check = runnable_checks.get(target_check);

    if let Some(check) = check {
        let mut modified_check = (**check).clone();
        modified_check.mute_notifications = Some(true);

        if let Some(until_date_time) = until_date_time {
            modified_check.mute_notifications_until = Some(until_date_time.into());
        }

        runnable_checks.insert(target_check.to_string(), Arc::new(modified_check));
    }

    Ok(())
}

#[utoipa::path(
    delete,
    path = "/check/{target_check}/mute",
     params(
        ("target_check" = String, Path, description = "The check we would like to unmute")
    ),
    responses(
        (status = 200, description = "Whether the unmute operation was successful")
    )
)]
#[delete("/check/<target_check>/mute")]
pub async fn unmute_check(
    user: Operator,
    checks: &State<SharedPinglowChecks>,
    pinglow_config: &State<PinglowConfig>,
    target_check: &str,
) -> Result<(), status::Custom<String>> {
    // Read actual shared checks
    let mut runnable_checks = checks.write().await;

    // Ensure we can find the target check
    let _check = find_accessible_check(&user.0, &runnable_checks, target_check)
        .ok_or_else(invalid_target_check)?;

    // Prepare the patch object
    let patch = serde_json::json!({
        "spec": {
            "muteNotifications": false,
            "muteNotificationsUntil": null
        }
    });

    // Get the checks Kube Api
    let client = kube::Client::try_default().await.map_err(|e| {
        status::Custom(
            Status::InternalServerError,
            format!("Error retrieving the Kube client: {e}"),
        )
    })?;
    let checks_api: Api<Check> = Api::namespaced(client.clone(), &pinglow_config.target_namespace);

    checks_api
        .patch(
            target_check,
            &kube::api::PatchParams::apply("pinglow"),
            &kube::api::Patch::Merge(&patch),
        )
        .await
        .map_err(|e| {
            status::Custom(
                Status::InternalServerError,
                format!("Error setting unmute status: {e}"),
            )
        })?;

    let check = runnable_checks.get(target_check);

    if let Some(check) = check {
        let mut modified_check = (**check).clone();
        modified_check.mute_notifications = Some(false);
        modified_check.mute_notifications_until = None;

        runnable_checks.insert(target_check.to_string(), Arc::new(modified_check));
    }

    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ProcessCheckResultPayload {
    output: String,
    status: i32,
    #[serde(default)]
    image_jpg_base64: Option<String>, // Base64 image
}

#[utoipa::path(
    post,
    path = "/check/{target_check}/result",
     params(
        ("target_check" = String, Path, description = "The check for which we would like to send a result")
    ),
    responses(
        (status = 200, description = "Whether the processing of the check result was successful")
    )
)]
#[post("/check/<target_check>/result", data = "<check_result_payload>")]
pub async fn process_check_result(
    user: Operator,
    checks: &State<SharedPinglowChecks>,
    client: &State<Arc<Client>>,
    target_check: &str,
    check_result_payload: Json<ProcessCheckResultPayload>,
) -> Result<(), status::Custom<String>> {
    // Read actual shared checks
    let runnable_checks = checks.read().await;

    // Ensure we can find the target check
    let check = find_accessible_check(&user.0, &runnable_checks, target_check)
        .cloned()
        .ok_or_else(invalid_target_check)?;

    // Extract the inner result object
    let check_result_payload = check_result_payload.into_inner();

    // Create the actual full check result
    let check_result: CheckResult = CheckResult {
        check_name: target_check.to_owned(),
        output: check_result_payload.output,
        status: check_result_payload.status.into(),
        timestamp: Some(Utc::now()),
        telegram_channels: check.telegram_channels.clone().into(),
        mute_notifications: check.mute_notifications,
        mute_notifications_until: check.mute_notifications_until,
        notification_policy: check.notification_policy.clone(),
    };
    let http_client = reqwest::Client::new();

    crate::process_check_result(
        check_result,
        check_result_payload.image_jpg_base64,
        client,
        &http_client,
    )
    .await
    .map_err(|err| {
        status::Custom(
            Status::InternalServerError,
            format!("Error processing check result: {err}"),
        )
    })?;

    Ok(())
}

#[utoipa::path(
    post,
    path = "/check/{target_check}/schedule-now",
     params(
        ("target_check" = String, Path, description = "The check we would like to schedule now")
    ),
    responses(
        (status = 200, description = "Whether the immediate scheduling operation was successful")
    )
)]
#[post("/check/<target_check>/schedule-now")]
pub async fn schedule_now(
    user: Operator,
    pinglow_config: &State<PinglowConfig>,
    target_check: &str,
) -> Result<(), status::Custom<String>> {
    let client = KubeClient::try_default().await.map_err(|e| {
        status::Custom(
            Status::InternalServerError,
            format!("Error retrieving the Kube client: {e}"),
        )
    })?;
    let checks_api: Api<Check> = Api::namespaced(client.clone(), &pinglow_config.target_namespace);
    let definition = checks_api.get(target_check).await.map_err(|e| {
        status::Custom(
            if matches!(e, kube::Error::Api(ref response) if response.code == 404) {
                Status::NotFound
            } else {
                Status::InternalServerError
            },
            format!("Error retrieving check {target_check}: {e}"),
        )
    })?;
    if !check_group_is_accessible(&user.0, definition.spec.groupRef.as_deref()) {
        return Err(invalid_target_check());
    }
    let check = load_single_runnable_check(&definition, &client, pinglow_config)
        .await
        .map(Arc::new)
        .map_err(|e| {
            status::Custom(
                Status::InternalServerError,
                format!("Error resolving check {target_check}: {e}"),
            )
        })?;

    // Get redis client to enqueue the check
    let redis_client = redis_client().map_err(|e| {
        status::Custom(
            Status::InternalServerError,
            format!("Error retrieving the redis client: {e}"),
        )
    })?;

    let mut redis_conn = redis_client
        .get_multiplexed_async_connection()
        .await
        .map_err(|e| {
            status::Custom(
                Status::InternalServerError,
                format!("Error retrieving the connection to redis: {e}"),
            )
        })?;

    redis_conn.set_response_timeout(Duration::from_secs(30));

    enqueue_check(&mut redis_conn, &check, pinglow_config.redis_stream_max_len)
        .await
        .map_err(|e| {
            status::Custom(
                Status::InternalServerError,
                format!("Error adding check to run queue: {e}"),
            )
        })?;

    Ok(())
}

#[derive(OpenApi)]
#[openapi(
    paths(get_checks, get_check_status, get_check_history, get_performance_data, mute_check, unmute_check, process_check_result, schedule_now),
    components(schemas(
        SimpleCheckDto,
        SimpleCheckResultDto,
        CheckHistoryEntryDto,
        CheckHistoryPageDto,
        CheckResultStatus,
        ScriptLanguage
    )),
    info(
        title = "Pinglow RestAPI",
        version = "1.0.0",
        license(name = "MIT", url = "https://opensource.org/licenses/MIT"),
        description = "The RestAPI to interact with Pinglow"
    ),
    modifiers(&SecurityAddon),
    security(
        ("api_key" = [])
    )
)]
pub struct ApiDoc;

// Add bearer auth security scheme
struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        if let Some(components) = openapi.components.as_mut() {
            components.security_schemes.insert(
                "api_key".to_string(),
                SecurityScheme::ApiKey(utoipa::openapi::security::ApiKey::Header(
                    ApiKeyValue::new("x-api-key"),
                ))
                .into(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::CheckGroupAccess;
    use pinglow_common::CheckResultStatus;

    fn valid_update_version(version: &str) -> bool {
        !version.is_empty()
            && version.len() <= 64
            && version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    }

    #[test]
    fn agent_update_versions_are_safely_constrained() {
        assert!(valid_update_version("v0.21.0"));
        assert!(valid_update_version("0.21.0-beta_1"));
        assert!(!valid_update_version(""));
        assert!(!valid_update_version("../v0.21.0"));
        assert!(!valid_update_version("v0.21.0;rm"));
    }

    #[test]
    fn update_stream_fields_yield_the_target_version() {
        let fields = RedisValue::Array(vec![
            RedisValue::BulkString(b"version".to_vec()),
            RedisValue::BulkString(b"v0.21.0".to_vec()),
        ]);
        assert_eq!(parse_update_fields(&fields).as_deref(), Some("v0.21.0"));
    }

    #[test]
    fn agent_upgrade_badges_only_use_higher_controller_versions() {
        assert!(upgrade_available("0.20.1", "0.21.0"));
        assert!(!upgrade_available("0.21.0", "0.21.0"));
        assert!(!upgrade_available("0.22.0", "0.21.0"));
        assert!(!upgrade_available("not-a-version", "0.21.0"));
    }

    #[test]
    fn agent_results_must_name_an_authorized_target() {
        let allowed = vec!["nas".to_owned(), "linux-hosts".to_owned()];
        assert_eq!(
            resolve_agent_result_target(Some("linux-hosts".to_owned()), &allowed),
            Ok("linux-hosts".to_owned())
        );
        assert_eq!(
            resolve_agent_result_target(Some("other".to_owned()), &allowed),
            Err(Status::Forbidden)
        );
        assert_eq!(
            resolve_agent_result_target(None, &allowed),
            Err(Status::BadRequest)
        );
        assert_eq!(
            resolve_agent_result_target(None, &["nas".to_owned()]),
            Ok("nas".to_owned())
        );
    }

    fn agent_job_fields(expires_at: DateTime<Utc>, run_on: &str) -> HashMap<String, String> {
        let check = PinglowCheck {
            passive: false,
            script: None,
            script_ref: None,
            collector: None,
            interval: Some(60),
            check_name: "test-check".to_owned(),
            run_on: run_on.to_owned(),
            expires_at: Some(expires_at),
            group_id: None,
            group_name: None,
            secrets: None,
            telegram_channels: vec![],
            mute_notifications: None,
            mute_notifications_until: None,
            created_at: None,
            notification_policy: None,
        };
        HashMap::from([("payload".to_owned(), serde_json::to_string(&check).unwrap())])
    }

    #[test]
    fn expired_agent_jobs_are_not_returned_for_execution() {
        let fields = agent_job_fields(Utc::now() - chrono::Duration::seconds(1), "agent/nas");

        assert!(parse_agent_job("job-1", fields, "nas").unwrap().is_none());
    }

    #[test]
    fn unexpired_agent_jobs_are_returned_for_execution() {
        let fields = agent_job_fields(Utc::now() + chrono::Duration::seconds(60), "agent/nas");

        let job = parse_agent_job("job-1", fields, "nas").unwrap().unwrap();

        assert_eq!(job.id, "job-1");
        assert_eq!(job.target, "nas");
        assert_eq!(job.check.check_name, "test-check");
    }

    #[test]
    fn agent_job_target_must_match_stream_target() {
        let fields = agent_job_fields(Utc::now() + chrono::Duration::seconds(60), "agent/other");

        assert!(matches!(
            parse_agent_job("job-1", fields, "nas"),
            Err(Status::InternalServerError)
        ));
    }

    fn test_check(check_name: &str, group_id: Option<&str>) -> Arc<PinglowCheck> {
        Arc::new(PinglowCheck {
            passive: true,
            script: None,
            script_ref: None,
            collector: None,
            interval: None,
            check_name: check_name.to_owned(),
            run_on: "cluster".to_owned(),
            expires_at: None,
            group_id: group_id.map(str::to_owned),
            group_name: group_id.map(str::to_owned),
            secrets: None,
            telegram_channels: vec![],
            mute_notifications: None,
            mute_notifications_until: None,
            created_at: None,
            notification_policy: None,
        })
    }

    #[test]
    fn test_find_accessible_check_applies_group_scope() {
        let user = SessionUser {
            user: "viewer@example.com".to_owned(),
            role: pinglow_common::UserRole::Viewer,
            check_groups: CheckGroupAccess::Included(vec!["home".to_owned()]),
        };
        let checks = HashMap::from([
            (
                "home-check".to_owned(),
                test_check("home-check", Some("home")),
            ),
            (
                "service-check".to_owned(),
                test_check("service-check", Some("services")),
            ),
            (
                "ungrouped-check".to_owned(),
                test_check("ungrouped-check", None),
            ),
        ]);

        assert!(find_accessible_check(&user, &checks, "home-check").is_some());
        assert!(find_accessible_check(&user, &checks, "service-check").is_none());
        assert!(find_accessible_check(&user, &checks, "ungrouped-check").is_none());
        assert!(find_accessible_check(&user, &checks, "missing-check").is_none());
    }

    #[test]
    fn test_simple_check_dto_creation() {
        let check = PinglowCheck {
            passive: true,
            script: None,
            script_ref: None,
            collector: None,
            interval: Some(300),
            check_name: "test-check".to_string(),
            run_on: "cluster".to_owned(),
            expires_at: None,
            group_id: Some("home".to_string()),
            group_name: Some("Home".to_string()),
            secrets: None,
            telegram_channels: vec![],
            mute_notifications: None,
            mute_notifications_until: None,
            created_at: None,
            notification_policy: None,
        };

        let dto = SimpleCheckDto::from(&Arc::new(check));
        assert_eq!(dto.check_name, "test-check");
        assert!(dto.passive);
        assert_eq!(dto.interval, Some(300));
        assert_eq!(dto.group_id.as_deref(), Some("home"));
        assert_eq!(dto.group_name.as_deref(), Some("Home"));
    }

    #[test]
    fn test_simple_check_dto_non_passive() {
        let check = PinglowCheck {
            passive: false,
            script: None,
            script_ref: None,
            collector: None,
            interval: Some(60),
            check_name: "active-check".to_string(),
            run_on: "cluster".to_owned(),
            expires_at: None,
            group_id: None,
            group_name: None,
            secrets: None,
            telegram_channels: vec![],
            mute_notifications: None,
            mute_notifications_until: None,
            created_at: None,
            notification_policy: None,
        };

        let dto = SimpleCheckDto::from(&Arc::new(check));
        assert!(!dto.passive);
        assert_eq!(dto.interval, Some(60));
    }

    #[test]
    fn check_status_response_includes_execution_target() {
        let response = SimpleCheckResultDto {
            check_name: "group-check".to_owned(),
            passive: false,
            run_on: "agent/linux-hosts".to_owned(),
            output: "OK".to_owned(),
            status: CheckResultStatus::Ok,
            timestamp: None,
            notifications_muted: None,
            notifications_muted_until: None,
        };

        assert_eq!(
            serde_json::to_value(response).unwrap()["run_on"],
            "agent/linux-hosts"
        );
    }

    #[test]
    fn test_history_pagination_defaults_and_offset() {
        assert_eq!(validate_history_pagination(None, None).unwrap(), (1, 10, 0));
        assert_eq!(
            validate_history_pagination(Some(3), Some(25)).unwrap(),
            (3, 25, 50)
        );
    }

    #[test]
    fn test_history_pagination_rejects_zero_values_and_overflow() {
        assert_eq!(
            validate_history_pagination(Some(0), None).unwrap_err().0,
            Status::BadRequest
        );
        assert_eq!(
            validate_history_pagination(None, Some(0)).unwrap_err().0,
            Status::BadRequest
        );
        assert_eq!(
            validate_history_pagination(Some(u32::MAX), Some(u32::MAX))
                .unwrap_err()
                .0,
            Status::BadRequest
        );
        assert_eq!(
            validate_history_pagination(Some(50_000), Some(100_000))
                .unwrap()
                .2,
            4_999_900_000
        );
    }

    #[test]
    fn test_state_change_history_query_uses_status_transition_window() {
        assert!(STATE_CHANGE_HISTORY_CTE
            .contains("LEAD(status) OVER (ORDER BY timestamp DESC) AS older_status"));
        assert_eq!(
            STATE_CHANGE_FILTER,
            "older_status IS NULL OR status <> older_status"
        );
    }

    #[test]
    fn test_history_endpoint_openapi_documents_state_changes_filter() {
        let openapi = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let parameters = openapi["paths"]["/check-history/{target_check}"]["get"]["parameters"]
            .as_array()
            .unwrap();
        let state_changes = parameters
            .iter()
            .find(|parameter| parameter["name"] == "state_changes")
            .expect("state_changes query parameter should be documented");

        assert_eq!(state_changes["in"], "query");
        assert_eq!(state_changes["schema"]["type"], "boolean");
        assert!(state_changes["description"]
            .as_str()
            .unwrap()
            .contains("newest result in each consecutive run"));
    }

    #[test]
    fn test_check_result_status_ok() {
        assert_eq!(CheckResultStatus::Ok, CheckResultStatus::Ok);
        assert_ne!(CheckResultStatus::Ok, CheckResultStatus::Warning);
    }

    #[test]
    fn test_check_result_status_to_number() {
        assert_eq!(CheckResultStatus::Ok.to_number(), 0);
        assert_eq!(CheckResultStatus::Warning.to_number(), 1);
        assert_eq!(CheckResultStatus::Critical.to_number(), 2);
        assert_eq!(CheckResultStatus::CheckError.to_number(), 3);
        assert_eq!(CheckResultStatus::Pending.to_number(), 4);
    }

    #[test]
    fn test_check_result_status_from_i32() {
        assert_eq!(CheckResultStatus::from(0i32), CheckResultStatus::Ok);
        assert_eq!(CheckResultStatus::from(1i32), CheckResultStatus::Warning);
        assert_eq!(CheckResultStatus::from(2i32), CheckResultStatus::Critical);
        assert_eq!(CheckResultStatus::from(3i32), CheckResultStatus::CheckError);
        assert_eq!(CheckResultStatus::from(4i32), CheckResultStatus::Pending);
        assert_eq!(
            CheckResultStatus::from(99i32),
            CheckResultStatus::CheckError
        );
    }

    #[test]
    fn test_user_role_permissions() {
        use pinglow_common::UserRole;

        let viewer = UserRole::Viewer;
        let operator = UserRole::Operator;
        let admin = UserRole::Admin;

        assert_ne!(viewer, operator);
        assert_ne!(operator, admin);
        assert_ne!(viewer, admin);
    }

    #[tokio::test]
    async fn storing_an_agent_result_deletes_the_job_and_is_idempotent() {
        let Ok(url) = std::env::var("REDIS_TEST_URL") else {
            return;
        };
        let client = redis::Client::open(format!("{url}/2")).unwrap();
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let stream = "pinglow:checks:agent:result-test";
        redis::cmd("DEL")
            .arg(stream)
            .arg("pinglow:results")
            .query_async::<()>(&mut conn)
            .await
            .unwrap();
        redis::cmd("XGROUP")
            .arg(&["CREATE", stream, "agents", "0", "MKSTREAM"])
            .query_async::<()>(&mut conn)
            .await
            .unwrap();
        let id: String = redis::cmd("XADD")
            .arg(&[stream, "*", "payload", "{}"])
            .query_async(&mut conn)
            .await
            .unwrap();
        redis::cmd("DEL")
            .arg(super::agent_result_key(stream, &id))
            .query_async::<()>(&mut conn)
            .await
            .unwrap();
        redis::cmd("XREADGROUP")
            .arg(&["GROUP", "agents", "a", "STREAMS", stream, ">"])
            .query_async::<()>(&mut conn)
            .await
            .unwrap();

        let first = super::store_agent_result(&mut conn, stream, &id, "r".to_owned(), 100).await;
        let retry = super::store_agent_result(&mut conn, stream, &id, "r".to_owned(), 100).await;

        assert_eq!(first.unwrap(), 1);
        assert_eq!(retry.unwrap(), 0);
        let jobs: usize = redis::cmd("XLEN")
            .arg(stream)
            .query_async(&mut conn)
            .await
            .unwrap();
        let results: usize = redis::cmd("XLEN")
            .arg("pinglow:results")
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!((jobs, results), (0, 1));
    }
}

#[cfg(test)]
mod node_job_tests {
    use super::*;

    #[test]
    fn restricted_node_jobs_carry_no_script_or_secrets() {
        let check: PinglowCheck = serde_json::from_value(serde_json::json!({
            "passive": false,
            "check_name": "c",
            "script": { "language": "Bash", "content": "true" },
            "script_ref": "s",
            "collector": { "type": "memory", "warningPercent": 80.0, "criticalPercent": 90.0 },
            "secrets": { "TOKEN": "value" },
            "telegram_channels": []
        }))
        .unwrap();
        let redacted = |access| {
            let mut check = check.clone();
            redact_check(&mut check, access);
            check
        };
        assert!(redacted(auth::NodeAccess::Full).secrets.is_some());
        assert!(redacted(auth::NodeAccess::CollectorOnly).script.is_none());
        assert!(redacted(auth::NodeAccess::CollectorOnly)
            .script_ref
            .is_none());
        assert!(redacted(auth::NodeAccess::CollectorOnly).secrets.is_none());
        assert!(redacted(auth::NodeAccess::CollectorOnly)
            .collector
            .is_some());
        assert!(redacted(auth::NodeAccess::Denied).collector.is_none());
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A database client backed by a stub that only completes the handshake.
    async fn stub_db() -> Arc<tokio_postgres::Client> {
        let (client_side, mut server_side) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            let mut length = [0; 4];
            server_side.read_exact(&mut length).await.unwrap();

            let length = u32::from_be_bytes(length) as usize;

            let mut startup = vec![0; length - 4];
            server_side.read_exact(&mut startup).await.unwrap();
            // AuthenticationOk followed by ReadyForQuery
            server_side
                .write_all(b"R\x00\x00\x00\x08\x00\x00\x00\x00Z\x00\x00\x00\x05I")
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        let (client, _connection) = tokio_postgres::Config::new()
            .user("test")
            .connect_raw(client_side, tokio_postgres::NoTls)
            .await
            .unwrap();
        Arc::new(client)
    }

    #[tokio::test]
    async fn api_server_has_all_the_state_its_routes_need() {
        for (key, value) in [
            ("DB_USER", "test"),
            ("DB_USER_PASSWORD", "test"),
            ("REDIS_PASSWORD", "test"),
        ] {
            std::env::set_var(key, value);
        }
        let config = crate::config::get_config_from_env();
        let redis = redis::Client::open("redis://127.0.0.1:1").unwrap();
        let auth_state = auth::AuthState::for_tests(redis.clone());
        let gateway_state = AgentGatewayState {
            redis,
            next_target_index: Arc::new(AtomicUsize::new(0)),
            stream_max_len: 1,
        };
        let kube_client =
            kube::Client::try_from(kube::Config::new("http://127.0.0.1:1".parse().unwrap()))
                .unwrap();

        let rocket = build_rocket(
            config,
            Default::default(),
            stub_db().await,
            auth_state,
            gateway_state,
            kube_client,
        );

        if let Err(error) = rocket.ignite().await {
            panic!("the API server cannot start: {error:?}");
        }
    }
}
