use anyhow::Error;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use kube::ResourceExt;
use log::debug;
use log::error;
use log::info;
use pinglow_common::PinglowCheck;
use redis::Client as RedisClient;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::select;
use tokio_postgres::Client as PostgresClient;

use tokio::{sync::mpsc, time::Instant};

use crate::{
    check::{Check, SharedPinglowChecks},
    config::PinglowConfig,
    load_single_runnable_check,
};
use pinglow_common::{error::SerializeError, redis::check_stream_for_target};

use crate::scripts::store_script_if_missing;

#[derive(Clone, Debug)]
struct ScheduledCheck {
    definition: Arc<Check>,
    next_run: Instant,
}

pub enum RunnableCheckEvent {
    AddOrUpdate {
        definition: Arc<Check>,
        runnable: Option<Arc<PinglowCheck>>,
    },
    Remove(String), // check_name
}

/**
 * Time to wait before the first run of a newly scheduled check, i.e.
 * `clamp(last_result + interval, now, now + interval) - now`.
 * A check without any result is due right away.
 */
fn initial_delay(
    last_result_at: Option<DateTime<Utc>>,
    interval: Duration,
    now: DateTime<Utc>,
) -> Duration {
    let Some(last_result_at) = last_result_at else {
        return Duration::ZERO;
    };

    // A result timestamped in the future (clock skew) counts as just received
    let elapsed = (now - last_result_at).to_std().unwrap_or(Duration::ZERO);

    interval.saturating_sub(elapsed)
}

async fn fetch_last_result_at(
    postgres_client: Arc<PostgresClient>,
    check_name: String,
) -> Result<Option<DateTime<Utc>>, Error> {
    let row = postgres_client
        .query_opt(
            "SELECT timestamp FROM check_result WHERE check_name = $1 ORDER BY timestamp DESC LIMIT 1",
            &[&check_name],
        )
        .await?;

    Ok(row.map(|row| row.get("timestamp")))
}

/**
 * This function handles the addition/update and removal of checks when an events on the Kube side occurs
 */
async fn handle_check_event<F, Fut>(
    event: RunnableCheckEvent,
    queue: &mut BTreeMap<Instant, ScheduledCheck>,
    shared_checks: SharedPinglowChecks,
    last_result_at: F,
) where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<Option<DateTime<Utc>>, Error>>,
{
    match event {
        RunnableCheckEvent::AddOrUpdate {
            definition,
            runnable,
        } => {
            let check_name = definition.name_any();
            if let Some(runnable) = runnable {
                shared_checks
                    .write()
                    .await
                    .insert(check_name.clone(), runnable);
            }

            let removed: Option<ScheduledCheck> = queue
                .extract_if(.., |_, scheduled| {
                    scheduled.definition.name_any() == check_name
                })
                .map(|(_, scheduled)| scheduled)
                .next();

            // Skip putting in queue passive checks
            if definition.spec.passive {
                return;
            }

            let interval = if let Some(interval) = definition.spec.interval {
                interval
            } else {
                return;
            };

            let next_run = if let Some(removed) = removed {
                removed.next_run
            } else {
                let interval = Duration::from_secs(interval);
                let delay = match last_result_at(check_name.clone()).await {
                    Ok(last_result_at) => initial_delay(last_result_at, interval, Utc::now()),
                    Err(e) => {
                        error!("Error reading last result of check {check_name}: {e}");
                        interval
                    }
                };
                Instant::now() + delay
            };

            queue.insert(
                next_run,
                ScheduledCheck {
                    definition,
                    next_run,
                },
            );
        }
        RunnableCheckEvent::Remove(check_name) => {
            shared_checks.write().await.remove(&check_name);
            queue.retain(|_i, scheduled_check| scheduled_check.definition.name_any() != check_name);
        }
    }
}

/**
 * This function continuously schedule checks based on the interval
 */
pub async fn scheduler_loop(
    mut event_rx: mpsc::Receiver<RunnableCheckEvent>,
    shared_checks: SharedPinglowChecks,
    redis_client: RedisClient,
    redis_stream_max_len: usize,
    client: kube::Client,
    config: PinglowConfig,
    postgres_client: Arc<PostgresClient>,
) {
    let last_result_at = |check_name| fetch_last_result_at(postgres_client.clone(), check_name);
    let mut queue: BTreeMap<Instant, ScheduledCheck> = BTreeMap::new();

    info!("Starting checks scheduling");

    // Continuosly loop
    loop {
        // Check if there's a scheduled task
        if let Some((_check_instant, mut scheduled_check)) =
            queue.iter().next().map(|(k, v)| (*k, v.clone()))
        {
            debug!("Next check is {scheduled_check:?}");

            let now = Instant::now();
            let delay = scheduled_check.next_run.saturating_duration_since(now);

            select! {
                maybe_event = event_rx.recv() => {
                    if let Some(event) = maybe_event {
                        handle_check_event(event, &mut queue, shared_checks.clone(), last_result_at).await
                    }
                }
                _ = tokio::time::sleep(delay) => {
                    // Removed checks have already left the queue. A check missing from
                    // shared_checks only failed to resolve so far, and is retried below
                    let check_name = scheduled_check.definition.name_any();

                    // Skip checks if interval is not defined
                    let check_interval = if let Some(interval) = scheduled_check.definition.spec.interval {
                        Duration::from_secs(interval)
                    } else {
                        continue;
                    };

                    // Remove the check since it is being executed
                    queue.retain(|_i, check_in_queue| {
                        check_in_queue.definition.name_any() != check_name
                    });

                    match load_single_runnable_check(&scheduled_check.definition, &client, &config).await {
                        Ok(runnable) => {
                            let runnable = Arc::new(runnable);
                            shared_checks.write().await.insert(check_name.clone(), runnable.clone());

                            match redis_client.get_multiplexed_async_connection().await {
                                Ok(mut redis_conn) => {
                                    redis_conn.set_response_timeout(Duration::from_secs(30));

                                    if let Err(e) = enqueue_check(&mut redis_conn, &runnable, redis_stream_max_len).await {
                                        error!("Error sending check {check_name} to execution queue: {e}");
                                    }
                                }
                                Err(e) => error!("Error connecting to Redis to enqueue check {check_name}: {e}"),
                            }
                        }
                        Err(e) => error!("Error resolving check {check_name} before execution: {e}"),
                    }

                    // Schedule the next run
                    scheduled_check.next_run += check_interval;
                    queue.insert(scheduled_check.next_run, scheduled_check);
                }
            }
        } else {
            // No scheduled checks, wait for events
            if let Some(event) = event_rx.recv().await {
                handle_check_event(event, &mut queue, shared_checks.clone(), last_result_at).await
            }
        }
    }
}

pub async fn enqueue_check(
    conn: &mut redis::aio::MultiplexedConnection,
    check: &Arc<PinglowCheck>,
    redis_stream_max_len: usize,
) -> Result<String, Error> {
    let stream = check_stream_for_target(&check.run_on)
        .ok_or_else(|| anyhow::anyhow!("Invalid check execution target '{}'", check.run_on))?;
    let mut queued_check = check.as_ref().clone();
    if check.run_on.starts_with("agent/") {
        let ttl = check.interval.unwrap_or(300).clamp(1, 300);
        queued_check.expires_at = Some(Utc::now() + ChronoDuration::seconds(ttl as i64));
    }
    if let (Some(name), Some(script)) = (&check.script_ref, &check.script) {
        store_script_if_missing(conn, name, script).await?;
        queued_check.script = None;
    }
    let payload = serde_json::to_string(&queued_check)
        .map_err(|e| SerializeError::SerializationError(format!("Error serializing check: {e}")))?;

    let id: String = redis::cmd("XADD")
        .arg(stream)
        .arg("MAXLEN")
        .arg("~")
        .arg(redis_stream_max_len)
        .arg("*")
        .arg("payload")
        .arg(payload)
        .query_async(conn)
        .await?;

    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::CheckSpec;
    use std::collections::HashMap;
    use tokio::sync::RwLock;

    fn definition(name: &str, interval: Option<u64>, passive: bool) -> Arc<Check> {
        Arc::new(Check::new(
            name,
            CheckSpec {
                scriptRef: None,
                collector: None,
                runOn: None,
                interval,
                secretRefs: None,
                telegramChannelRefs: None,
                muteNotifications: None,
                muteNotificationsUntil: None,
                notificationFailureThreshold: None,
                notificationStaleThreshold: None,
                notificationRecoveryThreshold: None,
                notificationFlappingThreshold: None,
                groupRef: None,
                passive,
            },
        ))
    }

    fn runnable(name: &str) -> Arc<PinglowCheck> {
        Arc::new(PinglowCheck {
            passive: false,
            script: None,
            script_ref: None,
            collector: None,
            interval: Some(60),
            check_name: name.to_owned(),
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
        })
    }

    fn shared_checks() -> SharedPinglowChecks {
        Arc::new(RwLock::new(HashMap::new()))
    }

    async fn no_result(_check_name: String) -> Result<Option<DateTime<Utc>>, Error> {
        Ok(None)
    }

    #[test]
    fn initial_delay_is_derived_from_last_result() {
        let now = Utc::now();
        let interval = Duration::from_secs(600);
        let delay_for = |age_seconds: i64| {
            let last_result_at = now - ChronoDuration::seconds(age_seconds);
            initial_delay(Some(last_result_at), interval, now)
        };

        assert_eq!(initial_delay(None, interval, now), Duration::ZERO);
        assert_eq!(delay_for(3600), Duration::ZERO);
        assert_eq!(delay_for(600), Duration::ZERO);
        assert_eq!(delay_for(240), Duration::from_secs(360));
        assert_eq!(delay_for(-30), interval);
    }

    #[tokio::test]
    async fn failed_result_lookup_waits_a_full_interval() {
        let mut queue = BTreeMap::new();
        let before = Instant::now();

        handle_check_event(
            RunnableCheckEvent::AddOrUpdate {
                definition: definition("check-a", Some(60), false),
                runnable: None,
            },
            &mut queue,
            shared_checks(),
            |_| async { Err(anyhow::anyhow!("database unavailable")) },
        )
        .await;

        let next_run = queue.values().next().unwrap().next_run;
        assert!(next_run >= before + Duration::from_secs(60));
    }

    #[tokio::test]
    async fn update_replaces_definition_and_preserves_schedule_time() {
        let mut queue = BTreeMap::new();
        let shared_checks = shared_checks();
        let initial = definition("check-a", Some(60), false);

        handle_check_event(
            RunnableCheckEvent::AddOrUpdate {
                definition: initial,
                runnable: Some(runnable("check-a")),
            },
            &mut queue,
            shared_checks.clone(),
            no_result,
        )
        .await;

        let original_run = queue.values().next().unwrap().next_run;
        let updated = definition("check-a", Some(120), false);

        handle_check_event(
            RunnableCheckEvent::AddOrUpdate {
                definition: updated,
                runnable: Some(runnable("check-a")),
            },
            &mut queue,
            shared_checks,
            no_result,
        )
        .await;

        assert_eq!(queue.len(), 1);
        let scheduled = queue.values().next().unwrap();
        assert_eq!(scheduled.next_run, original_run);
        assert_eq!(scheduled.definition.spec.interval, Some(120));
    }

    #[tokio::test]
    async fn unresolved_update_schedules_latest_definition_without_stale_runnable_update() {
        let mut queue = BTreeMap::new();
        let shared_checks = shared_checks();

        handle_check_event(
            RunnableCheckEvent::AddOrUpdate {
                definition: definition("check-a", Some(60), false),
                runnable: Some(runnable("check-a")),
            },
            &mut queue,
            shared_checks.clone(),
            no_result,
        )
        .await;

        handle_check_event(
            RunnableCheckEvent::AddOrUpdate {
                definition: definition("check-a", Some(30), false),
                runnable: None,
            },
            &mut queue,
            shared_checks.clone(),
            no_result,
        )
        .await;

        assert_eq!(queue.len(), 1);
        assert_eq!(
            queue.values().next().unwrap().definition.spec.interval,
            Some(30)
        );
        assert_eq!(
            shared_checks.read().await.get("check-a").unwrap().interval,
            Some(60)
        );
    }

    #[tokio::test]
    async fn passive_update_removes_scheduled_check() {
        let mut queue = BTreeMap::new();
        let shared_checks = shared_checks();

        handle_check_event(
            RunnableCheckEvent::AddOrUpdate {
                definition: definition("check-a", Some(60), false),
                runnable: Some(runnable("check-a")),
            },
            &mut queue,
            shared_checks.clone(),
            no_result,
        )
        .await;

        handle_check_event(
            RunnableCheckEvent::AddOrUpdate {
                definition: definition("check-a", Some(60), true),
                runnable: Some(runnable("check-a")),
            },
            &mut queue,
            shared_checks,
            no_result,
        )
        .await;

        assert!(queue.is_empty());
    }

    #[tokio::test]
    async fn update_without_interval_removes_scheduled_check() {
        let mut queue = BTreeMap::new();
        let shared_checks = shared_checks();

        handle_check_event(
            RunnableCheckEvent::AddOrUpdate {
                definition: definition("check-a", Some(60), false),
                runnable: Some(runnable("check-a")),
            },
            &mut queue,
            shared_checks.clone(),
            no_result,
        )
        .await;

        handle_check_event(
            RunnableCheckEvent::AddOrUpdate {
                definition: definition("check-a", None, false),
                runnable: Some(runnable("check-a")),
            },
            &mut queue,
            shared_checks,
            no_result,
        )
        .await;

        assert!(queue.is_empty());
    }

    #[tokio::test]
    async fn remove_event_clears_shared_and_scheduled_check() {
        let mut queue = BTreeMap::new();
        let shared_checks = shared_checks();

        handle_check_event(
            RunnableCheckEvent::AddOrUpdate {
                definition: definition("check-a", Some(60), false),
                runnable: Some(runnable("check-a")),
            },
            &mut queue,
            shared_checks.clone(),
            no_result,
        )
        .await;

        handle_check_event(
            RunnableCheckEvent::Remove("check-a".to_owned()),
            &mut queue,
            shared_checks.clone(),
            no_result,
        )
        .await;

        assert!(queue.is_empty());
        assert!(shared_checks.read().await.is_empty());
    }
}
