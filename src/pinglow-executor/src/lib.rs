use std::{
    collections::BTreeMap,
    ffi::{CString, OsString},
    fs,
    net::{IpAddr, ToSocketAddrs},
    os::fd::AsRawFd,
    path::Path,
    process::Stdio,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use ipnet::IpNet;
use nix::sys::{
    socket::{
        bind, recvfrom, sendto, setsockopt, sockopt::ReceiveTimeout, AddressFamily, MsgFlags,
        SockFlag, SockProtocol, SockType, SockaddrIn,
    },
    time::TimeVal,
};
use pinglow_common::{BuiltinCollector, CheckResult, CheckResultStatus, PinglowCheck};
use sha2::{Digest, Sha256};
use tokio::{process::Command, time::timeout};

mod sandbox;

use sandbox::{
    check_command, prepare_check_sandbox, write_check_script, write_python_requirements_hash,
};
pub use sandbox::{initialize_check_workspaces, run_sandbox_launcher, CHECK_USER_NAME};

#[derive(Clone, Debug)]
pub struct ExecutorConfig {
    pub base_path: String,
    pub drop_privileges: bool,
    pub timeout: Duration,
}

pub async fn execute_check(check: PinglowCheck, config: &ExecutorConfig) -> CheckResult {
    let check_name = check.check_name.clone();
    let mute_notifications = check.mute_notifications;
    let mute_notifications_until = check.mute_notifications_until;
    let telegram_channels = check.telegram_channels.clone();
    let notification_policy = check.notification_policy.clone();

    let execution = timeout(config.timeout, async {
        match (check.script, check.collector) {
            (Some(script), None) => {
                execute_script(&check_name, script, check.secrets, config).await
            }
            (None, Some(collector)) => execute_collector(collector).await,
            (None, None) if check.script_ref.is_some() => bail!(
                "Script '{}' is not available",
                check.script_ref.unwrap_or_default()
            ),
            _ => bail!("A check must contain exactly one script or built-in collector"),
        }
    })
    .await;

    let (output, status) = match execution {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => (error.to_string(), CheckResultStatus::CheckError),
        Err(_) => (
            format!(
                "Check exceeded its {} second execution timeout",
                config.timeout.as_secs()
            ),
            CheckResultStatus::CheckError,
        ),
    };

    CheckResult {
        check_name,
        output,
        status,
        timestamp: Some(Utc::now()),
        telegram_channels: telegram_channels.into(),
        mute_notifications,
        mute_notifications_until,
        notification_policy,
    }
}

async fn execute_script(
    check_name: &str,
    script: pinglow_common::ScriptSpec,
    secrets: Option<std::collections::HashMap<String, String>>,
    config: &ExecutorConfig,
) -> Result<(String, CheckResultStatus)> {
    let sandbox = prepare_check_sandbox(&config.base_path, check_name, config.drop_privileges)?;
    let script_path = write_check_script(&sandbox, &script.content)?;
    let venv_path = sandbox.work_dir.join("venv");
    let python_requirements = script.python_requirements.unwrap_or_default();
    let requirements_hash =
        python_requirements_hash(&python_requirements).context("hashing Python requirements")?;
    let requirements_marker = sandbox.check_dir.join(".pinglow-python-requirements-hash");
    let previous_requirements_hash = fs::read_to_string(&requirements_marker).ok();
    let venv_exists = venv_path.join("bin/python").is_file();

    if !venv_exists {
        let command = check_command(
            &sandbox,
            "python3",
            python_venv_args(&venv_path, &python_requirements),
        )?;
        ensure_success(command, "creating Python virtual environment").await?;
    } else if previous_requirements_hash.as_deref() != Some(requirements_hash.as_str()) {
        let has_pip = venv_path.join("bin/pip").is_file();
        // Recreate only to remove pip when it is no longer needed, or to add it.
        if (python_requirements.is_empty() && has_pip)
            || (!python_requirements.is_empty() && !has_pip)
        {
            let command = check_command(
                &sandbox,
                "python3",
                python_venv_clear_args(&venv_path, &python_requirements),
            )?;
            ensure_success(command, "creating Python virtual environment").await?;
        }
    }

    if !python_requirements.is_empty()
        && (!venv_exists
            || previous_requirements_hash.as_deref() != Some(requirements_hash.as_str()))
    {
        let mut args = vec![std::ffi::OsString::from("install")];
        args.extend(
            python_requirements
                .into_iter()
                .map(std::ffi::OsString::from),
        );
        let command = check_command(&sandbox, venv_path.join("bin/pip").as_os_str(), args)?;
        ensure_success(command, "installing Python requirements").await?;
    }
    write_python_requirements_hash(&sandbox, &requirements_hash)?;

    let mut command = check_command(
        &sandbox,
        venv_path.join("bin/python").as_os_str(),
        vec![script_path.into_os_string()],
    )?;
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(secrets) = secrets {
        command.envs(secrets);
    }
    let output = command
        .output()
        .await
        .context("running Python check script")?;
    let status = output
        .status
        .code()
        .map(CheckResultStatus::from)
        .unwrap_or(CheckResultStatus::CheckError);

    let stdout = String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned();
    if !output.status.success() && stdout.is_empty() {
        bail!(
            "Python check exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok((stdout, status))
}

fn python_venv_args(venv_path: &Path, python_requirements: &[String]) -> Vec<OsString> {
    let mut args = vec![OsString::from("-m"), OsString::from("venv")];
    if python_requirements.is_empty() {
        args.push(OsString::from("--without-pip"));
    }
    args.push(venv_path.as_os_str().to_owned());
    args
}

fn python_requirements_hash(python_requirements: &[String]) -> serde_json::Result<String> {
    let requirements_json = serde_json::to_string(python_requirements)?;
    Ok(Sha256::digest(requirements_json.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>())
}

fn python_venv_clear_args(venv_path: &Path, python_requirements: &[String]) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("-m"),
        OsString::from("venv"),
        OsString::from("--clear"),
    ];
    if python_requirements.is_empty() {
        args.push(OsString::from("--without-pip"));
    }
    args.push(venv_path.as_os_str().to_owned());
    args
}

async fn ensure_success(mut command: Command, action: &str) -> Result<()> {
    let output = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .with_context(|| action.to_string())?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "Error {action} (status: {}): {}{}",
            output.status,
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(())
}

async fn execute_collector(collector: BuiltinCollector) -> Result<(String, CheckResultStatus)> {
    match collector {
        BuiltinCollector::Ping {
            host,
            count,
            timeout_seconds,
        } => {
            validate_ping_host(&host)?;
            if count == 0 {
                bail!("Ping count must be greater than zero");
            }
            if timeout_seconds == 0 {
                bail!("Ping timeout must be greater than zero");
            }
            let ping_result = execute_icmp_ping(&host, count.into(), timeout_seconds.into())?;
            if ping_result.received > 0 {
                let average_rtt_ms = ping_result.average_rtt_ms;
                let packet_loss_pct = ping_result.packet_loss_pct;
                let mut metrics = Vec::new();
                let mut summary = format!("Ping {host}: reachable");
                if let Some(rtt) = average_rtt_ms {
                    summary.push_str(&format!(", average RTT {:.3} ms", rtt));
                    metrics.push(format!("ping_rtt_avg_ms={rtt:.3}"));
                }
                if let Some(loss) = packet_loss_pct {
                    summary.push_str(&format!(", {:.1}% packet loss", loss));
                    metrics.push(format!("ping_packet_loss_pct={loss:.1}"));
                }
                let output = if metrics.is_empty() {
                    summary
                } else {
                    format!("{}|{}", summary, metrics.join(","))
                };
                Ok((output, CheckResultStatus::Ok))
            } else {
                Ok((
                    format!("Ping {host}: unreachable"),
                    CheckResultStatus::Critical,
                ))
            }
        }

        BuiltinCollector::Http {
            url,
            expected_status,
            body_contains,
            json_path,
            json_expected,
            max_response_bytes,
            blocked_cidrs,
        } => {
            if max_response_bytes == 0 {
                bail!("HTTP maxResponseBytes must be greater than zero");
            }
            let blocked_cidrs = parse_blocked_cidrs(&blocked_cidrs)?;
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .context("Could not create HTTP client")?;
            let current =
                reqwest::Url::parse(&url).with_context(|| format!("Invalid HTTP URL {url}"))?;
            validate_http_url(&current)?;

            let (status, body) =
                execute_http_request(&client, &current, &blocked_cidrs, max_response_bytes).await?;
            if status.as_u16() != expected_status {
                return Ok((
                    format!(
                        "HTTP {url}: status {} (expected {expected_status})",
                        status.as_u16()
                    ),
                    CheckResultStatus::Critical,
                ));
            }
            if let Some(expected) = body_contains {
                if !body.contains(&expected) {
                    return Ok((
                        format!("HTTP {url}: response body did not contain '{expected}'"),
                        CheckResultStatus::Critical,
                    ));
                }
            }
            if let (Some(path), Some(expected)) = (json_path.as_deref(), json_expected.as_deref()) {
                let json: serde_json::Value =
                    serde_json::from_str(&body).context("HTTP response body is not valid JSON")?;
                let actual = json_path_value(&json, path)
                    .ok_or_else(|| anyhow!("JSON path '{path}' was not found"))?;
                let expected: serde_json::Value = serde_json::from_str(expected)
                    .unwrap_or_else(|_| serde_json::Value::String(expected.to_owned()));
                if actual != &expected {
                    return Ok((
                        format!("HTTP {url}: JSON path '{path}' did not match expected value"),
                        CheckResultStatus::Critical,
                    ));
                }
            } else if json_path.is_some() || json_expected.is_some() {
                bail!("HTTP JSON checks require both jsonPath and jsonExpected");
            }
            Ok((
                format!("HTTP {url}: status {}, body checks passed", status.as_u16()),
                CheckResultStatus::Ok,
            ))
        }
        BuiltinCollector::Disk {
            paths,
            exclude_mount_points,
            exclude_filesystem_types,
            warning_percent,
            critical_percent,
        } => {
            validate_thresholds(warning_percent, critical_percent)?;
            if paths.is_empty() {
                bail!("Disk collector requires at least one path");
            }
            if paths.iter().any(|path| !path.starts_with('/')) {
                bail!("Disk collector paths must be absolute");
            }
            let host_root = std::env::var("PINGLOW_HOST_ROOT").unwrap_or_default();
            let mounts = node_mounts(read_mounts()?, &host_root);
            let mut seen = std::collections::HashSet::new();
            let mut metrics = Vec::new();
            let mut summaries = Vec::new();
            let mut status = CheckResultStatus::Ok;

            for path in paths {
                let mount = mounts
                    .iter()
                    .filter(|mount| path_matches_mount(&path, &mount.mount_point))
                    .max_by_key(|mount| mount.mount_point.len())
                    .ok_or_else(|| anyhow!("No mounted filesystem contains '{path}'"))?;
                if exclude_mount_points
                    .iter()
                    .any(|excluded| excluded == &mount.mount_point)
                    || exclude_filesystem_types
                        .iter()
                        .any(|excluded| excluded == &mount.filesystem_type)
                    || !seen.insert(mount.mount_point.clone())
                {
                    continue;
                }

                let (used_percent, free_gib) = disk_usage(&path)?;
                status = worst_status(
                    status,
                    threshold_status(used_percent, warning_percent, critical_percent),
                );
                let label = metric_label(&mount.mount_point);
                summaries.push(format!(
                    "{}: {:.1}% used, {:.1} GiB free",
                    mount.mount_point, used_percent, free_gib
                ));
                metrics.push(format!("disk_{label}_used_pct={used_percent:.1}"));
                metrics.push(format!("disk_{label}_free_gib={free_gib:.1}"));
            }

            if summaries.is_empty() {
                bail!("Disk collector found no filesystems after exclusions");
            }
            Ok((
                format!("Disk {}|{}", summaries.join("; "), metrics.join(",")),
                status,
            ))
        }
        BuiltinCollector::Memory {
            warning_percent,
            critical_percent,
        } => {
            validate_thresholds(warning_percent, critical_percent)?;
            let (used_percent, available_gib) = memory_usage()?;
            let status = threshold_status(used_percent, warning_percent, critical_percent);
            Ok((
                format!(
                    "Memory: {used_percent:.1}% used, {available_gib:.1} GiB available|memory_used_pct={used_percent:.1},memory_available_gib={available_gib:.1}"
                ),
                status,
            ))
        }
        BuiltinCollector::Load {
            period_minutes,
            warning_load,
            critical_load,
        } => {
            validate_load_thresholds(warning_load, critical_load)?;
            let averages = read_load_averages()?;
            let (metric_name, threshold_value) = load_average_for_period(averages, period_minutes)?;
            let status = threshold_status(threshold_value, warning_load, critical_load);
            Ok((
                format!(
                    "Load average ({period_minutes} min): {threshold_value:.2}|{metric_name}={threshold_value:.2}"
                ),
                status,
            ))
        }
    }
}

fn json_path_value<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut current = value;
    let mut key = String::new();

    for character in path.chars() {
        match character {
            '.' => {
                if !key.is_empty() {
                    current = current.get(&key)?;
                    key.clear();
                }
            }
            '[' => {
                if !key.is_empty() {
                    current = current.get(&key)?;
                    key.clear();
                }
            }
            ']' => {
                if !key.is_empty() {
                    let array_index: usize = key.parse().ok()?;
                    current = current.get(array_index)?;
                    key.clear();
                }
            }
            _ => key.push(character),
        }
    }
    if !key.is_empty() {
        current = current.get(&key)?;
    }
    Some(current)
}

fn validate_ping_host(host: &str) -> Result<()> {
    if host.trim().is_empty() || host.starts_with('-') || host.chars().any(char::is_whitespace) {
        bail!("Ping host must be non-empty, not start with '-', and contain no whitespace");
    }
    Ok(())
}

struct IcmpPingResult {
    received: usize,
    average_rtt_ms: Option<f64>,
    packet_loss_pct: Option<f64>,
}

static ICMP_IDENTIFIER_OFFSET: AtomicU32 = AtomicU32::new(0);
static ICMP_PAYLOAD_NONCE: AtomicU64 = AtomicU64::new(0);

const ICMP_IDENTIFIER_MIN: u32 = 1024;
const ICMP_IDENTIFIER_RANGE: u32 = 64_511;
const ICMP_BIND_ATTEMPTS: u32 = 128;

fn execute_icmp_ping(host: &str, count: u32, timeout_seconds: u32) -> Result<IcmpPingResult> {
    let address = (host, 0)
        .to_socket_addrs()
        .context("Ping host could not be resolved")?
        .find_map(|address| match address.ip() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
        .ok_or_else(|| anyhow!("Ping host did not resolve to an IPv4 address"))?;

    let process_identifier = std::process::id();
    let mut allocation = None;
    for _ in 0..ICMP_BIND_ATTEMPTS {
        let socket = nix::sys::socket::socket(
            AddressFamily::Inet,
            SockType::Datagram,
            SockFlag::empty(),
            SockProtocol::Icmp,
        )
        .context("Unable to create ICMP datagram socket")?;
        let offset = ICMP_IDENTIFIER_OFFSET.fetch_add(1, Ordering::Relaxed);
        let identifier =
            (ICMP_IDENTIFIER_MIN + ((process_identifier ^ offset) % ICMP_IDENTIFIER_RANGE)) as u16;
        match bind(socket.as_raw_fd(), &SockaddrIn::new(0, 0, 0, 0, identifier)) {
            Ok(_) => {
                allocation = Some((socket, identifier));
                break;
            }
            Err(nix::errno::Errno::EADDRINUSE) => {}
            Err(error) => return Err(anyhow!("Unable to bind ICMP socket: {error}")),
        }
    }
    let (socket, identifier) = allocation
        .ok_or_else(|| anyhow!("Unable to allocate an available ICMP socket identifier"))?;
    setsockopt(
        &socket,
        ReceiveTimeout,
        &TimeVal::new(timeout_seconds.into(), 0),
    )
    .context("Unable to set ICMP socket timeout")?;
    let mut rtts = Vec::with_capacity(count as usize);
    for sequence in 1..=count {
        let mut packet = vec![0_u8; 64];
        packet[0] = 8;
        packet[1] = 0;
        packet[4..6].copy_from_slice(&identifier.to_be_bytes());
        packet[6..8].copy_from_slice(&(sequence as u16).to_be_bytes());
        packet[8..16].copy_from_slice(
            &ICMP_PAYLOAD_NONCE
                .fetch_add(1, Ordering::Relaxed)
                .to_be_bytes(),
        );
        let checksum = icmp_checksum(&packet);
        packet[2..4].copy_from_slice(&checksum.to_be_bytes());

        let octets = address.octets();
        let destination = SockaddrIn::new(octets[0], octets[1], octets[2], octets[3], 0);
        let sent_at = Instant::now();
        let send_result = sendto(socket.as_raw_fd(), &packet, &destination, MsgFlags::empty());
        if let Err(error) = send_result {
            if error == nix::errno::Errno::EINTR {
                continue;
            }
            return Err(anyhow!("Unable to send ICMP request: {error}"));
        }

        let mut response = [0_u8; 128];
        let receive_result = match recvfrom::<SockaddrIn>(socket.as_raw_fd(), &mut response) {
            Ok(result) => result,
            Err(_) => continue,
        };
        let receive_result = receive_result.0;
        if receive_result >= 8
            && response[0] == 0
            && response[1] == 0
            && u16::from_be_bytes([response[4], response[5]]) == identifier
            && u16::from_be_bytes([response[6], response[7]]) == sequence as u16
            && packet
                .get(8..16)
                .is_some_and(|payload| response.get(8..16) == Some(payload))
        {
            rtts.push(sent_at.elapsed().as_secs_f64() * 1000.0);
        }
    }

    let received = rtts.len();
    let average_rtt_ms = if received == 0 {
        None
    } else {
        Some(rtts.iter().sum::<f64>() / received as f64)
    };
    let packet_loss_pct = Some((count as f64 - received as f64) * 100.0 / count as f64);
    Ok(IcmpPingResult {
        received,
        average_rtt_ms,
        packet_loss_pct,
    })
}

fn icmp_checksum(packet: &[u8]) -> u16 {
    let mut sum = 0_u32;
    let chunks = packet.as_chunks::<2>();
    for chunk in &mut chunks.0.iter() {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let [last] = chunks.1 {
        sum += (*last as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

const HTTP_MAX_REDIRECTS: usize = 3;

fn validate_http_url(url: &reqwest::Url) -> Result<()> {
    if !matches!(url.scheme(), "http" | "https") {
        bail!("HTTP collector only supports http and https URLs");
    }
    if url.username() != "" || url.password().is_some() {
        bail!("HTTP collector URLs must not contain credentials");
    }
    if url.host_str().is_none() {
        bail!("HTTP collector URL must contain a host");
    }
    Ok(())
}

fn parse_blocked_cidrs(cidrs: &[String]) -> Result<Vec<IpNet>> {
    cidrs
        .iter()
        .map(|cidr| cidr.parse().context("Invalid blocked CIDR"))
        .collect()
}

async fn check_http_destination(url: &reqwest::Url, blocked_cidrs: &[IpNet]) -> Result<()> {
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("HTTP collector URL must contain a host"))?;
    let port = url.port_or_known_default().unwrap_or(80);
    let addresses = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("Could not resolve HTTP host {host}"))?;
    for address in addresses {
        if blocked_cidrs
            .iter()
            .any(|network| network.contains(&address.ip()))
        {
            bail!(
                "HTTP destination {} resolves to blocked address {}",
                host,
                address.ip()
            );
        }
    }
    Ok(())
}

async fn execute_http_request(
    client: &reqwest::Client,
    initial_url: &reqwest::Url,
    blocked_cidrs: &[IpNet],
    max_response_bytes: usize,
) -> Result<(reqwest::StatusCode, String)> {
    let mut current = initial_url.clone();
    for redirect_count in 0..=HTTP_MAX_REDIRECTS {
        validate_http_url(&current)?;
        check_http_destination(&current, blocked_cidrs).await?;
        let response = client
            .get(current.clone())
            .send()
            .await
            .with_context(|| format!("HTTP request failed for {current}"))?;
        let status = response.status();
        if status.is_redirection() {
            if redirect_count == HTTP_MAX_REDIRECTS {
                bail!("HTTP request exceeded {} redirects", HTTP_MAX_REDIRECTS);
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    anyhow!("HTTP redirect response did not contain a valid Location header")
                })?;
            current = current
                .join(location)
                .with_context(|| format!("Invalid HTTP redirect location {location}"))?;
            continue;
        }

        if let Some(content_length) = response.content_length() {
            if content_length > max_response_bytes as u64 {
                bail!(
                    "HTTP response exceeded configured {} byte limit",
                    max_response_bytes
                );
            }
        }
        let mut body = Vec::new();
        let mut response = response;
        while let Some(chunk) = response
            .chunk()
            .await
            .context("Could not read HTTP response body")?
        {
            if body.len().saturating_add(chunk.len()) > max_response_bytes {
                bail!(
                    "HTTP response exceeded configured {} byte limit",
                    max_response_bytes
                );
            }
            body.extend_from_slice(&chunk);
        }
        return Ok((
            status,
            String::from_utf8(body).context("HTTP response body is not valid UTF-8")?,
        ));
    }
    unreachable!("redirect loop always returns or errors")
}

fn validate_load_thresholds(warning: f64, critical: f64) -> Result<()> {
    if !warning.is_finite() || !critical.is_finite() || warning < 0.0 || warning > critical {
        bail!("Load thresholds must satisfy 0 <= warningLoad <= criticalLoad");
    }
    Ok(())
}

fn validate_thresholds(warning: f64, critical: f64) -> Result<()> {
    if !warning.is_finite()
        || !critical.is_finite()
        || warning < 0.0
        || critical > 100.0
        || warning > critical
    {
        bail!("Thresholds must satisfy 0 <= warningPercent <= criticalPercent <= 100");
    }
    Ok(())
}

fn threshold_status(value: f64, warning: f64, critical: f64) -> CheckResultStatus {
    if value >= critical {
        CheckResultStatus::Critical
    } else if value >= warning {
        CheckResultStatus::Warning
    } else {
        CheckResultStatus::Ok
    }
}

fn worst_status(current: CheckResultStatus, next: CheckResultStatus) -> CheckResultStatus {
    match (current, next) {
        (CheckResultStatus::Critical, _) | (_, CheckResultStatus::Critical) => {
            CheckResultStatus::Critical
        }
        (CheckResultStatus::Warning, _) | (_, CheckResultStatus::Warning) => {
            CheckResultStatus::Warning
        }
        _ => CheckResultStatus::Ok,
    }
}

fn memory_usage() -> Result<(f64, f64)> {
    let contents = fs::read_to_string("/proc/meminfo").context("reading /proc/meminfo")?;
    let values: BTreeMap<_, _> = contents
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let value = value.split_whitespace().next()?.parse::<u64>().ok()?;
            Some((key, value))
        })
        .collect();
    let total = *values
        .get("MemTotal")
        .ok_or_else(|| anyhow!("MemTotal missing from /proc/meminfo"))?;
    let available = *values
        .get("MemAvailable")
        .ok_or_else(|| anyhow!("MemAvailable missing from /proc/meminfo"))?;
    if total == 0 {
        bail!("MemTotal is zero");
    }
    let used_percent = 100.0 * total.saturating_sub(available) as f64 / total as f64;
    Ok((used_percent, available as f64 / 1024.0 / 1024.0))
}

fn read_load_averages() -> Result<[f64; 3]> {
    let contents = fs::read_to_string("/proc/loadavg").context("reading /proc/loadavg")?;
    parse_load_averages(&contents)
}

fn parse_load_averages(contents: &str) -> Result<[f64; 3]> {
    let values: Vec<f64> = contents
        .split_whitespace()
        .take(3)
        .map(|value| value.parse::<f64>().context("parsing load average"))
        .collect::<std::result::Result<_, _>>()?;
    if values.len() != 3
        || values
            .iter()
            .any(|value| !value.is_finite() || *value < 0.0)
    {
        bail!("Invalid load averages in /proc/loadavg");
    }
    Ok([values[0], values[1], values[2]])
}

fn load_average_for_period(averages: [f64; 3], period_minutes: u8) -> Result<(&'static str, f64)> {
    match period_minutes {
        1 => Ok(("load_1m", averages[0])),
        5 => Ok(("load_5m", averages[1])),
        15 => Ok(("load_15m", averages[2])),
        _ => bail!("Load periodMinutes must be one of 1, 5, or 15"),
    }
}

#[derive(Debug)]
struct Mount {
    mount_point: String,
    filesystem_type: String,
}

/// Under a host root, keeps only the mounts below it, named by their node paths.
fn node_mounts(mounts: Vec<Mount>, host_root: &str) -> Vec<Mount> {
    let host_root = host_root.trim_end_matches('/');
    if host_root.is_empty() {
        return mounts;
    }
    mounts
        .into_iter()
        .filter_map(|mut mount| {
            let path = mount.mount_point.strip_prefix(host_root)?;
            if !path.is_empty() && !path.starts_with('/') {
                return None;
            }
            mount.mount_point = if path.is_empty() { "/" } else { path }.to_string();
            Some(mount)
        })
        .collect()
}

fn read_mounts() -> Result<Vec<Mount>> {
    let contents = fs::read_to_string("/proc/self/mountinfo").context("reading mount table")?;
    contents
        .lines()
        .map(|line| {
            let (before, after) = line
                .split_once(" - ")
                .ok_or_else(|| anyhow!("Invalid mountinfo entry"))?;
            let mount_point = before
                .split_whitespace()
                .nth(4)
                .ok_or_else(|| anyhow!("Mount point missing from mountinfo entry"))?;
            let filesystem_type = after
                .split_whitespace()
                .next()
                .ok_or_else(|| anyhow!("Filesystem type missing from mountinfo entry"))?;
            Ok(Mount {
                mount_point: decode_mount_field(mount_point),
                filesystem_type: filesystem_type.to_owned(),
            })
        })
        .collect()
}

fn decode_mount_field(field: &str) -> String {
    field
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

fn path_matches_mount(path: &str, mount_point: &str) -> bool {
    path == mount_point
        || mount_point == "/"
        || path
            .strip_prefix(mount_point)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn disk_usage(path: &str) -> Result<(f64, f64)> {
    let host_root = std::env::var("PINGLOW_HOST_ROOT").unwrap_or_default();
    let host_path = if host_root.is_empty() {
        path.to_string()
    } else {
        format!("{}{}", host_root.trim_end_matches('/'), path)
    };
    let path_c = CString::new(host_path.as_str()).context("disk path contains a NUL byte")?;
    let mut stats = unsafe { std::mem::zeroed::<libc::statvfs>() };
    if unsafe { libc::statvfs(path_c.as_ptr(), &mut stats) } != 0 {
        return Err(std::io::Error::last_os_error())
            .context(format!("reading disk usage for {host_path}"));
    }
    let block_size = stats.f_frsize as f64;
    let total = stats.f_blocks as f64 * block_size;
    let free = stats.f_bavail as f64 * block_size;
    if total <= 0.0 {
        bail!("Filesystem containing '{path}' has no usable capacity");
    }
    Ok((100.0 * (total - free) / total, free / 1024.0_f64.powi(3)))
}

fn metric_label(value: &str) -> String {
    let label: String = value
        .trim_matches('/')
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if label.is_empty() {
        "root".to_owned()
    } else {
        label
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn icmp_permission_denied(error: &anyhow::Error) -> bool {
        let message = format!("{error:#}");
        message.contains("EACCES") || message.contains("Permission denied")
    }

    #[test]
    fn icmp_datagram_ping_reaches_loopback() {
        match execute_icmp_ping("127.0.0.1", 1, 1) {
            Ok(result) => assert_eq!(result.received, 1),
            Err(error) if icmp_permission_denied(&error) => {
                eprintln!("skipping ICMP datagram test: {error:#}");
            }
            Err(error) => panic!("ICMP datagram ping failed: {error:#}"),
        }
    }

    #[test]
    fn concurrent_icmp_datagram_pings_reach_loopback() {
        let handles: Vec<_> = (0..16)
            .map(|_| {
                std::thread::spawn(|| match execute_icmp_ping("127.0.0.1", 1, 1) {
                    Ok(result) => Some(result.received),
                    Err(error) if icmp_permission_denied(&error) => None,
                    Err(error) => panic!("ICMP datagram ping failed: {error:#}"),
                })
            })
            .collect();

        for handle in handles {
            match handle.join().unwrap() {
                Some(received) => assert_eq!(received, 1),
                None => return,
            }
        }
    }

    #[test]
    fn python_venv_without_requirements_skips_pip() {
        let args = python_venv_args(Path::new("/tmp/check/venv"), &[]);

        assert_eq!(
            args,
            vec![
                OsString::from("-m"),
                OsString::from("venv"),
                OsString::from("--without-pip"),
                OsString::from("/tmp/check/venv"),
            ]
        );
    }

    #[test]
    fn python_venv_with_requirements_creates_pip() {
        let args = python_venv_args(Path::new("/tmp/check/venv"), &[String::from("requests")]);

        assert_eq!(
            args,
            vec![
                OsString::from("-m"),
                OsString::from("venv"),
                OsString::from("/tmp/check/venv"),
            ]
        );
    }

    #[test]
    fn python_venv_clear_can_switch_to_without_pip() {
        let args = python_venv_clear_args(Path::new("/tmp/check/venv"), &[]);

        assert_eq!(
            args,
            vec![
                OsString::from("-m"),
                OsString::from("venv"),
                OsString::from("--clear"),
                OsString::from("--without-pip"),
                OsString::from("/tmp/check/venv"),
            ]
        );
    }

    #[test]
    fn python_requirements_hash_changes_with_requirements() {
        let empty_hash = python_requirements_hash(&[]).unwrap();
        let requests_hash = python_requirements_hash(&[String::from("requests")]).unwrap();

        assert_ne!(empty_hash, requests_hash);
        assert_eq!(empty_hash.len(), 64);
        assert_eq!(empty_hash, python_requirements_hash(&[]).unwrap());
    }

    #[test]
    fn ping_hosts_cannot_start_with_dash() {
        assert!(validate_ping_host("example.com").is_ok());
        assert!(validate_ping_host("-f").is_err());
    }

    #[test]
    fn http_url_validation_restricts_scheme_and_credentials() {
        assert!(validate_http_url(&reqwest::Url::parse("https://example.com").unwrap()).is_ok());
        assert!(validate_http_url(&reqwest::Url::parse("ftp://example.com").unwrap()).is_err());
        assert!(
            validate_http_url(&reqwest::Url::parse("https://user@example.com").unwrap()).is_err()
        );
    }

    #[test]
    fn blocked_cidrs_parse() {
        let cidrs = parse_blocked_cidrs(&["127.0.0.0/8".to_owned(), "::1/128".to_owned()]).unwrap();
        assert_eq!(cidrs.len(), 2);
    }

    #[test]
    fn json_path_resolves_objects_and_arrays() {
        let json: serde_json::Value =
            serde_json::from_str(r#"{"services":[{"status":"ok"}]}"#).unwrap();
        assert_eq!(
            json_path_value(&json, "services[0].status"),
            Some(&serde_json::Value::String("ok".to_owned()))
        );
    }

    #[test]
    fn threshold_boundaries_are_inclusive() {
        assert_eq!(
            threshold_status(80.0, 80.0, 90.0),
            CheckResultStatus::Warning
        );
        assert_eq!(
            threshold_status(90.0, 80.0, 90.0),
            CheckResultStatus::Critical
        );
        assert!(validate_thresholds(91.0, 90.0).is_err());
    }

    #[test]
    fn mount_fields_decode_linux_escapes() {
        assert_eq!(decode_mount_field("/mnt/my\\040disk"), "/mnt/my disk");
    }

    #[test]
    fn only_probe_mounts_are_reported_under_a_host_root() {
        let mount = |mount_point: &str| Mount {
            mount_point: mount_point.to_string(),
            filesystem_type: "ext4".to_string(),
        };
        let mounts = vec![
            mount("/"),
            mount("/host/rootfs"),
            mount("/host/root"),
            mount("/host/root/var/lib"),
        ];
        let paths: Vec<_> = node_mounts(mounts, "/host/root")
            .into_iter()
            .map(|mount| mount.mount_point)
            .collect();
        assert_eq!(paths, ["/", "/var/lib"]);
    }

    #[test]
    fn disk_path_matching_respects_mount_boundaries() {
        assert!(path_matches_mount("/data/archive", "/data"));
        assert!(!path_matches_mount("/database", "/data"));
    }

    #[test]
    fn metric_labels_are_stable_and_root_is_named() {
        assert_eq!(metric_label("/"), "root");
        assert_eq!(metric_label("/mnt/data-disk"), "mnt_data_disk");
    }

    #[tokio::test]
    async fn disk_collector_rejects_relative_paths() {
        let result = execute_collector(BuiltinCollector::Disk {
            paths: vec!["relative/path".to_owned()],
            exclude_mount_points: vec![],
            exclude_filesystem_types: vec![],
            warning_percent: 80.0,
            critical_percent: 90.0,
        })
        .await;

        assert!(result.is_err());
    }

    #[test]
    fn parses_memory_and_load_averages_from_linux_procfs() {
        assert!(memory_usage().unwrap().0 >= 0.0);
        assert_eq!(
            parse_load_averages("1.25 0.75 0.5 2/200 1234").unwrap(),
            [1.25, 0.75, 0.5]
        );
        assert!(parse_load_averages("1.25 0.75").is_err());
        assert!(parse_load_averages("1.25 NaN 0.5").is_err());
        assert!(read_load_averages()
            .unwrap()
            .iter()
            .all(|value| *value >= 0.0));
    }

    #[test]
    fn load_collector_selects_the_configured_average_and_rejects_invalid_periods() {
        let averages = [1.0, 5.0, 15.0];
        assert_eq!(
            load_average_for_period(averages, 1).unwrap(),
            ("load_1m", 1.0)
        );
        assert_eq!(
            load_average_for_period(averages, 5).unwrap(),
            ("load_5m", 5.0)
        );
        assert_eq!(
            load_average_for_period(averages, 15).unwrap(),
            ("load_15m", 15.0)
        );
        assert!(load_average_for_period(averages, 10).is_err());
        assert!(validate_load_thresholds(3.0, 2.0).is_err());
    }

    #[tokio::test]
    async fn load_collector_reports_only_the_selected_average() {
        let (output, status) = execute_collector(BuiltinCollector::Load {
            period_minutes: 5,
            warning_load: 0.0,
            critical_load: f64::MAX,
        })
        .await
        .unwrap();

        assert_eq!(status, CheckResultStatus::Warning);
        assert!(output.starts_with("Load average (5 min): "));
        assert!(output.contains("|load_5m="));
        assert!(!output.contains("load_1m="));
        assert!(!output.contains("load_15m="));
    }

    #[tokio::test]
    async fn memory_collector_emits_numeric_performance_data() {
        let check = PinglowCheck {
            passive: false,
            script: None,
            script_ref: None,
            collector: Some(BuiltinCollector::Memory {
                warning_percent: 80.0,
                critical_percent: 90.0,
            }),
            interval: Some(60),
            check_name: "memory".to_owned(),
            run_on: "cluster".to_owned(),
            expires_at: None,
            group_id: None,
            group_name: None,
            secrets: Some(HashMap::new()),
            telegram_channels: vec![],
            mute_notifications: None,
            mute_notifications_until: None,
            created_at: None,
            notification_policy: None,
        };
        let result = execute_check(
            check,
            &ExecutorConfig {
                base_path: "/tmp/pinglow-executor-test".to_owned(),
                drop_privileges: false,
                timeout: Duration::from_secs(5),
            },
        )
        .await;

        assert_ne!(result.status, CheckResultStatus::CheckError);
        assert_ne!(result.status, CheckResultStatus::Pending);
        assert!(result.output.contains("|memory_used_pct="));
        assert!(result.output.contains("memory_available_gib="));
    }

    #[tokio::test]
    async fn missing_referenced_script_is_reported_by_name() {
        let check = serde_json::from_value(serde_json::json!({
            "passive": false,
            "check_name": "c",
            "script_ref": "gone",
            "telegram_channels": []
        }))
        .unwrap();
        let config = ExecutorConfig {
            base_path: "/unused".to_owned(),
            drop_privileges: false,
            timeout: Duration::from_secs(5),
        };

        let result = execute_check(check, &config).await;

        assert_eq!(result.status, CheckResultStatus::CheckError);
        assert_eq!(result.output, "Script 'gone' is not available");
    }
}
