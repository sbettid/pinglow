use std::env;

#[derive(Debug, Clone)]
pub struct PinglowRunnerConfig {
    #[allow(dead_code)]
    pub redis_password: String,
    pub runner_name: String,
    pub checks_base_path: String,
    pub task_claim_idle_ms: u64,
    pub execution_timeout_seconds: u64,
    pub drop_privileges: bool,
    pub max_concurrent_checks: usize,
}

/**
 * This function parses the environment variables and returns a configuration
 */
pub fn get_config_from_env() -> PinglowRunnerConfig {
    PinglowRunnerConfig {
        redis_password: env::var("REDIS_PASSWORD").expect("Redis password must be set"),
        runner_name: env::var("RUNNER_NAME").unwrap_or_else(|_| "runner-unknown".into()),
        checks_base_path: env::var("CHECKS_BASE_PATH")
            .unwrap_or_else(|_| "/home/pinglow-runner/".into()),
        task_claim_idle_ms: env::var("TASK_CLAIM_IDLE_MS")
            .map(|value| value.parse().expect("TASK_CLAIM_IDLE_MS must be a number"))
            .unwrap_or(300000),
        execution_timeout_seconds: env::var("EXECUTION_TIMEOUT_SECONDS")
            .map(|value| {
                value
                    .parse()
                    .expect("EXECUTION_TIMEOUT_SECONDS must be a number")
            })
            .unwrap_or(300),
        drop_privileges: env::var("RUNNER_DROP_PRIVILEGES")
            .map(|value| {
                value
                    .parse()
                    .expect("RUNNER_DROP_PRIVILEGES must be true or false")
            })
            .unwrap_or(true),
        max_concurrent_checks: env::var("MAX_CONCURRENT_CHECKS")
            .map(|value| {
                let max_concurrent_checks = value
                    .parse::<usize>()
                    .expect("MAX_CONCURRENT_CHECKS must be a number");
                assert!(
                    max_concurrent_checks > 0,
                    "MAX_CONCURRENT_CHECKS must be greater than zero"
                );
                max_concurrent_checks
            })
            .unwrap_or(1),
    }
}
