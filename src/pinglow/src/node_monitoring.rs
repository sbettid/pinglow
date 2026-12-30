use std::time::Duration;

use k8s_openapi::{
    api::core::v1::{Node, Secret},
    apimachinery::pkg::apis::meta::v1::OwnerReference,
};
use kube::{
    api::{ListParams, Patch, PatchParams},
    Api, Client, Resource,
};
use log::{error, info, warn};
use pinglow_common::{BuiltinCollector, UserRole};

use crate::{
    auth::NODE_NAME_ANNOTATION,
    check::{Check, CheckGroup, CheckGroupSpec, CheckSpec},
    config::PinglowConfig,
};
use pinglow_common::ApiKeyBinding;

pub(crate) fn resource_name(node: &str) -> String {
    let mut name = node
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    while name.contains("--") {
        name = name.replace("--", "-");
    }
    name.trim_matches('-').to_string()
}

/// Targets that more than one node name maps to, such as `a.b` and `a-b`.
fn shared_targets<'a>(
    node_names: impl Iterator<Item = &'a str>,
) -> std::collections::HashSet<String> {
    let mut seen = std::collections::HashSet::new();
    node_names
        .map(resource_name)
        .filter(|target| !seen.insert(target.clone()))
        .collect()
}

fn collector_name(collector: &BuiltinCollector) -> &'static str {
    match collector {
        BuiltinCollector::Ping { .. } => "ping",
        BuiltinCollector::Http { .. } => "http",
        BuiltinCollector::Disk { .. } => "disk",
        BuiltinCollector::Memory { .. } => "memory",
        BuiltinCollector::Load { .. } => "load",
    }
}

fn node_check(
    config: &PinglowConfig,
    node_name: &str,
    target: &str,
    group_name: &str,
    collector: &BuiltinCollector,
    interval: u64,
    owners: Option<Vec<OwnerReference>>,
) -> Check {
    let mut check = Check::new(
        &format!("{target}-{}", collector_name(collector)),
        CheckSpec {
            groupRef: Some(group_name.to_string()),
            scriptRef: None,
            collector: Some(collector.clone()),
            runOn: Some(format!("agent/{target}")),
            interval: Some(interval),
            secretRefs: None,
            telegramChannelRefs: None,
            muteNotifications: None,
            muteNotificationsUntil: None,
            notificationFailureThreshold: None,
            notificationStaleThreshold: None,
            notificationRecoveryThreshold: None,
            notificationFlappingThreshold: None,
            passive: false,
        },
    );
    check.metadata.owner_references = owners;
    check.metadata.namespace = Some(config.target_namespace.clone());
    check.metadata.labels = Some(
        [
            ("pinglow.io/node-monitoring".to_string(), "true".to_string()),
            ("pinglow.io/node".to_string(), node_name.to_string()),
        ]
        .into_iter()
        .collect(),
    );
    check
}

pub async fn run(config: PinglowConfig) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if !config.node_monitoring_enabled {
        return Ok(());
    }
    let client = Client::try_default().await?;
    let mut collectors: Vec<BuiltinCollector> = serde_json::from_str(
        &std::env::var("NODE_MONITORING_COLLECTORS").unwrap_or_else(|_| "[]".to_string()),
    )
    .map_err(|error| format!("invalid NODE_MONITORING_COLLECTORS: {error}"))?;

    collectors.retain(|collector| {
        let supported = matches!(
            collector,
            BuiltinCollector::Disk { .. }
                | BuiltinCollector::Memory { .. }
                | BuiltinCollector::Load { .. }
        );
        if !supported {
            warn!(
                "Ignoring unsupported automatic collector: {}",
                collector_name(collector)
            );
        }
        supported
    });

    let interval: u64 = match std::env::var("NODE_MONITORING_INTERVAL") {
        Ok(value) => value
            .parse()
            .map_err(|error| format!("invalid NODE_MONITORING_INTERVAL '{value}': {error}"))?,
        Err(_) => 60,
    };

    loop {
        if let Err(error) = reconcile_once(&client, &config, &collectors, interval).await {
            error!("Node monitoring reconciliation failed: {error}");
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

fn key_expired(created_at: i64, now: i64, ttl_hours: u64) -> bool {
    let ttl_seconds = i64::try_from(ttl_hours.saturating_mul(3600)).unwrap_or(i64::MAX);
    ttl_hours > 0 && now.saturating_sub(created_at) >= ttl_seconds
}

/// Deletes an old key Secret. The API key controller owns it and creates a new one.
async fn rotate_expired_key(
    client: &Client,
    config: &PinglowConfig,
    secret_name: &str,
) -> Result<(), kube::Error> {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), &config.node_credentials_namespace);
    let Some(secret) = secrets.get_opt(secret_name).await? else {
        return Ok(());
    };
    let expired = secret.metadata.creation_timestamp.is_some_and(|created| {
        key_expired(
            created.0.as_second(),
            chrono::Utc::now().timestamp(),
            config.node_key_ttl_hours,
        )
    });
    if expired {
        secrets.delete(secret_name, &Default::default()).await?;
        info!("Rotating node API key {secret_name}");
    }
    Ok(())
}

async fn reconcile_once(
    client: &Client,
    config: &PinglowConfig,
    collectors: &[BuiltinCollector],
    interval: u64,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let nodes: Api<Node> = Api::all(client.clone());
    let node_list = nodes.list(&ListParams::default()).await?;

    let mut failed = 0;
    let shared = shared_targets(
        node_list
            .items
            .iter()
            .filter_map(|node| node.metadata.name.as_deref()),
    );
    for node in &node_list.items {
        if let Some(name) = node.metadata.name.as_deref() {
            if shared.contains(&resource_name(name)) {
                error!("Node {name} is skipped: another node maps to the same agent target");
                failed += 1;
                continue;
            }
        }
        if let Err(error) = reconcile_node(client, config, collectors, interval, node).await {
            let name = node.metadata.name.as_deref().unwrap_or("<unnamed>");
            error!("Node monitoring failed for node {name}: {error}");
            failed += 1;
        }
    }
    info!(
        "Reconciled node monitoring for {} nodes, {failed} failed",
        node_list.items.len()
    );
    Ok(())
}

async fn reconcile_node(
    client: &Client,
    config: &PinglowConfig,
    collectors: &[BuiltinCollector],
    interval: u64,
    node: &Node,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let credential_api: Api<ApiKeyBinding> =
        Api::namespaced(client.clone(), &config.node_credentials_namespace);
    let check_api: Api<Check> = Api::namespaced(client.clone(), &config.target_namespace);
    let group_api: Api<CheckGroup> = Api::namespaced(client.clone(), &config.target_namespace);

    let Some(node_name) = node.metadata.name.clone() else {
        return Ok(());
    };
    let target = resource_name(&node_name);
    if target.is_empty() {
        warn!("Node name cannot be converted to a Pinglow target: {node_name}");
        return Ok(());
    }
    // Kubernetes garbage-collects these objects when the Node is deleted.
    let owners = node.owner_ref(&()).map(|owner| vec![owner]);
    let binding_name = format!("pinglow-node-{target}");
    let binding = ApiKeyBinding::new(
        &binding_name,
        pinglow_common::ApiKeyBindingSpec {
            role: UserRole::Operator,
            secret_name: Some(format!("{binding_name}-api-key")),
            check_groups: None,
            agent_target: None,
            agent_targets: Some(vec![target.clone(), "kube-cluster".to_string()]),
        },
    );
    let mut binding = binding;
    binding.metadata.owner_references = owners.clone();
    binding.metadata.namespace = Some(config.node_credentials_namespace.clone());
    binding.metadata.labels = Some(
        [
            ("pinglow.io/node-monitoring".to_string(), "true".to_string()),
            ("pinglow.io/node".to_string(), node_name.clone()),
        ]
        .into_iter()
        .collect(),
    );
    // Marks the key as a node key, so job dispatch can restrict it.
    binding.metadata.annotations = Some(
        [(NODE_NAME_ANNOTATION.to_string(), node_name.clone())]
            .into_iter()
            .collect(),
    );
    rotate_expired_key(client, config, &format!("{binding_name}-api-key")).await?;
    credential_api
        .patch(
            &binding_name,
            &PatchParams::apply("pinglow-node-monitoring"),
            &Patch::Apply(&binding),
        )
        .await?;

    let group_name = format!("pinglow-node-{target}");

    let mut group = CheckGroup::new(
        &group_name,
        CheckGroupSpec {
            displayName: node_name.clone(),
        },
    );
    group.metadata.owner_references = owners.clone();
    group.metadata.namespace = Some(config.target_namespace.clone());
    group_api
        .patch(
            &group_name,
            &PatchParams::apply("pinglow-node-monitoring"),
            &Patch::Apply(&group),
        )
        .await?;

    for collector in collectors {
        let check = node_check(
            config,
            &node_name,
            &target,
            &group_name,
            collector,
            interval,
            owners.clone(),
        );
        let check_name = check.metadata.name.clone().unwrap_or_default();
        check_api
            .patch(
                &check_name,
                &PatchParams::apply("pinglow-node-monitoring"),
                &Patch::Apply(&check),
            )
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_names_sharing_a_target_are_detected() {
        let shared = shared_targets(["a.b", "a-b", "c"].into_iter());
        assert_eq!(shared.into_iter().collect::<Vec<_>>(), ["a-b"]);
    }

    #[test]
    fn node_names_become_resource_names() {
        assert_eq!(resource_name("Node_A.example--1."), "node-a-example-1");
    }

    #[test]
    fn keys_expire_after_their_ttl_unless_rotation_is_disabled() {
        assert!(!key_expired(0, 3599, 1));
        assert!(key_expired(0, 3600, 1));
        assert!(!key_expired(0, i64::MAX, 0));
    }
}
