use std::{sync::Arc, time::Duration};

use log::{debug, error, info, warn};
use pinglow_common::{
    error::SerializeError,
    redis::{
        ack_and_delete, publish_result, redis_client, resolve_script, stream_max_len_from_env,
        STREAM_FORMAT_KEY,
    },
};
use redis::AsyncConnectionConfig;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::{
    config::get_config_from_env,
    executor::{execute_check, initialize_check_workspaces, ExecutorConfig},
    queue::fetch_task,
};

async fn streams_ready(client: &redis::Client) -> Result<bool, redis::RedisError> {
    let mut conn = client.get_multiplexed_async_connection().await?;
    redis::cmd("EXISTS")
        .arg(STREAM_FORMAT_KEY)
        .query_async(&mut conn)
        .await
}

pub async fn run() -> anyhow::Result<()> {
    let redis_client = redis_client()?;

    let runner_config = get_config_from_env();
    let stream_max_len = stream_max_len_from_env();
    let execution_slots = Arc::new(Semaphore::new(runner_config.max_concurrent_checks));
    info!(
        "Runner started with maximum {} concurrent checks",
        runner_config.max_concurrent_checks
    );
    initialize_check_workspaces(
        &runner_config.checks_base_path,
        runner_config.drop_privileges,
    )?;
    if !runner_config.drop_privileges {
        warn!("Runner privilege dropping is disabled; Python checks run as the runner user");
    }

    let shutdown = CancellationToken::new();
    let shutdown_signal = shutdown.clone();

    // Ctrl-C listener
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.ok();
        shutdown_signal.cancel();
    });

    let mut async_connection = AsyncConnectionConfig::new();
    async_connection = async_connection.set_connection_timeout(Some(Duration::from_secs(30)));
    async_connection = async_connection.set_response_timeout(Some(Duration::from_secs(30)));

    // Do not reclaim old jobs before the controller has cleaned them up
    while !shutdown.is_cancelled() {
        match streams_ready(&redis_client).await {
            Ok(true) => break,
            Ok(false) => info!("Waiting for the controller to prepare the streams"),
            Err(e) => error!("Error checking the stream format: {e}"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

    loop {
        if shutdown.is_cancelled() {
            info!("Shutdown signal received, exiting...");
            break;
        }

        let execution_permit = execution_slots
            .clone()
            .acquire_owned()
            .await
            .expect("execution semaphore should remain open");
        let mut redis_conn = redis_client
            .get_multiplexed_async_connection_with_config(&async_connection)
            .await?;

        let executor_config = ExecutorConfig {
            base_path: runner_config.checks_base_path.clone(),
            drop_privileges: runner_config.drop_privileges,
            timeout: Duration::from_secs(runner_config.execution_timeout_seconds),
        };
        let connection_config = async_connection.clone();

        match fetch_task(
            &mut redis_conn,
            &runner_config.runner_name,
            runner_config.task_claim_idle_ms,
        )
        .await
        {
            Ok(Some((id, mut check))) => {
                debug!("Received check to execute");
                let redis_client = redis_client.clone();
                tokio::spawn(async move {
                    let _execution_permit = execution_permit;
                    let mut redis_conn = match redis_client
                        .get_multiplexed_async_connection_with_config(&connection_config)
                        .await
                    {
                        Ok(c) => c,
                        Err(e) => {
                            error!("Error getting connection to redis: {e}");
                            return;
                        }
                    };

                    // On error the job stays pending and is claimed again later
                    if let Err(e) = resolve_script(&mut redis_conn, &mut check).await {
                        error!("Error loading the script from redis: {e}");
                        return;
                    }

                    // Execute check
                    let result = execute_check(check, &executor_config).await;

                    let payload = match serde_json::to_string(&result).map_err(|e| {
                        SerializeError::SerializationError(format!("Error serializing check: {e}"))
                    }) {
                        Ok(p) => p,
                        Err(e) => {
                            error!("Error serializing check result: {e}");
                            return;
                        }
                    };

                    // Send back the result
                    debug!("Sending back the result");
                    if let Err(e) = publish_result(&mut redis_conn, &payload, stream_max_len).await
                    {
                        error!("Error sending check result to redis: {e}");
                        return;
                    }

                    // Ack only after the result is safely in the results stream.
                    if let Err(e) =
                        ack_and_delete(&mut redis_conn, "pinglow:checks", "workers", &id).await
                    {
                        error!("Error sending ack to redis for check: {e}");
                    }
                });
            }
            Ok(None) => {
                drop(execution_permit);
                // No task, sleep a bit to avoid busy loop
                tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
            }
            Err(e) => {
                drop(execution_permit);
                if e.to_string().contains("timed out") {
                    // Not really an error, just no message yet
                    debug!("No messages yet, continuing to wait...");
                } else {
                    error!("Error waiting for task: {e}");
                }
                tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
            }
        }
    }
    info!("Runner stopped successfully");
    Ok(())
}
