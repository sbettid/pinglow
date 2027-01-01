use std::{fs, path::PathBuf, time::Duration};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use log::{error, info, warn};
use pinglow_common::{CheckResultStatus, PinglowCheck};
use pinglow_executor::{execute_check, initialize_check_workspaces, ExecutorConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AgentConfig {
    /// PEM certificate of a private CA, trusted in addition to the system store.
    #[serde(default)]
    extra_ca_cert_file: Option<PathBuf>,
    agent_id: String,
    controller_url: String,
    api_key_file: Option<PathBuf>,
    kube_token_file: Option<PathBuf>,
    node_name: Option<String>,
    #[serde(default)]
    allowed_checks: Vec<String>,
    checks_base_path: PathBuf,
    #[serde(default = "default_timeout")]
    execution_timeout_seconds: u64,
    #[serde(default = "default_drop_privileges")]
    drop_privileges: bool,
}

fn default_timeout() -> u64 {
    120
}

fn default_drop_privileges() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentJob {
    id: String,
    target: String,
    expires_at: DateTime<Utc>,
    check: PinglowCheck,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentEnrollment {
    api_key: String,
    allowed_checks: Vec<String>,
    #[serde(default)]
    collector_only_checks: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentResult {
    target: String,
    check_name: String,
    output: String,
    status: CheckResultStatus,
    timestamp: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentStatus {
    agent_id: String,
    version: String,
    container: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentUpdate {
    version: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let argument = std::env::args_os()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("Usage: pinglow-agent <config.yaml>"))?;
    if argument == "-v" || argument == "--version" {
        println!("pinglow-agent {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let config_path = PathBuf::from(argument);
    let config: AgentConfig = serde_yaml::from_slice(
        &fs::read(&config_path).with_context(|| format!("reading {}", config_path.display()))?,
    )
    .with_context(|| format!("parsing {}", config_path.display()))?;
    let mut config = config;
    if config.node_name.is_none() {
        config.node_name = std::env::var("PINGLOW_NODE_NAME").ok();
    }
    if config.controller_url.is_empty() {
        config.controller_url = std::env::var("PINGLOW_CONTROLLER_URL").unwrap_or_default();
    }
    if config.agent_id.is_empty() {
        config.agent_id = std::env::var("PINGLOW_NODE_NAME")
            .map(|name| name.replace('.', "-"))
            .unwrap_or_else(|_| "node-agent".to_string());
    }

    validate_config(&config)?;
    initialize_check_workspaces(
        &config.checks_base_path.to_string_lossy(),
        config.drop_privileges,
    )?;
    let client = build_client(config.extra_ca_cert_file.as_deref())?;
    let base_url = config.controller_url.trim_end_matches('/');
    let mut collector_only_checks = Vec::new();
    let (mut api_key, mut allowed_checks) = if let Some(token_file) = &config.kube_token_file {
        let node_name = config
            .node_name
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("nodeName is required for Kubernetes enrollment"))?;
        let enrollment = enroll(&client, base_url, token_file, node_name).await?;
        collector_only_checks = enrollment.collector_only_checks;
        (enrollment.api_key, enrollment.allowed_checks)
    } else {
        let api_key_file = config
            .api_key_file
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("apiKeyFile or kubeTokenFile is required"))?;
        let api_key = fs::read_to_string(api_key_file)
            .with_context(|| format!("reading {}", api_key_file.display()))?
            .trim()
            .to_owned();
        (api_key, config.allowed_checks.clone())
    };
    if api_key.is_empty() {
        bail!("Agent API key is empty");
    }

    info!("Starting Pinglow agent {}", config.agent_id);

    loop {
        let status = AgentStatus {
            agent_id: config.agent_id.clone(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            container: is_container_agent(),
        };
        if let Err(error) = report_status(&client, base_url, &api_key, &status).await {
            warn!("Could not report agent status: {error:#}");
        }
        match next_update(&client, base_url, &api_key).await {
            Ok(Some(update)) => {
                info!("Controller requested agent update to {}", update.version);
                perform_update(&update.version).await?;
            }
            Ok(None) => {}
            Err(error) => warn!("Could not check for agent updates: {error:#}"),
        }
        let response = client
            .post(format!("{base_url}/agent/jobs/next"))
            .header("x-api-key", &api_key)
            .send()
            .await;

        let response = match response {
            Ok(response) if response.status() == reqwest::StatusCode::NO_CONTENT => {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Ok(response) if response.status() == reqwest::StatusCode::UNAUTHORIZED => {
                let (Some(token_file), Some(node_name)) =
                    (&config.kube_token_file, &config.node_name)
                else {
                    bail!("Agent credentials were rejected by the controller")
                };
                // Node keys are rotated, so fetch the current one.
                match enroll(&client, base_url, token_file, node_name).await {
                    Ok(enrollment) => {
                        api_key = enrollment.api_key;
                        allowed_checks = enrollment.allowed_checks;
                        collector_only_checks = enrollment.collector_only_checks;
                    }
                    Err(error) => warn!("Could not renew agent credentials: {error:#}"),
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                warn!("Agent poll failed with HTTP {}", response.status());
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Err(error) => {
                warn!("Cannot reach controller: {error}");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };

        let job: AgentJob = match response.json().await {
            Ok(job) => job,
            Err(error) => {
                error!("Controller returned an invalid job: {error}");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let check_name = job.check.check_name.clone();
        let target = job.target.clone();

        if !allowed_checks.contains(&check_name) {
            if let (Some(token_file), Some(node_name)) =
                (&config.kube_token_file, &config.node_name)
            {
                match enroll(&client, base_url, token_file, node_name).await {
                    Ok(enrollment) => {
                        api_key = enrollment.api_key;
                        allowed_checks = enrollment.allowed_checks;
                        collector_only_checks = enrollment.collector_only_checks;
                    }
                    Err(error) => warn!("Could not refresh allowed checks: {error}"),
                }
            }
        }

        let result = if job.expires_at <= Utc::now() {
            AgentResult {
                target: target.clone(),
                check_name,
                output: "Job expired before execution".to_owned(),
                status: CheckResultStatus::CheckError,
                timestamp: Utc::now(),
            }
        } else if job.check.run_on != format!("agent/{target}") {
            AgentResult {
                target: target.clone(),
                check_name,
                output: "Job target does not match its queued Check".to_owned(),
                status: CheckResultStatus::CheckError,
                timestamp: Utc::now(),
            }
        } else if !allowed_checks.iter().any(|name| name == &check_name) {
            AgentResult {
                target: target.clone(),
                check_name,
                output: "Check is not present in the local agent allowlist".to_owned(),
                status: CheckResultStatus::CheckError,
                timestamp: Utc::now(),
            }
        } else if job.check.script.is_some() && collector_only_checks.contains(&check_name) {
            AgentResult {
                target: target.clone(),
                check_name,
                output: "This node check may only use a built-in collector".to_owned(),
                status: CheckResultStatus::CheckError,
                timestamp: Utc::now(),
            }
        } else {
            let result = execute_check(
                job.check,
                &ExecutorConfig {
                    base_path: config.checks_base_path.to_string_lossy().into_owned(),
                    drop_privileges: config.drop_privileges,
                    timeout: Duration::from_secs(config.execution_timeout_seconds),
                },
            )
            .await;
            AgentResult {
                target,
                check_name: result.check_name,
                output: result.output,
                status: result.status,
                timestamp: result.timestamp.unwrap_or_else(Utc::now),
            }
        };

        let submit_url = format!("{base_url}/agent/jobs/{}/result", job.id);
        let mut submitted = submit_result(&client, &submit_url, &api_key, &result).await;
        if submitted.is_err() {
            if let (Some(token_file), Some(node_name)) =
                (&config.kube_token_file, &config.node_name)
            {
                if let Ok(enrollment) = enroll(&client, base_url, token_file, node_name).await {
                    if enrollment.api_key != api_key {
                        api_key = enrollment.api_key;
                        allowed_checks = enrollment.allowed_checks;
                        collector_only_checks = enrollment.collector_only_checks;
                        submitted = submit_result(&client, &submit_url, &api_key, &result).await;
                    }
                }
            }
        }
        if let Err(error) = submitted {
            warn!("Could not submit result for job {}: {error}", job.id);
        }
    }
}

fn is_container_agent() -> bool {
    std::env::var("PINGLOW_AGENT_CONTAINER")
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

async fn report_status(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    status: &AgentStatus,
) -> Result<()> {
    let response = client
        .post(format!("{base_url}/agent/status"))
        .header("x-api-key", api_key)
        .json(status)
        .send()
        .await?;
    if !response.status().is_success() {
        bail!("HTTP {}", response.status());
    }
    Ok(())
}

async fn next_update(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
) -> Result<Option<AgentUpdate>> {
    let response = client
        .get(format!("{base_url}/agent/update"))
        .header("x-api-key", api_key)
        .send()
        .await?;
    if response.status() == reqwest::StatusCode::NO_CONTENT {
        return Ok(None);
    }
    if !response.status().is_success() {
        bail!("HTTP {}", response.status());
    }
    Ok(Some(response.json().await?))
}

async fn perform_update(version: &str) -> Result<()> {
    if version.is_empty()
        || version.len() > 64
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        bail!("invalid target agent version");
    }
    let current = env!("CARGO_PKG_VERSION");
    if version.trim_start_matches('v') == current {
        info!("Agent is already at requested version {version}");
        return Ok(());
    }
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => bail!("unsupported architecture {}", std::env::consts::ARCH),
    };
    let release_url = format!("https://github.com/sbettid/pinglow/releases/download/{version}");
    let archive_name = format!("pinglow-agent-{version}-linux-{arch}.tar.gz");
    let checksums = reqwest::get(format!("{release_url}/SHA256SUMS"))
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let archive = reqwest::get(format!("{release_url}/{archive_name}"))
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let expected = checksums
        .split(|byte| *byte == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let hash = parts.next()?;
            let name = parts.next()?.trim_start_matches('*');
            (name == archive_name).then_some(hash)
        })
        .ok_or_else(|| anyhow::anyhow!("release checksum is missing"))?;
    let actual = format!("{:x}", Sha256::digest(&archive));
    if actual != expected {
        bail!("release checksum mismatch");
    }

    let temp_dir = std::env::temp_dir().join(format!(
        "pinglow-agent-update-{}-{}",
        std::process::id(),
        Utc::now().timestamp_millis()
    ));
    fs::create_dir_all(&temp_dir)?;
    let archive_path = temp_dir.join(&archive_name);
    fs::write(&archive_path, archive)?;
    let status = tokio::process::Command::new("sudo")
        .args(["-n", "/usr/local/bin/pinglow-agent-update"])
        .arg(&archive_path)
        .status()
        .await;
    let _ = fs::remove_dir_all(&temp_dir);
    match status {
        Ok(status) if status.success() => bail!("agent update helper exited successfully"),
        Ok(status) => bail!("agent update helper failed with {status}"),
        Err(error) => Err(error).context("running agent update helper"),
    }
}

async fn submit_result(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    result: &AgentResult,
) -> Result<()> {
    loop {
        match client
            .post(url)
            .header("x-api-key", api_key)
            .json(result)
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(response)
                if matches!(
                    response.status(),
                    reqwest::StatusCode::UNAUTHORIZED
                        | reqwest::StatusCode::FORBIDDEN
                        | reqwest::StatusCode::BAD_REQUEST
                        | reqwest::StatusCode::NOT_FOUND
                ) =>
            {
                bail!("Controller rejected result with HTTP {}", response.status())
            }
            Ok(response) => warn!("Result submission returned HTTP {}", response.status()),
            Err(error) => warn!("Result submission failed: {error}"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

fn validate_config(config: &AgentConfig) -> Result<()> {
    if config.agent_id.is_empty()
        || !config
            .agent_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        bail!("agentId must contain only ASCII letters, digits, or hyphens");
    }
    if config.kube_token_file.is_none()
        && config.api_key_file.is_some()
        && config.allowed_checks.is_empty()
    {
        bail!("allowedChecks must contain at least one check name");
    }
    if config.execution_timeout_seconds == 0 || config.execution_timeout_seconds > 3600 {
        bail!("executionTimeoutSeconds must be between 1 and 3600");
    }
    let url = reqwest::Url::parse(&config.controller_url)?;
    let is_loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let allow_insecure_http = std::env::var("PINGLOW_ALLOW_INSECURE_HTTP")
        .map(|value| value.eq_ignore_ascii_case("true") || value == "1")
        .unwrap_or(false);
    if url.scheme() != "https" && !(url.scheme() == "http" && (is_loopback || allow_insecure_http))
    {
        bail!("controllerUrl must use HTTPS except for localhost development");
    }
    if !config.drop_privileges && !is_loopback {
        bail!("dropPrivileges may only be disabled for a localhost development controller");
    }
    Ok(())
}

fn build_client(extra_ca_cert_file: Option<&std::path::Path>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(45));
    if let Some(path) = extra_ca_cert_file {
        let pem = fs::read(path)
            .with_context(|| format!("reading extraCaCertFile {}", path.display()))?;
        let certificates = reqwest::Certificate::from_pem_bundle(&pem)
            .with_context(|| format!("parsing extraCaCertFile {}", path.display()))?;
        if certificates.is_empty() {
            bail!("extraCaCertFile {} contains no certificate", path.display());
        }
        builder = builder.tls_certs_merge(certificates);
    }
    Ok(builder.build()?)
}

async fn enroll(
    client: &reqwest::Client,
    base_url: &str,
    token_file: &std::path::Path,
    node_name: &str,
) -> Result<AgentEnrollment> {
    // Read the token each time, because Kubernetes rotates it.
    let token = fs::read_to_string(token_file)
        .with_context(|| format!("reading {}", token_file.display()))?;
    let enrollment = client
        .post(format!("{base_url}/agent/enroll"))
        .json(&serde_json::json!({ "token": token.trim(), "nodeName": node_name }))
        .send()
        .await
        .context("Kubernetes agent enrollment request failed")?
        .error_for_status()
        .context("Kubernetes agent enrollment failed")?
        .json()
        .await?;
    Ok(enrollment)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(controller_url: &str, drop_privileges: bool) -> AgentConfig {
        AgentConfig {
            extra_ca_cert_file: None,
            agent_id: "nas".to_owned(),
            controller_url: controller_url.to_owned(),
            api_key_file: Some("/tmp/api-key".into()),
            kube_token_file: None,
            node_name: None,
            allowed_checks: vec!["disk".to_owned()],
            checks_base_path: "/tmp/checks".into(),
            execution_timeout_seconds: 120,
            drop_privileges,
        }
    }

    #[test]
    fn local_development_may_disable_privilege_drop() {
        assert!(validate_config(&config("http://127.0.0.1:8000", false)).is_ok());
        assert!(validate_config(&config("https://controller.example", false)).is_err());
    }

    #[test]
    fn remote_agents_require_https_and_privilege_drop() {
        assert!(validate_config(&config("https://controller.example", true)).is_ok());
        assert!(validate_config(&config("http://controller.example", true)).is_err());
    }

    #[test]
    fn parses_targeted_gateway_job_wire_format() {
        let job: AgentJob = serde_json::from_value(serde_json::json!({
            "id": "1-0",
            "target": "linux-hosts",
            "expiresAt": "2026-11-15T17:00:00Z",
            "check": {
                "passive": false,
                "script": null,
                "collector": {
                    "type": "memory",
                    "warningPercent": 80.0,
                    "criticalPercent": 90.0
                },
                "interval": 60,
                "check_name": "host-memory",
                "run_on": "agent/linux-hosts",
                "expires_at": "2026-11-15T17:00:00Z",
                "group_id": null,
                "group_name": null,
                "secrets": null,
                "telegram_channels": [],
                "mute_notifications": null,
                "mute_notifications_until": null
            }
        }))
        .unwrap();

        assert_eq!(job.target, "linux-hosts");
        assert_eq!(job.check.run_on, "agent/linux-hosts");
    }
}
