use std::{collections::HashMap, sync::Arc};

use anyhow::Error;
use base64::{engine::general_purpose, Engine};
use chrono::{DateTime, Local, Utc};
use html_escape::encode_safe;
use k8s_openapi::api::core::v1::Secret;
use kube::{Api, Client};
use log::{error, trace};
use tokio_postgres::Client as PostgresClient;

use crate::{
    check::{Check, CheckGroup, TelegramChannel},
    config::PinglowConfig,
    error::ReconcileError,
};

use pinglow_common::{
    CheckResult, CheckResultStatus, ConcreteTelegramChannel, NotificationPolicy, PinglowCheck,
    Script,
};

pub mod api;
pub mod auth;
pub mod check;
pub mod config;
pub mod controller;
pub mod db;
pub mod error;
pub mod node_monitoring;
pub mod notifications;
pub mod results;
pub mod scheduler;
pub mod scripts;
pub mod stale;

pub(crate) fn notification_mute_state(
    mute_notifications: Option<bool>,
    mute_notifications_until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<bool> {
    match mute_notifications {
        Some(true) => Some(mute_notifications_until.is_none_or(|until| until > now)),
        mute_state => mute_state,
    }
}

pub async fn load_single_runnable_check(
    check: &Check,
    client: &Client,
    config: &PinglowConfig,
) -> Result<PinglowCheck, ReconcileError> {
    let scripts: Api<Script> = Api::namespaced(client.clone(), &config.target_namespace);

    let secrets: Api<Secret> = Api::namespaced(client.clone(), &config.target_namespace);

    let telegram_channels_api: Api<TelegramChannel> =
        Api::namespaced(client.clone(), &config.target_namespace);
    let check_groups: Api<CheckGroup> = Api::namespaced(client.clone(), &config.target_namespace);

    let has_script = check.spec.scriptRef.is_some();
    let has_collector = check.spec.collector.is_some();
    if check.spec.passive {
        if has_script || has_collector {
            return Err(ReconcileError::GeneralError(
                "Passive checks cannot define a script or collector".to_owned(),
            ));
        }
    } else if has_script == has_collector {
        return Err(ReconcileError::GeneralError(
            "An active check must define exactly one of scriptRef or collector".to_owned(),
        ));
    }

    let run_on = check
        .spec
        .runOn
        .clone()
        .unwrap_or_else(|| "cluster".to_owned());
    if run_on != "cluster"
        && !run_on.strip_prefix("agent/").is_some_and(|target| {
            !target.is_empty()
                && target
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return Err(ReconcileError::GeneralError(format!(
            "Invalid runOn target '{run_on}'; expected 'cluster' or 'agent/<id>'"
        )));
    }

    // Get the script name from the check specification
    let script_name = &check.spec.scriptRef;

    // Retrieve the check name and use a default one if not found (unlikely)
    let check_name = check
        .metadata
        .name
        .clone()
        .unwrap_or("Unnamed check".to_string());
    let group_id = check.spec.groupRef.clone();
    let group_name = if let Some(group_id) = &group_id {
        check_groups
            .get_opt(group_id)
            .await
            .map_err(|e| {
                ReconcileError::GeneralError(format!(
                    "Error retrieving check group {group_id}: {e}"
                ))
            })?
            .map(|group| group.spec.displayName)
            .or_else(|| Some(group_id.clone()))
    } else {
        None
    };

    // Retrieve the corresponding script
    let mut script = None;

    if let Some(script_name) = script_name {
        script = Some(
            scripts
                .get(script_name)
                .await
                .map_err(|_| ReconcileError::ScriptNotFound(script_name.clone()))?,
        );
    }
    let mut telegram_channels = vec![];

    if let Some(channels) = &check.spec.telegramChannelRefs {
        for channel in channels.iter() {
            // Get concrete channel
            let channel = telegram_channels_api
                .get(channel)
                .await
                .map_err(|_| ReconcileError::TelegramChannelNotFound(channel.to_string()))?;

            let bot_secret = secrets
                .get(&channel.spec.botTokenRef)
                .await
                .map_err(|_| ReconcileError::SecretNotFound(channel.spec.botTokenRef.clone()))?;

            let bot_token = bot_secret
                .data
                .and_then(|d| d.get("botToken").cloned())
                .ok_or("Cannot find botToken")
                .map_err(|_| ReconcileError::SecretNotFound("botToken".to_owned()))?;

            telegram_channels.push(ConcreteTelegramChannel {
                chat_id: channel.spec.chatId.clone(),
                bot_token: String::from_utf8_lossy(&bot_token.0).to_string(),
            });
        }
    }

    // Check if we have secrets
    let secrets = if let Some(secrets_refs) = &check.spec.secretRefs {
        Some(
            fetch_secrets(client, &config.target_namespace, secrets_refs)
                .await
                .map_err(|e| {
                    ReconcileError::GeneralError(format!("Error fetching secrets: {e}"))
                })?,
        )
    } else {
        None
    };

    // Build the runnable check object
    let runnable_check = PinglowCheck {
        passive: check.spec.passive,
        script: script.map(|s| s.spec),
        script_ref: check.spec.scriptRef.clone(),
        collector: check.spec.collector.clone(),
        interval: check.spec.interval,
        check_name,
        run_on,
        expires_at: None,
        group_id,
        group_name,
        secrets,
        telegram_channels,
        mute_notifications: check.spec.muteNotifications,
        mute_notifications_until: check.spec.muteNotificationsUntil,
        created_at: check
            .metadata
            .creation_timestamp
            .as_ref()
            .and_then(|timestamp| chrono::DateTime::from_timestamp(timestamp.0.as_second(), 0)),
        notification_policy: Some(NotificationPolicy {
            failure_threshold: check.spec.notificationFailureThreshold.unwrap_or(1),
            stale_threshold: check.spec.notificationStaleThreshold.unwrap_or(1),
            recovery_threshold: check.spec.notificationRecoveryThreshold.unwrap_or(1),
            flapping_threshold: check.spec.notificationFlappingThreshold.unwrap_or(3),
        }),
    };

    Ok(runnable_check)
}

async fn fetch_secrets(
    client: &Client,
    namespace: &str,
    secret_names: &[String],
) -> Result<HashMap<String, String>, Error> {
    let secrets_api: Api<Secret> = Api::namespaced(client.clone(), namespace);

    let mut map = HashMap::new();

    for secret_name in secret_names {
        let secret = secrets_api.get(secret_name).await?;
        if let Some(data) = secret.data {
            for (key, value) in data {
                // Secrets are base64 encoded
                let decoded = std::str::from_utf8(&value.0)?;
                map.insert(key.clone(), decoded.to_string());
            }
        }
    }

    Ok(map)
}

/**
 * This function is used to process a check result and write the result
 * to the DB and send it, if needed, to the notification channel
 */
pub async fn process_check_result(
    result: CheckResult,
    _image_jpg_base64: Option<String>,
    db_client: &Arc<PostgresClient>,
    http_client: &reqwest::Client,
) -> Result<(), Error> {
    // Write result to DB
    match result.write_to_db(db_client.clone()).await {
        Ok(_) => {
            trace!("Check result written to DB");
        }
        Err(e) => {
            if let Some(code) = e.code() {
                if code == &tokio_postgres::error::SqlState::UNIQUE_VIOLATION {
                    // This is a duplicate result, we can ignore it
                    trace!("Duplicate check result, ignoring");
                    return Ok(());
                }
            }
            return Err(Error::from(e));
        }
    };

    notifications::evaluate(&result, db_client, http_client).await?;
    Ok(())
}

fn status_emoji(status: &CheckResultStatus) -> &'static str {
    match status {
        CheckResultStatus::Ok => "🟢",
        CheckResultStatus::Warning => "🟡",
        CheckResultStatus::Critical => "🔴",
        CheckResultStatus::CheckError => "🟣",
        CheckResultStatus::Pending | CheckResultStatus::Stale => "⚪",
    }
}

fn notification_message(
    check_name: &str,
    status: &CheckResultStatus,
    output: &str,
    date: &str,
) -> String {
    format!(
        "<b>{}</b> {} {status:?}\n<pre>{}</pre>\n{date}",
        encode_safe(check_name),
        status_emoji(status),
        encode_safe(output),
    )
}

pub(crate) async fn send_check_notification(
    result: &CheckResult,
    image_jpg_base64: Option<&str>,
    http_client: &reqwest::Client,
) -> Result<(), Error> {
    if result.status != CheckResultStatus::Pending
        && !notification_mute_state(
            result.mute_notifications,
            result.mute_notifications_until,
            Utc::now(),
        )
        .unwrap_or(false)
    {
        let timestamp_local = result
            .timestamp
            .unwrap_or_else(Utc::now)
            .with_timezone(&Local);

        let message = notification_message(
            &result.check_name,
            &result.status,
            &result.get_output(),
            &timestamp_local.format("%Y-%m-%d %H:%M:%S %Z").to_string(),
        );

        let decoded_image: Option<Vec<u8>> = image_jpg_base64
            .map(|img| general_purpose::STANDARD.decode(img))
            .transpose()?;

        for channel in result.telegram_channels.iter() {
            let result = if let Some(ref image) = decoded_image {
                let url = format!(
                    "https://api.telegram.org/bot{}/sendPhoto",
                    channel.bot_token
                );

                let form = reqwest::multipart::Form::new()
                    .text("chat_id", channel.chat_id.clone())
                    .text("caption", message.clone())
                    .text("parse_mode", "HTML")
                    .part(
                        "photo",
                        reqwest::multipart::Part::bytes(image.clone())
                            .file_name(format!("{}.jpg", result.check_name))
                            .mime_str("image/jpeg")?,
                    );

                http_client.post(&url).multipart(form).send().await
            } else {
                let url = format!(
                    "https://api.telegram.org/bot{}/sendMessage",
                    channel.bot_token
                );

                http_client
                    .post(&url)
                    .form(&[
                        ("chat_id", channel.chat_id.clone()),
                        ("text", message.clone()),
                        ("parse_mode", "HTML".to_string()),
                    ])
                    .send()
                    .await
            };

            if let Err(e) = result {
                error!("Error when sending check result to Telegram channel: {e}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{notification_message, notification_mute_state};
    use chrono::{Duration, Utc};
    use pinglow_common::CheckResultStatus;

    #[test]
    fn notification_message_starts_with_name_and_colored_status() {
        assert_eq!(
            notification_message(
                "disk-usage",
                &CheckResultStatus::Critical,
                "usage > 90%",
                "2026-01-01 12:00:00 +00:00",
            ),
            "<b>disk-usage</b> 🔴 Critical\n<pre>usage &gt; 90%</pre>\n2026-01-01 12:00:00 +00:00"
        );
    }

    #[test]
    fn notification_mute_state_respects_expiration() {
        let now = Utc::now();

        assert_eq!(
            notification_mute_state(Some(true), Some(now + Duration::hours(8)), now),
            Some(true)
        );
        assert_eq!(
            notification_mute_state(Some(true), Some(now), now),
            Some(false)
        );
        assert_eq!(
            notification_mute_state(Some(true), Some(now - Duration::seconds(1)), now),
            Some(false)
        );
        assert_eq!(notification_mute_state(Some(true), None, now), Some(true));
        assert_eq!(notification_mute_state(Some(false), None, now), Some(false));
        assert_eq!(notification_mute_state(None, None, now), None);
    }
}
