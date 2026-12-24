//! Durable per-peer usage. Sampling is outside the RTP forwarding hot path.
use anyhow::{Result, ensure};
use live777_usage::{PathUsage, Record, now_ms, wal::Wal};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use webrtc::peer_connection::{PeerConnection, RTCStatsReportEntry as Entry, StatsSelector};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub database: Option<String>,
    pub node_id: String,
}
struct Tracked {
    peer: Weak<dyn PeerConnection>,
    record: Record,
}
/// A sampled record awaiting persistence, with its removal flag.
struct Sample {
    id: String,
    record: Record,
    finished: bool,
}
pub(crate) struct Tracker {
    pub journal: Wal,
    node: String,
    boot: String,
    peers: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Tracked>>>>,
}
impl Tracker {
    /// Start tracking with an optional shared tick: when the caller supplies a
    /// stats-tick watcher, checkpoints ride that cadence (the manager's 2 s
    /// stats tick) instead of a private timer — one sampling pipeline feeding
    /// both the metrics and the usage plane.
    pub async fn start(
        cfg: &Config,
        cancel: CancellationToken,
        tick: Option<tokio::sync::watch::Receiver<u64>>,
    ) -> Result<Option<Arc<Self>>> {
        let Some(path) = &cfg.database else {
            return Ok(None);
        };
        ensure!(
            !cfg.node_id.is_empty(),
            "usage.node_id is required when usage is enabled"
        );
        let journal = Wal::open(path)?;
        // Records left active by the previous process lifetime are
        // interrupted, not zero; they close at their last observed time.
        let interrupted = journal
            .fold_all()
            .await?
            .into_iter()
            .filter_map(|mut record| {
                if record.status == "active" {
                    record.status = "interrupted".into();
                    record.completeness = "incomplete".into();
                    record.revision += 1;
                    record.ended_at_ms = Some(record.observed_at_ms);
                    Some(record)
                } else {
                    None
                }
            })
            .collect();
        journal.append(interrupted).await?;
        let tracker = Arc::new(Self {
            journal,
            node: cfg.node_id.clone(),
            boot: uuid::Uuid::new_v4().to_string(),
            peers: Mutex::new(HashMap::new()),
        });
        let weak = Arc::downgrade(&tracker);
        tokio::spawn(async move {
            let mut tick = tick;
            loop {
                match &mut tick {
                    Some(rx) => {
                        tokio::select! {
                            result = rx.changed() => {
                                if result.is_err() {
                                    break;
                                }
                            }
                            _ = cancel.cancelled() => break,
                        }
                    }
                    None => {
                        tokio::select! { _=tokio::time::sleep(Duration::from_secs(2))=>{}, _=cancel.cancelled()=>break }
                    }
                }
                let Some(t) = weak.upgrade() else { break };
                let ids: Vec<_> = t.peers.lock().unwrap().keys().cloned().collect();
                let mut outcomes = Vec::new();
                for id in ids {
                    if let Some(outcome) = t.sample(&id, None).await {
                        outcomes.push(outcome);
                    }
                }
                t.persist(outcomes).await;
            }
        });
        Ok(Some(tracker))
    }
    pub fn track(
        &self,
        id: &str,
        stream: &str,
        role: &str,
        peer: &Arc<dyn PeerConnection>,
        cascade: Option<&crate::forward::message::CascadeInfo>,
    ) {
        let record = Record {
            id: format!("{}:{}:{}", self.node, self.boot, id),
            revision: 0,
            node_id: self.node.clone(),
            boot_id: self.boot.clone(),
            session_id: id.into(),
            stream_id: stream.into(),
            role: role.into(),
            category: "media".into(),
            feature: if cascade.is_some() {
                "cascade"
            } else {
                "media"
            }
            .into(),
            provider: "live777".into(),
            started_at_ms: now_ms(),
            observed_at_ms: now_ms(),
            status: "active".into(),
            completeness: "complete".into(),
            accounting_boundary: "transport-datagrams-no-ip-udp-tcp-headers".into(),
            cascade_source: cascade
                .and_then(|c| c.source_url.as_deref())
                .and_then(node_origin),
            cascade_target: cascade
                .and_then(|c| c.target_url.as_deref())
                .and_then(node_origin),
            ..Default::default()
        };
        self.peers.lock().unwrap().insert(
            id.into(),
            Arc::new(tokio::sync::Mutex::new(Tracked {
                peer: Arc::downgrade(peer),
                record,
            })),
        );
    }
    pub async fn finish(&self, id: &str, reason: &str) {
        if let Some(outcome) = self.sample(id, Some(reason)).await {
            self.persist(vec![outcome]).await;
        }
    }
    /// Persist a checkpoint's outcomes in one batch: the WAL fsyncs once per
    /// append, so per-record imports would scale fsyncs with the peer count.
    async fn persist(&self, outcomes: Vec<Sample>) {
        if outcomes.is_empty() {
            return;
        }
        let records = outcomes.iter().map(|o| o.record.clone()).collect();
        match self.journal.append(records).await {
            Ok(()) => {
                for outcome in outcomes {
                    if outcome.finished {
                        self.peers.lock().unwrap().remove(&outcome.id);
                    }
                }
            }
            Err(_) => {
                tracing::error!("usage checkpoint failed; records retained for retry");
                for outcome in outcomes {
                    let tracked = self.peers.lock().unwrap().get(&outcome.id).cloned();
                    if let Some(tracked) = tracked {
                        let mut t = tracked.lock().await;
                        t.record.status = "active".into();
                        t.record.completeness = "incomplete".into();
                    }
                }
            }
        }
    }
    async fn sample(&self, id: &str, reason: Option<&str>) -> Option<Sample> {
        let tracked = self.peers.lock().unwrap().get(id).cloned()?;
        let mut t = tracked.lock().await;
        if t.record.status != "active" {
            return None;
        }
        let peer = t.peer.upgrade();
        if let Some(peer) = &peer {
            let report = peer
                .get_stats(StatsSelector::None)
                .await
                .unwrap_or_default();
            let mut totals = HashMap::<&str, u64>::new();
            let mut found = false;
            for entry in report.iter() {
                match entry {
                    Entry::Transport(stats) => {
                        found = true;
                        for (key, n) in [
                            (
                                "sfu.transport.ingress.bytes",
                                stats.bytes_received.unwrap_or_default(),
                            ),
                            (
                                "sfu.transport.egress.bytes",
                                stats.bytes_sent.unwrap_or_default(),
                            ),
                            (
                                "sfu.transport.ingress.packets",
                                stats.packets_received.unwrap_or_default(),
                            ),
                            (
                                "sfu.transport.egress.packets",
                                stats.packets_sent.unwrap_or_default(),
                            ),
                        ] {
                            *totals.entry(key).or_default() += n;
                        }
                    }
                    Entry::IceCandidatePair(pair) => {
                        let ingress_bytes = pair.bytes_received.unwrap_or_default();
                        let egress_bytes = pair.bytes_sent.unwrap_or_default();
                        if ingress_bytes == 0 && egress_bytes == 0 {
                            continue;
                        }
                        let candidate = |id: &str| match report.get(id) {
                            Some(Entry::LocalCandidate(c) | Entry::RemoteCandidate(c)) => Some(c),
                            _ => None,
                        };
                        let local = candidate(&pair.local_candidate_id);
                        let remote = candidate(&pair.remote_candidate_id);
                        let mut hash = std::hash::DefaultHasher::new();
                        pair.stats.id.hash(&mut hash);
                        let path_id = format!("{:016x}", hash.finish());
                        let path = PathUsage {
                            id: path_id.clone(),
                            local_type: local
                                .map(|c| c.candidate_type.to_string())
                                .unwrap_or_else(|| "unknown".into()),
                            remote_type: remote
                                .map(|c| c.candidate_type.to_string())
                                .unwrap_or_else(|| "unknown".into()),
                            protocol: local
                                .and_then(|c| c.protocol.clone())
                                .unwrap_or_else(|| "unknown".into()),
                            relay_protocol: local
                                .filter(|c| c.candidate_type.to_string() == "relay")
                                .and_then(|c| c.relay_protocol)
                                .and_then(|protocol| serde_json::to_value(protocol).ok())
                                .and_then(|v| v.as_str().map(str::to_string))
                                .filter(|s| !s.is_empty() && s != "Unspecified"),
                            ingress_bytes,
                            egress_bytes,
                        };
                        match t.record.paths.iter_mut().find(|p| p.id == path_id) {
                            Some(old) => {
                                if path.ingress_bytes < old.ingress_bytes
                                    || path.egress_bytes < old.egress_bytes
                                {
                                    t.record.completeness = "incomplete".into();
                                } else {
                                    *old = path;
                                }
                            }
                            None => t.record.paths.push(path),
                        }
                    }
                    Entry::DataChannel(dc) => {
                        for (key, n) in [
                            (
                                "sfu.datachannel.ingress.payload_bytes",
                                dc.bytes_received.unwrap_or_default(),
                            ),
                            (
                                "sfu.datachannel.egress.payload_bytes",
                                dc.bytes_sent.unwrap_or_default(),
                            ),
                        ] {
                            *totals.entry(key).or_default() += n;
                        }
                    }
                    Entry::InboundRtp(s) => {
                        let v = serde_json::to_value(s).unwrap_or_default();
                        *totals.entry("sfu.rtp.ingress.payload_bytes").or_default() +=
                            v["bytesReceived"].as_u64().unwrap_or(0);
                    }
                    Entry::OutboundRtp(s) => {
                        let v = serde_json::to_value(s).unwrap_or_default();
                        *totals.entry("sfu.rtp.egress.payload_bytes").or_default() +=
                            v["bytesSent"].as_u64().unwrap_or(0);
                    }
                    _ => {}
                }
            }
            if !found {
                t.record.completeness = "incomplete".into();
            }
            for (key, n) in totals {
                let previous = t.record.measurements.get(key).copied().unwrap_or(0);
                if n < previous {
                    t.record.completeness = "incomplete".into();
                }
                t.record.measurements.insert(key.into(), previous.max(n));
            }
        } else {
            t.record.completeness = "incomplete".into();
        }
        t.record.observed_at_ms = now_ms();
        t.record.revision += 1;
        let finished = reason.is_some() || peer.is_none();
        if finished {
            t.record.ended_at_ms = Some(t.record.observed_at_ms);
            t.record.status = reason.unwrap_or("peer_lost").into();
        }
        Some(Sample {
            id: id.into(),
            record: t.record.clone(),
            finished,
        })
    }
    pub async fn shutdown(&self) {
        let ids: Vec<_> = self.peers.lock().unwrap().keys().cloned().collect();
        for id in ids {
            let tracked = self.peers.lock().unwrap().get(&id).cloned();
            if let Some(tracked) = tracked {
                let peer = tracked.lock().await.peer.upgrade();
                if let Some(peer) = peer {
                    let _ = peer.close().await;
                }
            }
            self.finish(&id, "shutdown").await;
        }
    }
}
// Do not persist URL credentials, paths or query strings in cascade metadata.
fn node_origin(url: &str) -> Option<String> {
    let uri: http::Uri = url.parse().ok()?;
    Some(format!(
        "{}://{}",
        uri.scheme_str()?,
        uri.authority()?.as_str().rsplit('@').next()?
    ))
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Query {
    #[serde(default)]
    pub cursor: u64,
    pub limit: Option<usize>,
    /// The consumer's committed cursor: segments fully below it are deleted,
    /// so an acknowledged poll shrinks the journal instead of growing it.
    pub ack: Option<u64>,
    /// Journal generation that the consumer committed this cursor against.
    /// Without it, a stale cursor from a replaced journal could delete the
    /// beginning of the new generation before the consumer detects the swap.
    pub ack_journal_id: Option<String>,
}

async fn apply_ack(journal: &Wal, ack: Option<u64>, ack_journal_id: Option<&str>) -> Result<bool> {
    let Some(ack) = ack else {
        return Ok(false);
    };
    let generation = journal.generation();
    if ack_journal_id != Some(generation.as_str()) {
        // At most one line per generation change and consumer: a consumer
        // still acking a replaced generation is exactly what an operator
        // needs to notice.
        tracing::warn!(
            ack,
            ack_journal_id = ack_journal_id.unwrap_or("<none>"),
            generation = generation.as_str(),
            "usage ack ignored: journal generation mismatch"
        );
        return Ok(false);
    }
    journal.truncate(ack).await?;
    Ok(true)
}
pub(crate) async fn index(
    axum::extract::State(s): axum::extract::State<crate::route::AppState>,
    axum::extract::Query(q): axum::extract::Query<Query>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if s.config.auth.tokens.is_empty() {
        return http::StatusCode::FORBIDDEN.into_response();
    }
    let Some(t) = &s.stream_manager.usage else {
        return http::StatusCode::NOT_FOUND.into_response();
    };
    match t.journal.page(q.cursor, q.limit.unwrap_or(256)).await {
        Ok(page) => {
            if let Err(e) = apply_ack(&t.journal, q.ack, q.ack_journal_id.as_deref()).await {
                tracing::error!("usage wal truncation failed: {e}");
            }
            axum::Json(page).into_response()
        }
        Err(_) => http::StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str) -> Record {
        Record {
            id: id.into(),
            revision: 1,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn ack_is_ignored_for_a_different_journal_generation() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Wal::open_with(dir.path(), 1, 16).unwrap();
        journal
            .append(vec![record("one"), record("two"), record("three")])
            .await
            .unwrap();
        let page = journal.page(0, 16).await.unwrap();
        assert_eq!(page.records.len(), 3);

        assert!(
            !apply_ack(&journal, Some(u64::MAX), Some("old-generation"))
                .await
                .unwrap()
        );
        assert_eq!(journal.page(0, 16).await.unwrap().records.len(), 3);

        assert!(
            apply_ack(&journal, Some(u64::MAX), Some(&page.journal_id))
                .await
                .unwrap()
        );
        assert!(journal.page(0, 16).await.unwrap().records.is_empty());
    }

    #[test]
    fn cascade_origins_strip_credentials_paths_and_invalid_urls() {
        assert_eq!(
            node_origin("https://user:secret@example.test:8443/path?token=secret").as_deref(),
            Some("https://example.test:8443")
        );
        assert!(node_origin("not a URL").is_none());
        assert!(node_origin("/relative/path").is_none());
    }

    #[tokio::test]
    async fn tracker_is_optional_requires_node_identity_and_recovers_active_rows() {
        let cancel = CancellationToken::new();
        assert!(
            Tracker::start(&Config::default(), cancel.clone(), None)
                .await
                .unwrap()
                .is_none()
        );
        let missing_id = Config {
            database: Some("ignored".into()),
            ..Default::default()
        };
        assert!(
            Tracker::start(&missing_id, cancel.clone(), None)
                .await
                .is_err()
        );

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("usage.wal");
        let db = live777_usage::wal::Wal::open(&path).unwrap();
        db.append(vec![Record {
            id: "node:old-boot:session".into(),
            revision: 1,
            status: "active".into(),
            completeness: "complete".into(),
            observed_at_ms: 1,
            ..Default::default()
        }])
        .await
        .unwrap();
        let tracker = Tracker::start(
            &Config {
                database: Some(path.display().to_string()),
                node_id: "node".into(),
            },
            cancel,
            None,
        )
        .await
        .unwrap()
        .unwrap();
        tracker.shutdown().await;
        let recovered = db.page(0, 10).await.unwrap().records.remove(0);
        assert_eq!(recovered.status, "interrupted");
        assert_eq!(recovered.completeness, "incomplete");
        assert_eq!(recovered.revision, 2);
    }
}
