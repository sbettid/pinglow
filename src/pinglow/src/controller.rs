use std::sync::Arc;

use crate::{
    check::{Check, CheckGroup, SharedChecks, TelegramChannel},
    config::PinglowConfig,
    error::ReconcileError,
    load_single_runnable_check,
    scheduler::RunnableCheckEvent,
};
use futures::StreamExt;
use k8s_openapi::api::core::v1::Secret;
use kube::{
    runtime::{
        controller::Action,
        finalizer::{finalizer, Error as FinalizerError, Event},
        reflector::ObjectRef,
    },
    ResourceExt,
};
use kube::{
    runtime::{watcher, Controller},
    Api, Client,
};
use log::{debug, error, info};
use pinglow_common::Script;
use redis::Client as RedisClient;
use std::time::Duration;
use tokio::sync::mpsc::Sender;
use tokio_postgres::Client as PostgresClient;

// Finalizer string
const FINALIZER_NAME: &str = "checks.pinglow.io/finalizer";

#[derive(Clone)]
struct ContextData {
    client: Client,
    config: PinglowConfig,
    event_rx: Sender<RunnableCheckEvent>,
    shared_checks: SharedChecks,
    postgres_client: Arc<PostgresClient>,
    redis_client: RedisClient,
}

pub async fn watch_resources(
    pinglow_config: PinglowConfig,
    event_rx: Sender<RunnableCheckEvent>,
    shared_original_checks: SharedChecks,
    postgres_client: Arc<PostgresClient>,
    redis_client: RedisClient,
) -> Result<(), Box<dyn std::error::Error + Send + Sync + 'static>> {
    let client = Client::try_default().await?;
    let checks: Api<Check> = Api::namespaced(client.clone(), &pinglow_config.target_namespace);
    let scripts: Api<Script> = Api::namespaced(client.clone(), &pinglow_config.target_namespace);

    let secrets: Api<Secret> = Api::namespaced(client.clone(), &pinglow_config.target_namespace);

    let telegram_channels: Api<TelegramChannel> =
        Api::namespaced(client.clone(), &pinglow_config.target_namespace);
    let check_groups: Api<CheckGroup> =
        Api::namespaced(client.clone(), &pinglow_config.target_namespace);

    let config = watcher::Config::default();

    let context = Arc::new(ContextData {
        client: client.clone(),
        config: pinglow_config.clone(),
        event_rx,
        shared_checks: shared_original_checks.clone(),
        postgres_client,
        redis_client,
    });

    // Set up the controller
    Controller::new(checks, watcher::Config::default())
        .watches(scripts, config.clone(), {
            let shared = Arc::clone(&shared_original_checks);
            move |script| map_script_to_checks(script, shared.clone())
        })
        .watches(secrets, config.clone(), {
            let shared = Arc::clone(&shared_original_checks);
            move |secret| map_secret_to_checks(secret, shared.clone())
        })
        .watches(telegram_channels, config, {
            let shared = Arc::clone(&shared_original_checks);
            move |channel| map_channel_to_checks(channel, shared.clone())
        })
        .watches(check_groups, watcher::Config::default(), {
            let shared = Arc::clone(&shared_original_checks);
            move |group| map_group_to_checks(group, shared.clone())
        })
        .run(reconcile, error_policy, context)
        .for_each(|res| async move {
            match res {
                Ok((o, _)) => debug!("Check update send {o:?}"),
                Err(e) => error!("Reconcile loop error: {e}"),
            }
        })
        .await;

    Ok(())
}

/// The reconciler that will be called when either object change
async fn reconcile(check: Arc<Check>, ctx: Arc<ContextData>) -> Result<Action, ReconcileError> {
    let check_name =
        check
            .metadata
            .name
            .as_ref()
            .ok_or(ReconcileError::PropertyExtractionError(format!(
                "Error in extracting the name for {check:?}",
            )))?;

    let namespace = check
        .namespace()
        .unwrap_or(ctx.config.target_namespace.to_string());
    let client = ctx.client.clone();
    let api: Api<Check> = Api::namespaced(client, &namespace);

    finalizer(
        &api,
        FINALIZER_NAME,
        check.clone(),
        |event: Event<Check>| async {
            match event {
                Event::Apply(c) => {
                    // Normal reconcile logic
                    info!("Reconciling Check: {}", c.name_any());

                    let definition = c;
                    ctx.shared_checks
                        .insert(check_name.clone(), definition.clone());
                    let (runnable, resolution_error) =
                        match load_single_runnable_check(&definition, &ctx.client, &ctx.config)
                            .await
                        {
                            Ok(runnable) => (Some(Arc::new(runnable)), None),
                            Err(error) => (None, Some(error)),
                        };

                    ctx.event_rx
                        .send(RunnableCheckEvent::AddOrUpdate {
                            definition,
                            runnable,
                        })
                        .await
                        .map_err(|e| {
                            ReconcileError::SendError(format!("Error sending event: {e}"))
                        })?;

                    if let Some(error) = resolution_error {
                        return Err(error);
                    }
                    Ok(Action::await_change())
                }
                Event::Cleanup(c) => {
                    // Called when the object is being deleted
                    info!("Cleanup for deleted Check: {}", c.name_any());

                    ctx.postgres_client
                        .execute(
                            "DELETE FROM check_notification_state WHERE check_name = $1",
                            &[check_name],
                        )
                        .await
                        .map_err(|error| {
                            ReconcileError::GeneralError(format!(
                                "Failed to clean notification state for check {check_name}: {error}"
                            ))
                        })?;

                    let mut redis = ctx
                        .redis_client
                        .get_multiplexed_async_connection()
                        .await
                        .map_err(|error| {
                            ReconcileError::GeneralError(format!(
                                "Failed to connect to Redis while cleaning check {check_name}: {error}"
                            ))
                        })?;
                    redis::cmd("DEL")
                        .arg(format!("pinglow:stale:{check_name}"))
                        .query_async::<()>(&mut redis)
                        .await
                        .map_err(|error| {
                            ReconcileError::GeneralError(format!(
                                "Failed to clean stale notification state for check {check_name}: {error}"
                            ))
                        })?;

                    ctx.shared_checks.remove(check_name);
                    ctx.event_rx
                        .send(RunnableCheckEvent::Remove(check_name.to_string()))
                        .await
                        .map_err(|e| {
                            error!("Failed to send event for check {check_name}: {e:?}");
                            ReconcileError::SendError(format!("Error sending event: {e}"))
                        })?;

                    // Once this function returns Ok, the finalizer is removed automatically
                    Ok(Action::await_change()) // stop reconciling
                }
            }
        },
    )
    .await
    .map_err(|e: FinalizerError<ReconcileError>| ReconcileError::GeneralError(format!("{e}")))
}
/// an error handler that will be called when the reconciler fails with access to both the
/// object that caused the failure and the actual error
fn error_policy(obj: Arc<Check>, error: &ReconcileError, _ctx: Arc<ContextData>) -> Action {
    error!(
        "Reconciliation error for check {:?}: {:?}",
        obj.metadata.name, error
    );
    Action::requeue(Duration::from_secs(60))
}

fn map_script_to_checks(
    script: Script,
    shared_original_checks: SharedChecks,
) -> Vec<ObjectRef<Check>> {
    let script_name = script.metadata.name.unwrap_or_default();

    let matching_checks: Vec<_> = shared_original_checks
        .iter()
        .filter_map(|entry| {
            if entry
                .spec
                .scriptRef
                .as_ref()
                .is_some_and(|s| *s == script_name)
            {
                Some(entry.value().clone())
            } else {
                None
            }
        })
        .collect();

    let object_refs: Vec<ObjectRef<Check>> = matching_checks
        .iter()
        .map(|check| ObjectRef::from(check.as_ref()))
        .collect();

    object_refs
}

fn map_secret_to_checks(
    script: Secret,
    shared_original_checks: SharedChecks,
) -> Vec<ObjectRef<Check>> {
    let secret_name = script.metadata.name.unwrap_or_default();

    let matching_checks: Vec<_> = shared_original_checks
        .iter()
        .filter_map(|entry| {
            let matching_secrets: Vec<_> = entry
                .value()
                .spec
                .secretRefs
                .as_ref()?
                .iter()
                .filter(|s| s.to_string() == secret_name)
                .collect();

            if !matching_secrets.is_empty() {
                Some(entry.value().clone())
            } else {
                None
            }
        })
        .collect();

    let object_refs: Vec<ObjectRef<Check>> = matching_checks
        .iter()
        .map(|check| ObjectRef::from(check.as_ref()))
        .collect();

    object_refs
}

fn map_channel_to_checks(
    channel: TelegramChannel,
    shared_original_checks: SharedChecks,
) -> Vec<ObjectRef<Check>> {
    let channel_name = channel.metadata.name.unwrap_or_default();

    let matching_checks: Vec<_> = shared_original_checks
        .iter()
        .filter_map(|entry| {
            let matching_channels: Vec<_> = entry
                .value()
                .spec
                .telegramChannelRefs
                .as_ref()?
                .iter()
                .filter(|s| s.to_string() == channel_name)
                .collect();

            if !matching_channels.is_empty() {
                Some(entry.value().clone())
            } else {
                None
            }
        })
        .collect();

    let object_refs: Vec<ObjectRef<Check>> = matching_checks
        .iter()
        .map(|check| ObjectRef::from(check.as_ref()))
        .collect();

    object_refs
}

fn map_group_to_checks(
    group: CheckGroup,
    shared_original_checks: SharedChecks,
) -> Vec<ObjectRef<Check>> {
    let group_name = group.metadata.name.unwrap_or_default();

    shared_original_checks
        .iter()
        .filter(|entry| entry.spec.groupRef.as_deref() == Some(group_name.as_str()))
        .map(|entry| ObjectRef::from(entry.value().as_ref()))
        .collect()
}
