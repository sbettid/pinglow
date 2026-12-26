use std::time::Duration;

use k8s_openapi::api::core::v1::Node;
use kube::{
    api::{ListParams, Patch, PatchParams},
    Api, Client,
};
use log::{error, info, warn};
use pinglow_common::{BuiltinCollector, UserRole};

use crate::{
    check::Check,
    check::CheckSpec,
    config::PinglowConfig,
};
use pinglow_common::ApiKeyBinding;

fn resource_name(node: &str) -> String {
    let mut name = node
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '.' { ch.to_ascii_lowercase() } else { '-' })
        .collect::<String>();
    while name.contains("--") {
        name = name.replace("--", "-");
    }
    name.trim_matches(|ch| ch == '-' || ch == '.').to_string()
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

pub async fn run(config: PinglowConfig) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if !config.node_monitoring_enabled {
        return Ok(());
    }
    let client = Client::try_default().await?;
    let collectors: Vec<BuiltinCollector> =
        serde_json::from_str(&std::env::var("NODE_MONITORING_COLLECTORS").unwrap_or_else(|_| "[]".to_string()))
            .unwrap_or_default();
    let interval = std::env::var("NODE_MONITORING_INTERVAL")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(60);

    loop {
        if let Err(error) = reconcile_once(
            &client,
            &config,
            &collectors,
            interval,
        )
        .await
        {
            error!("Node monitoring reconciliation failed: {error}");
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

async fn reconcile_once(
    client: &Client,
    config: &PinglowConfig,
    collectors: &[BuiltinCollector],
    interval: u64,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let nodes: Api<Node> = Api::all(client.clone());
    let node_list = nodes.list(&ListParams::default()).await?;
    let credential_api: Api<ApiKeyBinding> =
        Api::namespaced(client.clone(), &config.node_credentials_namespace);
    let check_api: Api<Check> = Api::namespaced(client.clone(), &config.target_namespace);

    let node_count = node_list.items.len();
    for node in node_list.items {
        let Some(node_name) = node.metadata.name.clone() else { continue };
        let target = resource_name(&node_name);
        if target.is_empty() {
            warn!("Node name cannot be converted to a Pinglow target: {node_name}");
            continue;
        }
        let binding_name = format!("pinglow-node-{target}");
        let binding = ApiKeyBinding::new(
            &binding_name,
            pinglow_common::ApiKeyBindingSpec {
                role: UserRole::Operator,
                secret_name: Some(format!("{binding_name}-api-key")),
                check_groups: None,
                agent_target: None,
                agent_targets: Some(vec![node_name.clone(), "kube-cluster".to_string()]),
            },
        );
        let mut binding = binding;
        binding.metadata.namespace = Some(config.node_credentials_namespace.clone());
        binding.metadata.labels = Some([("pinglow.io/node-monitoring".to_string(), "true".to_string()),
            ("pinglow.io/node".to_string(), node_name.clone())].into_iter().collect());
        credential_api
            .patch(
                &binding_name,
                &PatchParams::apply("pinglow-node-monitoring"),
                &Patch::Apply(&binding),
            )
            .await?;

        for collector in collectors {
            let kind = collector_name(collector);
            let check_name = format!("pinglow-node-{target}-{kind}");
            let mut check = Check::new(
                &check_name,
                CheckSpec {
                    groupRef: None,
                    scriptRef: None,
                    collector: Some(collector.clone()),
                    runOn: Some(format!("agent/{node_name}")),
                    interval: Some(interval),
                    secretRefs: None,
                    telegramChannelRefs: None,
                    muteNotifications: None,
                    muteNotificationsUntil: None,
                    notificationFailureThreshold: None,
                    notificationRecoveryThreshold: None,
                    notificationFlappingThreshold: None,
                    passive: false,
                },
            );
            check.metadata.namespace = Some(config.target_namespace.clone());
            check.metadata.labels = Some([("pinglow.io/node-monitoring".to_string(), "true".to_string()),
                ("pinglow.io/node".to_string(), node_name.clone())].into_iter().collect());
            check_api
                .patch(
                    &check_name,
                    &PatchParams::apply("pinglow-node-monitoring"),
                    &Patch::Apply(&check),
                )
                .await?;
        }
    }
    info!("Reconciled node monitoring for {} nodes", node_count);
    Ok(())
}
