//! Coturn Redis final-allocation events → durable local outbox → liveman.
//! Pub/Sub gaps cannot be recovered by Redis: scopes without observations stay
//! pending, and the collector reports reconnects rather than inventing zeroes.
use super::CoturnSnapshot;
use anyhow::{Context as _, Result, ensure};
use futures_util::StreamExt;
use live777_usage::{Record, now_ms, wal::Wal};
use serde_json::Value;
use std::collections::HashMap;

/// Companion configuration (the `coturn-usage` binary takes CLI flags).
#[derive(Clone, Debug)]
pub struct Config {
    /// Redis endpoint of Coturn's redis-statsdb.
    pub redis_url: String,
    /// Stable identity of the Coturn process lifetime: keep it across
    /// companion restarts, change it when Coturn restarts.
    pub instance_id: String,
    /// Configured Coturn provider id on liveman (`[[usage.turns]]`).
    pub provider_id: String,
    /// Local durable outbox (append-only WAL directory).
    pub database: String,
    /// liveman base URL.
    pub liveman_url: String,
    /// Operator token sent as Bearer.
    pub liveman_token: String,
}

fn required(name: &str, value: &str) -> Result<String> {
    ensure!(!value.is_empty(), "{name} is required");
    Ok(value.to_string())
}

/// A standalone companion process. Instance identity must change with Coturn,
/// but survive collector restarts; use a Pod UID plus Coturn restart generation.
pub async fn run(cfg: Config) -> Result<()> {
    let redis_url = required("redis_url", &cfg.redis_url)?;
    let instance = required("instance_id", &cfg.instance_id)?;
    let provider = required("provider_id", &cfg.provider_id)?;
    let upstream = required("liveman_url", &cfg.liveman_url)?;
    let token = required("liveman_token", &cfg.liveman_token)?;
    let db = Wal::open(required("database", &cfg.database)?)?;
    // Allocation snapshots live in memory; the outbox is replayed once at
    // startup, so per-event lookups never rescan the journal.
    let mut snapshots: HashMap<String, CoturnSnapshot> = db
        .fold_all()
        .await?
        .into_iter()
        .map(|record| {
            let snapshot: CoturnSnapshot = serde_json::from_value(record.provider_usage.clone())
                .context("invalid outbox snapshot")?;
            Ok((record.id, snapshot))
        })
        .collect::<Result<_>>()?;
    let sender_db = db.clone();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    tokio::spawn(async move {
        loop {
            if deliver(&sender_db, &client, &upstream, &token)
                .await
                .is_err()
            {
                tracing::warn!("Coturn usage delivery failed; durable outbox will retry");
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    });
    loop {
        let result = async {
            let client = redis::Client::open(redis_url.as_str())?;
            let mut pubsub = client.get_async_pubsub().await?;
            // These are authoritative cumulative totals. Periodic /traffic
            // messages are interval deltas and must NEVER be treated as totals.
            pubsub
                .psubscribe("turn/*/allocation/*/total_traffic*")
                .await?;
            let mut messages = pubsub.on_message();
            while let Some(message) = messages.next().await {
                let channel = message.get_channel_name();
                let payload: String = message.get_payload()?;
                if let Some(snapshot) =
                    parse(&mut snapshots, &provider, &instance, channel, &payload)?
                {
                    let record = Record {
                        id: format!("{}:{}:{}", provider, instance, snapshot.allocation_id),
                        revision: snapshot.revision,
                        provider: provider.clone(),
                        provider_usage: serde_json::to_value(&snapshot)?,
                        ..Default::default()
                    };
                    db.append(vec![record]).await?;
                }
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if result.is_err() {
            tracing::warn!("Coturn usage source disconnected; Pub/Sub gaps are not recoverable");
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}
/// Upload one page of outbox snapshots as a single batch; the cursor only
/// advances after the batch is accepted.
async fn deliver(db: &Wal, client: &reqwest::Client, url: &str, token: &str) -> Result<()> {
    let page = db.page(db.cursor("delivered").await?, 256).await?;
    if page.records.is_empty() {
        return Ok(());
    }
    let snapshots: Vec<Value> = page
        .records
        .iter()
        .map(|record| record.provider_usage.clone())
        .collect();
    let response = client
        .post(format!(
            "{}/api/usage/turn/coturn",
            url.trim_end_matches('/')
        ))
        .bearer_auth(token)
        .json(&snapshots)
        .send()
        .await?;
    ensure!(response.status().is_success(), "collector upload rejected");
    // Persist the delivered cursor first, then reclaim fully acknowledged
    // segments. If pruning fails, replay remains safe and the next poll retries.
    db.set_state("delivered", &page.cursor.to_string()).await?;
    db.truncate(page.cursor).await?;
    Ok(())
}
fn parse(
    snapshots: &mut HashMap<String, CoturnSnapshot>,
    provider: &str,
    instance: &str,
    channel: &str,
    payload: &str,
) -> Result<Option<CoturnSnapshot>> {
    let parts: Vec<_> = channel.split('/').collect();
    let Some(user_index) = parts.iter().position(|p| *p == "user") else {
        return Ok(None);
    };
    let username = *parts.get(user_index + 1).context("missing username")?;
    let Some((_, scope)) = username.split_once(':') else {
        return Ok(None);
    };
    if parts.get(user_index + 2) != Some(&"allocation") {
        return Ok(None);
    }
    let allocation = *parts.get(user_index + 3).context("missing allocation")?;
    if parts.get(user_index + 4) != Some(&"total_traffic") {
        return Ok(None);
    }
    let peer = parts.get(user_index + 5) == Some(&"peer");
    let mut received = None;
    let mut sent = None;
    for field in payload.split(',') {
        if let Some((k, v)) = field.trim().split_once('=') {
            match k {
                "rcvb" => received = Some(v.parse::<u64>()?),
                "sentb" => sent = Some(v.parse::<u64>()?),
                _ => {}
            }
        }
    }
    let received = received.context("missing received bytes")?;
    let sent = sent.context("missing sent bytes")?;
    let id = format!("{provider}:{instance}:{allocation}");
    let mut snapshot = match snapshots.get(&id) {
        Some(previous) => previous.clone(),
        None => CoturnSnapshot {
            provider_id: provider.into(),
            scope_id: scope.into(),
            instance_id: instance.into(),
            allocation_id: allocation.into(),
            revision: 0,
            started_at_ms: now_ms(),
            observed_at_ms: now_ms(),
            finished: true,
            complete: false,
            client_ingress_bytes: None,
            client_egress_bytes: None,
            peer_ingress_bytes: None,
            peer_egress_bytes: None,
        },
    };
    snapshot.revision += 1;
    snapshot.observed_at_ms = now_ms();
    if peer {
        snapshot.peer_ingress_bytes = Some(received);
        snapshot.peer_egress_bytes = Some(sent);
    } else {
        snapshot.client_ingress_bytes = Some(received);
        snapshot.client_egress_bytes = Some(sent);
    }
    snapshot.complete =
        snapshot.client_ingress_bytes.is_some() && snapshot.peer_ingress_bytes.is_some();
    snapshots.insert(id, snapshot.clone());
    Ok(Some(snapshot))
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, http::StatusCode, routing::post};

    async fn receiver(status: StatusCode) -> (String, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new().route(
            "/api/usage/turn/coturn",
            post(move || async move { (status, Json(serde_json::json!({}))) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), task)
    }

    #[tokio::test]
    async fn durable_delivery_advances_cursor_only_after_success() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Wal::open(tmp.path()).unwrap();
        db.append(vec![Record {
            id: "relay:instance:allocation".into(),
            revision: 1,
            provider_usage: serde_json::json!({"scopeId":"scope"}),
            ..Default::default()
        }])
        .await
        .unwrap();
        let client = reqwest::Client::new();
        let (url, task) = receiver(StatusCode::BAD_REQUEST).await;
        assert!(deliver(&db, &client, &url, "test-token").await.is_err());
        assert_eq!(db.cursor("delivered").await.unwrap(), 0);
        task.abort();

        let (url, task) = receiver(StatusCode::NO_CONTENT).await;
        deliver(&db, &client, &url, "test-token").await.unwrap();
        assert_eq!(db.cursor("delivered").await.unwrap(), 1);
        task.abort();
        deliver(&db, &client, &url, "test-token").await.unwrap();
        assert_eq!(db.cursor("delivered").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn successful_delivery_reclaims_acknowledged_segments() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Wal::open_with(tmp.path(), 64, 64).unwrap();
        db.append(
            (0..4)
                .map(|i| Record {
                    id: format!("relay:instance:allocation-{i}"),
                    revision: 1,
                    provider_usage: serde_json::json!({
                        "scopeId": "scope",
                        "padding": "x".repeat(100)
                    }),
                    ..Default::default()
                })
                .collect(),
        )
        .await
        .unwrap();
        let segment_count = || {
            std::fs::read_dir(tmp.path())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with("seg-") && name.ends_with(".log"))
                })
                .count()
        };
        assert!(segment_count() > 1);

        let client = reqwest::Client::new();
        let (url, task) = receiver(StatusCode::NO_CONTENT).await;
        deliver(&db, &client, &url, "test-token").await.unwrap();
        assert_eq!(db.cursor("delivered").await.unwrap(), 4);
        assert_eq!(segment_count(), 1);
        task.abort();
    }

    #[test]
    fn ignores_nonallocation_and_nonfinal_channels_and_rejects_bad_payloads() {
        let mut snapshots = HashMap::new();
        for channel in [
            "turn/realm/r/client/123:scope/allocation/a/total_traffic",
            "turn/user/123/allocation/a/traffic",
        ] {
            assert!(
                parse(&mut snapshots, "p", "boot", channel, "rcvb=1,sentb=2")
                    .unwrap()
                    .is_none()
            );
        }
        let channel = "turn/user/123:scope/allocation/a/total_traffic";
        assert!(parse(&mut snapshots, "p", "boot", channel, "rcvb=1,sentb missing").is_err());
        assert!(parse(&mut snapshots, "p", "boot", channel, "rcvb=no,sentb=2").is_err());
        let peer_first = parse(
            &mut snapshots,
            "p",
            "boot",
            &format!("{channel}/peer"),
            "rcvb=3,sentb=4",
        )
        .unwrap()
        .unwrap();
        assert!(!peer_first.complete);
        assert_eq!(peer_first.peer_ingress_bytes, Some(3));
        assert_eq!(peer_first.peer_egress_bytes, Some(4));
    }

    #[test]
    fn merges_both_final_sides_and_replays_without_double_counting() {
        let mut snapshots = HashMap::new();
        let a = parse(
            &mut snapshots,
            "p",
            "boot",
            "turn/realm/r/user/123:scope/allocation/0001/total_traffic",
            "rcvp=1, rcvb=42, sentp=2, sentb=84",
        )
        .unwrap()
        .unwrap();
        assert!(!a.complete);
        assert_eq!(a.client_egress_bytes, Some(84));
        let b = parse(
            &mut snapshots,
            "p",
            "boot",
            "turn/realm/r/user/123:scope/allocation/0001/total_traffic/peer",
            "rcvp=2, rcvb=84, sentp=1, sentb=42",
        )
        .unwrap()
        .unwrap();
        assert!(b.complete);
        assert_eq!(b.client_egress_bytes, Some(84));
        assert_eq!(b.peer_egress_bytes, Some(42));
        assert!(
            parse(
                &mut snapshots,
                "p",
                "boot",
                "turn/user/123:scope/allocation/0001/traffic",
                "rcvb=99, sentb=99"
            )
            .unwrap()
            .is_none()
        );
    }
}
