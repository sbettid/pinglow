//! Keeps one copy of each Script in Redis, so that jobs can reference it by name.

use std::{collections::HashSet, pin::pin, time::Duration};

use futures::StreamExt;
use kube::{
    runtime::{watcher, WatchStreamExt},
    Api, ResourceExt,
};
use log::{error, info};
use pinglow_common::{
    redis::{script_key, SCRIPT_KEY_PREFIX},
    Script, ScriptSpec,
};
use redis::{aio::MultiplexedConnection, Client as RedisClient};

/// Mirrors the Script resources into Redis. Keys are only written when a
/// Script is listed or changes, and removed when it is deleted.
pub async fn sync_scripts(scripts: Api<Script>, redis_client: RedisClient) {
    let mut events = pin!(watcher(scripts, watcher::Config::default()).default_backoff());
    let mut listed = HashSet::new();

    while let Some(event) = events.next().await {
        let event = match event {
            Ok(event) => event,
            Err(e) => {
                error!("Error watching scripts: {e}");
                continue;
            }
        };

        // A lost event would leave an outdated script behind, so retry.
        loop {
            let applied = match redis_client.get_multiplexed_async_connection().await {
                Ok(mut conn) => apply_event(&mut conn, &event, &mut listed).await,
                Err(e) => Err(e.into()),
            };
            match applied {
                Ok(()) => break,
                Err(e) => {
                    error!("Error updating scripts in Redis, retrying: {e}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    }
    info!("Script watcher terminated");
}

async fn apply_event(
    conn: &mut MultiplexedConnection,
    event: &watcher::Event<Script>,
    listed: &mut HashSet<String>,
) -> anyhow::Result<()> {
    match event {
        watcher::Event::Init => listed.clear(),
        watcher::Event::InitApply(script) => {
            store_script(conn, &script.name_any(), &script.spec).await?;
            listed.insert(script_key(&script.name_any()));
        }
        // Drop the scripts deleted while we were not watching
        watcher::Event::InitDone => remove_unlisted_scripts(conn, listed).await?,
        watcher::Event::Apply(script) => {
            store_script(conn, &script.name_any(), &script.spec).await?
        }
        watcher::Event::Delete(script) => {
            redis::cmd("DEL")
                .arg(script_key(&script.name_any()))
                .query_async::<()>(conn)
                .await?
        }
    }
    Ok(())
}

async fn store_script(
    conn: &mut MultiplexedConnection,
    name: &str,
    script: &ScriptSpec,
) -> anyhow::Result<()> {
    redis::cmd("SET")
        .arg(script_key(name))
        .arg(serde_json::to_string(script)?)
        .query_async::<()>(conn)
        .await?;
    Ok(())
}

/// Restores a script that Redis does not have, never overwriting an existing one.
pub(crate) async fn store_script_if_missing(
    conn: &mut MultiplexedConnection,
    name: &str,
    script: &ScriptSpec,
) -> anyhow::Result<()> {
    redis::cmd("SET")
        .arg(script_key(name))
        .arg(serde_json::to_string(script)?)
        .arg("NX")
        .query_async::<()>(conn)
        .await?;
    Ok(())
}

async fn remove_unlisted_scripts(
    conn: &mut MultiplexedConnection,
    listed: &HashSet<String>,
) -> anyhow::Result<()> {
    let mut cursor = 0u64;
    loop {
        let (next, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(format!("{SCRIPT_KEY_PREFIX}*"))
            .query_async(conn)
            .await?;
        for key in keys.iter().filter(|key| !listed.contains(*key)) {
            redis::cmd("DEL").arg(key).query_async::<()>(conn).await?;
        }
        if next == 0 {
            return Ok(());
        }
        cursor = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::enqueue_check;
    use pinglow_common::{redis::resolve_script, PinglowCheck};
    use std::sync::Arc;

    async fn test_connection(db: u8) -> Option<MultiplexedConnection> {
        let url = std::env::var("REDIS_TEST_URL").ok()?;
        let client = RedisClient::open(format!("{url}/{db}")).unwrap();
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        redis::cmd("FLUSHDB")
            .query_async::<()>(&mut conn)
            .await
            .unwrap();
        Some(conn)
    }

    fn script(name: &str, content: &str) -> Script {
        Script::new(
            name,
            ScriptSpec {
                content: content.to_owned(),
                python_requirements: None,
            },
        )
    }

    async fn stored(conn: &mut MultiplexedConnection, name: &str) -> Option<String> {
        let value: Option<String> = redis::cmd("GET")
            .arg(script_key(name))
            .query_async(conn)
            .await
            .unwrap();
        value.map(|v| serde_json::from_str::<ScriptSpec>(&v).unwrap().content)
    }

    #[tokio::test]
    async fn script_events_create_update_and_delete_the_key() {
        let Some(mut conn) = test_connection(5).await else {
            return;
        };
        let mut listed = HashSet::new();
        store_script(&mut conn, "orphan", &script("orphan", "old").spec)
            .await
            .unwrap();

        for event in [
            watcher::Event::Init,
            watcher::Event::InitApply(script("a", "v1")),
            watcher::Event::InitDone,
        ] {
            apply_event(&mut conn, &event, &mut listed).await.unwrap();
        }
        assert_eq!(stored(&mut conn, "a").await.as_deref(), Some("v1"));
        assert_eq!(stored(&mut conn, "orphan").await, None);

        let update = watcher::Event::Apply(script("a", "v2"));
        apply_event(&mut conn, &update, &mut listed).await.unwrap();
        assert_eq!(stored(&mut conn, "a").await.as_deref(), Some("v2"));

        let delete = watcher::Event::Delete(script("a", "v2"));
        apply_event(&mut conn, &delete, &mut listed).await.unwrap();
        assert_eq!(stored(&mut conn, "a").await, None);
    }

    #[tokio::test]
    async fn queued_jobs_reference_the_script_instead_of_embedding_it() {
        let Some(mut conn) = test_connection(6).await else {
            return;
        };
        let check: Arc<PinglowCheck> = Arc::new(
            serde_json::from_value(serde_json::json!({
                "passive": false,
                "check_name": "c",
                "script_ref": "a",
                "script": { "content": "echo hello" },
                "telegram_channels": []
            }))
            .unwrap(),
        );
        // What the watcher stored must not be overwritten by an enqueue
        store_script(&mut conn, "a", &script("a", "echo stored").spec)
            .await
            .unwrap();

        enqueue_check(&mut conn, &check, 100).await.unwrap();

        let entries: Vec<(String, Vec<(String, String)>)> = redis::cmd("XRANGE")
            .arg(&["pinglow:checks", "-", "+"])
            .query_async(&mut conn)
            .await
            .unwrap();
        let payload = &entries[0].1[0].1;
        assert!(!payload.contains("echo"));
        let mut queued: PinglowCheck = serde_json::from_str(payload).unwrap();
        resolve_script(&mut conn, &mut queued).await.unwrap();
        assert_eq!(queued.script.unwrap().content, "echo stored");

        // A missing key is restored on the next enqueue
        redis::cmd("DEL")
            .arg(script_key("a"))
            .query_async::<()>(&mut conn)
            .await
            .unwrap();
        enqueue_check(&mut conn, &check, 100).await.unwrap();
        assert_eq!(stored(&mut conn, "a").await.as_deref(), Some("echo hello"));
    }
}
