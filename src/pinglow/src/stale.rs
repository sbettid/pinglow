use std::{sync::Arc, time::Duration};

use chrono::Utc;
use log::{error, info};
use pinglow_common::{is_check_stale, missed_intervals, CheckResult, CheckResultStatus};
use redis::Client as RedisClient;
use tokio_postgres::Client as PostgresClient;

use crate::check::SharedPinglowChecks;

pub async fn run(
    shared_checks: SharedPinglowChecks,
    postgres_client: Arc<PostgresClient>,
    redis_client: RedisClient,
    grace_seconds: u64,
) {
    let http_client = reqwest::Client::new();
    loop {
        if let Err(error) = evaluate_stale_checks(
            &shared_checks,
            &postgres_client,
            &redis_client,
            &http_client,
            grace_seconds,
        )
        .await
        {
            error!("Error evaluating stale checks: {error}");
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

async fn evaluate_stale_checks(
    shared_checks: &SharedPinglowChecks,
    postgres_client: &Arc<PostgresClient>,
    redis_client: &RedisClient,
    http_client: &reqwest::Client,
    grace_seconds: u64,
) -> Result<(), anyhow::Error> {
    let checks = shared_checks.read().await.clone();
    let mut redis = redis_client.get_multiplexed_async_connection().await?;
    let now = Utc::now();

    for (check_name, check) in checks {
        let last_result = postgres_client
            .query_opt(
                "SELECT timestamp FROM check_result WHERE check_name = $1 ORDER BY timestamp DESC LIMIT 1",
                &[&check_name],
            )
            .await?;
        let last_result_at = last_result.map(|row| row.get("timestamp"));
        let stale = is_check_stale(
            last_result_at,
            check.created_at,
            check.interval,
            grace_seconds,
            now,
        );
        let key = format!("pinglow:stale:{check_name}");

        if !stale {
            let _: () = redis::cmd("DEL").arg(&key).query_async(&mut redis).await?;
            continue;
        }

        // Still shown as stale, but not yet long enough to be notified
        let stale_threshold = check
            .notification_policy
            .clone()
            .unwrap_or_default()
            .stale_threshold;
        let missed = missed_intervals(
            last_result_at,
            check.created_at,
            check.interval,
            grace_seconds,
            now,
        );
        if missed < stale_threshold {
            continue;
        }

        let notified: Option<String> = redis::cmd("SET")
            .arg(&key)
            .arg("1")
            .arg("NX")
            .query_async(&mut redis)
            .await?;
        if notified.is_some() {
            info!("Check {check_name} is stale");
            let result = CheckResult {
                check_name: check_name.clone(),
                output: "No result arrived within the check's expected interval".to_owned(),
                status: CheckResultStatus::Stale,
                timestamp: Some(now),
                telegram_channels: Arc::from(check.telegram_channels.clone()),
                mute_notifications: check.mute_notifications,
                mute_notifications_until: check.mute_notifications_until,
                notification_policy: check.notification_policy.clone(),
            };
            crate::notifications::evaluate(&result, postgres_client, http_client).await?;
        }
    }
    Ok(())
}
