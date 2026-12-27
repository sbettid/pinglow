use std::env;

#[derive(Debug, Clone)]
pub struct PinglowConfig {
    pub target_namespace: String,
    pub node_credentials_namespace: String,
    pub node_monitoring_enabled: bool,
    pub node_agent_namespace: String,
    pub node_agent_service_account: String,
    pub node_agent_daemonset: String,
    pub node_enrollment_audience: String,
    pub node_monitoring_checks: Vec<String>,
    pub node_cluster_checks: bool,
    pub node_key_ttl_hours: u64,
    pub db: String,
    pub db_host: String,
    pub db_user: String,
    pub db_user_password: String,
    pub redis_password: String,
    pub redis_stream_max_len: usize,
    pub db_retention_check_results: String,
    pub db_retention_perf_data: String,
    pub oidc: Option<OidcConfig>,
    pub oidc_cookie_secure: bool,
    pub stale_grace_seconds: u64,
}

#[derive(Debug, Clone)]
pub struct OidcConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    pub redirect_url: String,
    pub extra_ca_cert_path: Option<String>,
    pub groups_claim: String,
}

/**
 * This function parses the environment variables and returns a configuration
 */
pub fn get_config_from_env() -> PinglowConfig {
    PinglowConfig {
        target_namespace: env::var("NAMESPACE").unwrap_or("pinglow".to_string()),
        node_credentials_namespace: env::var("NODE_CREDENTIALS_NAMESPACE")
            .unwrap_or("pinglow-node-credentials".to_string()),
        node_monitoring_enabled: env::var("NODE_MONITORING_ENABLED")
            .map(|value| value == "true")
            .unwrap_or(false),
        node_agent_namespace: env::var("NODE_AGENT_NAMESPACE")
            .unwrap_or("pinglow".to_string()),
        node_agent_service_account: env::var("NODE_AGENT_SERVICE_ACCOUNT")
            .unwrap_or("pinglow-node-agent".to_string()),
        node_agent_daemonset: env::var("NODE_AGENT_DAEMONSET")
            .unwrap_or("pinglow-node-agent".to_string()),
        node_enrollment_audience: env::var("NODE_ENROLLMENT_AUDIENCE")
            .unwrap_or("pinglow-node-agent".to_string()),
        node_cluster_checks: env::var("NODE_CLUSTER_CHECKS_ENABLED")
            .map(|value| value == "true")
            .unwrap_or(false),
        node_key_ttl_hours: env::var("NODE_KEY_TTL_HOURS")
            .map(|value| value.parse().expect("NODE_KEY_TTL_HOURS must be an integer"))
            .unwrap_or(24),
        node_monitoring_checks: env::var("NODE_MONITORING_CHECKS")
            .map(|value| {
                serde_json::from_str(&value)
                    .expect("NODE_MONITORING_CHECKS must be a JSON array of strings")
            })
            .unwrap_or_default(),
        db: env::var("DB").unwrap_or("pinglow".to_string()),
        db_host: env::var("DB_HOST").unwrap_or("localhost".to_string()),
        db_user: env::var("DB_USER").expect("The variable DB_USER must be set"),
        db_user_password: env::var("DB_USER_PASSWORD")
            .expect("The variable DB_USER_PASSWORD must be set"),
        redis_password: env::var("REDIS_PASSWORD").expect("Redis password must be set"),
        redis_stream_max_len: env::var("REDIS_STREAM_MAX_LEN")
            .map(|value| value.parse::<usize>().expect("REDIS_STREAM_MAX_LEN must be a number"))
            .unwrap_or(100000),
        db_retention_check_results: env::var("DB_RETENTION_CHECK_RESULTS").unwrap_or("7 days".to_string()),
        db_retention_perf_data: env::var("DB_RETENTION_PERF_DATA").unwrap_or("7 days".to_string()),
        oidc: match (env::var("OIDC_ISSUER_URL"), env::var("OIDC_CLIENT_ID"), env::var("OIDC_CLIENT_SECRET"), env::var("OIDC_REDIRECT_URL")) {
            (Ok(issuer), Ok(client_id), Ok(client_secret), Ok(redirect_url)) => Some(OidcConfig {
                issuer,
                client_id,
                client_secret,
                redirect_url,
                extra_ca_cert_path: env::var("OIDC_EXTRA_CA_CERT_PATH").ok(),
                groups_claim: env::var("OIDC_GROUPS_CLAIM").unwrap_or_else(|_| "groups".to_string()),
            }),
            (Err(_), Err(_), Err(_), Err(_)) => None,
            _ => panic!("OIDC configuration requires OIDC_ISSUER_URL, OIDC_CLIENT_ID, OIDC_CLIENT_SECRET, and OIDC_REDIRECT_URL"),
        },
        oidc_cookie_secure: env::var("OIDC_COOKIE_SECURE").map(|value| value != "false").unwrap_or(true),
        stale_grace_seconds: env::var("STALE_CHECK_GRACE_SECONDS")
            .map(|value| value.parse::<u64>().expect("STALE_CHECK_GRACE_SECONDS must be a number"))
            .unwrap_or(60),
    }
}
