use std::collections::HashMap;

use redis::{Client as RedisClient, RedisError, Value};

use crate::PinglowCheck;

pub fn redis_client() -> Result<RedisClient, RedisError> {
    let host = std::env::var("REDIS_HOST").expect("REDIS_HOST must be set");
    let password = std::env::var("REDIS_PASSWORD").expect("REDIS_PASSWORD must be set");
    let username = std::env::var("REDIS_USERNAME").ok();
    RedisClient::open(redis_url(&host, username.as_deref(), &password))
}

fn redis_url(host: &str, username: Option<&str>, password: &str) -> String {
    let password = urlencoding::encode(password);
    match username {
        Some(username) => format!(
            "redis://{}:{}@{host}:6379",
            urlencoding::encode(username),
            password
        ),
        None => format!("redis://:{password}@{host}:6379"),
    }
}

pub const DEFAULT_STREAM_MAX_LEN: usize = 10_000;

/// Approximate maximum number of entries in each stream, from REDIS_STREAM_MAX_LEN.
pub fn stream_max_len_from_env() -> usize {
    std::env::var("REDIS_STREAM_MAX_LEN")
        .map(|value| {
            value
                .parse()
                .expect("REDIS_STREAM_MAX_LEN must be a number")
        })
        .unwrap_or(DEFAULT_STREAM_MAX_LEN)
}

/// Appends a serialized check result to the capped results stream.
pub async fn publish_result(
    conn: &mut redis::aio::MultiplexedConnection,
    payload: &str,
    max_len: usize,
) -> Result<(), RedisError> {
    redis::cmd("XADD")
        .arg("pinglow:results")
        .arg("MAXLEN")
        .arg("~")
        .arg(max_len)
        .arg("*")
        .arg("payload")
        .arg(payload)
        .query_async(conn)
        .await
}

pub const SCRIPT_KEY_PREFIX: &str = "pinglow:script:";

pub fn script_key(name: &str) -> String {
    format!("{SCRIPT_KEY_PREFIX}{name}")
}

/// Loads the script referenced by a queued check. If Redis does not have it,
/// the check is left without a script and execution reports an error.
/// Jobs queued before the upgrade embed their script and are left untouched.
pub async fn resolve_script(
    conn: &mut redis::aio::MultiplexedConnection,
    check: &mut PinglowCheck,
) -> Result<(), RedisError> {
    if check.script.is_some() {
        return Ok(());
    }
    let Some(name) = &check.script_ref else {
        return Ok(());
    };
    let stored: Option<String> = redis::cmd("GET")
        .arg(script_key(name))
        .query_async(conn)
        .await?;
    check.script = stored.and_then(|script| {
        serde_json::from_str(&script)
            .map_err(|e| log::error!("Invalid script '{name}' in Redis: {e}"))
            .ok()
    });
    Ok(())
}

pub fn check_stream_for_target(run_on: &str) -> Option<String> {
    if run_on == "cluster" {
        return Some("pinglow:checks".to_owned());
    }

    let target = run_on.strip_prefix("agent/")?;
    if target.is_empty()
        || !target
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    Some(format!("pinglow:checks:agent:{target}"))
}

/// Acknowledges a processed stream entry and removes it from the stream
/// (Redis 8.2+). Returns false if the entry was no longer there.
pub async fn ack_and_delete(
    conn: &mut redis::aio::MultiplexedConnection,
    stream: &str,
    group: &str,
    id: &str,
) -> Result<bool, RedisError> {
    let replies: Vec<i64> = redis::cmd("XACKDEL")
        .arg(stream)
        .arg(group)
        .arg("IDS")
        .arg(1)
        .arg(id)
        .query_async(conn)
        .await?;
    Ok(replies.first() == Some(&1))
}

pub async fn init_streams(conn: &mut redis::aio::MultiplexedConnection) {
    // Tasks stream
    let _: Result<(), _> = redis::cmd("XGROUP")
        .arg("CREATE")
        .arg("pinglow:checks")
        .arg("workers")
        .arg("0")
        .arg("MKSTREAM")
        .query_async(conn)
        .await;

    // Results stream
    let _: Result<(), _> = redis::cmd("XGROUP")
        .arg("CREATE")
        .arg("pinglow:results")
        .arg("controller")
        .arg("0")
        .arg("MKSTREAM")
        .query_async(conn)
        .await;
}

pub fn parse_stream_payload(value: Value) -> Option<(String, HashMap<String, String>)> {
    let Value::Array(streams) = value else {
        return None;
    };

    // Only one stream expected
    let Value::Array(stream) = streams.into_iter().next()? else {
        return None;
    };

    // stream = [stream_name, entries]
    let entries = stream.into_iter().nth(1)?;

    let Value::Array(entries) = entries else {
        return None;
    };
    let Value::Array(entry) = entries.into_iter().next()? else {
        return None;
    };

    // entry = [id, fields]

    let Value::BulkString(id_bytes) = entry.first()? else {
        return None;
    };
    let id = String::from_utf8_lossy(id_bytes).into();

    let Value::Array(fields) = entry.into_iter().nth(1)? else {
        return None;
    };

    let mut map = HashMap::new();
    let mut it = fields.into_iter();

    while let (Some(Value::BulkString(k)), Some(Value::BulkString(v))) = (it.next(), it.next()) {
        map.insert(
            String::from_utf8_lossy(&k).into(),
            String::from_utf8_lossy(&v).into(),
        );
    }

    Some((id, map))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redis_url_supports_acl_credentials_and_reserved_characters() {
        let client = RedisClient::open(redis_url(
            "redis.local",
            Some("pinglow-runner"),
            "p@ss:/word",
        ))
        .unwrap();
        let credentials = client.get_connection_info().redis_settings();

        assert_eq!(credentials.username(), Some("pinglow-runner"));
        assert_eq!(credentials.password(), Some("p@ss:/word"));
    }

    #[test]
    fn redis_url_keeps_default_user_compatibility() {
        assert_eq!(
            redis_url("redis.local", None, "password"),
            "redis://:password@redis.local:6379"
        );
    }

    fn bulk(value: &str) -> Value {
        Value::BulkString(value.as_bytes().to_vec())
    }

    #[test]
    fn parses_first_stream_entry_and_fields() {
        let value = Value::Array(vec![Value::Array(vec![
            bulk("pinglow:checks"),
            Value::Array(vec![Value::Array(vec![
                bulk("1712345678901-0"),
                Value::Array(vec![bulk("payload"), bulk("{\"check_name\":\"test\"}")]),
            ])]),
        ])]);

        let (id, fields) = parse_stream_payload(value).unwrap();

        assert_eq!(id, "1712345678901-0");
        assert_eq!(
            fields.get("payload").map(String::as_str),
            Some("{\"check_name\":\"test\"}")
        );
    }

    #[test]
    fn returns_none_for_empty_or_malformed_stream_response() {
        assert_eq!(parse_stream_payload(Value::Array(vec![])), None);
        assert_eq!(
            parse_stream_payload(Value::Array(vec![Value::SimpleString(
                "unexpected".to_owned()
            )])),
            None
        );
    }

    #[test]
    fn ignores_incomplete_trailing_field_pair() {
        let value = Value::Array(vec![Value::Array(vec![
            bulk("pinglow:checks"),
            Value::Array(vec![Value::Array(vec![
                bulk("1-0"),
                Value::Array(vec![bulk("payload"), bulk("serialized"), bulk("orphan")]),
            ])]),
        ])]);

        let (id, fields) = parse_stream_payload(value).unwrap();

        assert_eq!(id, "1-0");
        assert_eq!(fields.len(), 1);
        assert_eq!(
            fields.get("payload").map(String::as_str),
            Some("serialized")
        );
    }

    #[tokio::test]
    async fn ack_and_delete_removes_the_entry_and_its_pending_reference() {
        let Ok(url) = std::env::var("REDIS_TEST_URL") else {
            return;
        };
        let client = RedisClient::open(format!("{url}/3")).unwrap();
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        redis::cmd("FLUSHDB")
            .query_async::<()>(&mut conn)
            .await
            .unwrap();
        init_streams(&mut conn).await;
        let id: String = redis::cmd("XADD")
            .arg(&["pinglow:checks", "*", "payload", "{}"])
            .query_async(&mut conn)
            .await
            .unwrap();
        redis::cmd("XREADGROUP")
            .arg(&["GROUP", "workers", "w", "STREAMS", "pinglow:checks", ">"])
            .query_async::<()>(&mut conn)
            .await
            .unwrap();

        assert!(ack_and_delete(&mut conn, "pinglow:checks", "workers", &id)
            .await
            .unwrap());

        let length: usize = redis::cmd("XLEN")
            .arg("pinglow:checks")
            .query_async(&mut conn)
            .await
            .unwrap();
        let pending: Vec<redis::Value> = redis::cmd("XPENDING")
            .arg(&["pinglow:checks", "workers", "-", "+", "10"])
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(length, 0);
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn published_results_are_capped() {
        let Ok(url) = std::env::var("REDIS_TEST_URL") else {
            return;
        };
        let client = RedisClient::open(format!("{url}/4")).unwrap();
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        redis::cmd("FLUSHDB")
            .query_async::<()>(&mut conn)
            .await
            .unwrap();

        for _ in 0..500 {
            publish_result(&mut conn, "{}", 10).await.unwrap();
        }

        // "~" trims whole internal nodes (100 entries by default).
        let length: usize = redis::cmd("XLEN")
            .arg("pinglow:results")
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!(length <= 110, "stream holds {length} entries");
    }

    #[test]
    fn routes_only_valid_execution_targets() {
        assert_eq!(
            check_stream_for_target("cluster").as_deref(),
            Some("pinglow:checks")
        );
        assert_eq!(
            check_stream_for_target("agent/nas-1").as_deref(),
            Some("pinglow:checks:agent:nas-1")
        );
        assert_eq!(check_stream_for_target("agent/"), None);
        assert_eq!(check_stream_for_target("agent/nas_1"), None);
        assert_eq!(check_stream_for_target("other"), None);
    }
}
