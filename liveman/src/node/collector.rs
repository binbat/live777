use std::time::{Duration, Instant};

use api::response::Stream;
use http::header;
use reqwest::header::{HeaderMap, HeaderValue};
use tokio::io::AsyncBufReadExt;
use tokio::select;
use tokio_stream::StreamExt;
use tokio_util::io::StreamReader;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::node::NodeRegistry;
use crate::node::client::NodeClient;

const POLL_LOOP_TICK: Duration = Duration::from_secs(2);
const NODE_INFO_TICK: Duration = Duration::from_secs(10);
const NODE_INFO_TTL: Duration = Duration::from_secs(300);

pub(crate) fn spawn_poll_loop(
    registry: NodeRegistry,
    client: NodeClient,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(POLL_LOOP_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = interval.tick() => {
                    registry.ensure_poll_fresh(&client).await;
                }
            }
        }
    });
}

pub(crate) fn spawn_info_loop(
    registry: NodeRegistry,
    client: NodeClient,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let notify = registry.info_notify_waiter();
        loop {
            if cancel.is_cancelled() {
                return;
            }
            let stale = registry.stale_info_nodes(NODE_INFO_TTL);
            let handles: Vec<_> = stale
                .into_iter()
                .map(|node| {
                    let client = client.clone();
                    tokio::spawn(async move {
                        let (info, rtt) = client.probe_info(&node).await?;
                        Some((node.alias, info, rtt))
                    })
                })
                .collect();
            for handle in handles {
                if let Ok(Some((alias, info, rtt))) = handle.await {
                    registry.set_info(&alias, info, rtt);
                }
            }
            select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(NODE_INFO_TICK) => {}
                _ = notify.notified() => {}
            }
        }
    });
}

pub(crate) fn spawn_sse_subscriber(
    alias: String,
    base_url: String,
    token: String,
    registry: NodeRegistry,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let url = format!(
            "{}{}",
            base_url.trim_end_matches('/'),
            api::path::streams_sse()
        );
        let mut headers = HeaderMap::new();
        let auth_value = match HeaderValue::from_str(&format!("Bearer {token}")) {
            Ok(v) => v,
            Err(e) => {
                error!(alias, error = ?e, "invalid sse auth token");
                return;
            }
        };
        headers.insert(header::AUTHORIZATION, auth_value);

        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            // SSE is a long-lived stream; rely on TCP keepalive + cancellation.
            .tcp_keepalive(Duration::from_secs(30))
            .default_headers(headers)
            .build()
            .unwrap();

        loop {
            let contact_start = Instant::now();
            select! {
                _ = cancel.cancelled() => {
                    info!(alias, "sse subscriber cancelled");
                    return;
                }
                result = client.get(&url).send() => {
                    match result {
                        Ok(resp) => {
                            let status = resp.status();
                            if !status.is_success() {
                                registry.set_online(&alias, false, None);
                                if status == http::StatusCode::UNAUTHORIZED
                                    || status == http::StatusCode::FORBIDDEN
                                {
                                    error!(alias, %status, "sse subscribe auth failed, giving up");
                                    return;
                                }
                                warn!(alias, %status, "sse subscribe failed");
                                select! {
                                    _ = cancel.cancelled() => {
                                        info!(alias, "sse subscriber cancelled");
                                        return;
                                    }
                                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                                }
                                continue;
                            }

                            registry.set_online(&alias, true, Some(contact_start.elapsed()));
                            let stream = resp
                                .bytes_stream()
                                .map(|result| result.map_err(std::io::Error::other));
                            let reader = StreamReader::new(stream);
                            let mut lines = reader.lines();
                            let mut data_buf = String::new();

                            loop {
                                select! {
                                    _ = cancel.cancelled() => {
                                        info!(alias, "sse subscriber cancelled");
                                        return;
                                    }
                                    line = lines.next_line() => {
                                        match line {
                                            Ok(Some(line)) => {
                                                registry.touch_keepalive(&alias);
                                                if line.is_empty() {
                                                    if !data_buf.is_empty() {
                                                        match serde_json::from_str::<Vec<Stream>>(&data_buf) {
                                                            Ok(streams) => {
                                                                debug!(
                                                                    alias,
                                                                    count = streams.len(),
                                                                    "sse streams update"
                                                                );
                                                                if let Err(e) = registry.apply_snapshot(&alias, streams) {
                                                                    error!(alias, error = ?e, "sse storage update failed");
                                                                }
                                                            }
                                                            Err(e) => {
                                                                registry.invalidate_snapshot(&alias);
                                                                warn!(alias, error = ?e, data = %data_buf, "sse parse failed");
                                                            }
                                                        }
                                                        data_buf.clear();
                                                    }
                                                } else if let Some(value) = line.strip_prefix("data:") {
                                                    let value = value.trim_start_matches(' ');
                                                    if !data_buf.is_empty() {
                                                        data_buf.push('\n');
                                                    }
                                                    data_buf.push_str(value);
                                                }
                                            }
                                            Ok(None) => {
                                                warn!(alias, "sse stream closed");
                                                registry.set_online(&alias, false, None);
                                                break;
                                            }
                                            Err(e) => {
                                                warn!(alias, error = ?e, "sse read error");
                                                registry.set_online(&alias, false, None);
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            warn!(alias, error = ?e, "sse request error");
                            registry.set_online(&alias, false, None);
                        }
                    }
                }
            }
            select! {
                _ = cancel.cancelled() => {
                    info!(alias, "sse subscriber cancelled");
                    return;
                }
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            }
        }
    });
}

#[cfg(feature = "net4mqtt")]
pub(crate) fn spawn_net4mqtt_collectors(
    cfg: &crate::config::Config,
    cluster: crate::service::cluster_state::ClusterState,
    registry: NodeRegistry,
    cancel: CancellationToken,
) {
    let Some(mut c) = cfg.net4mqtt.clone() else {
        return;
    };
    c.validate();
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<(String, String, Vec<u8>)>(10);
    let (x_sender, mut x_receiver) =
        tokio::sync::mpsc::unbounded_channel::<(String, String, Vec<u8>)>();

    let domain = c.domain.clone();
    let cancel_net4mqtt = cancel.clone();
    std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(async move {
                loop {
                    if cancel_net4mqtt.is_cancelled() {
                        return;
                    }
                    let listener = tokio::net::TcpListener::bind(c.listen).await.unwrap();
                    let alias = c.alias.clone();
                    select! {
                        _ = cancel_net4mqtt.cancelled() => {
                            info!("net4mqtt local_socks shutting down");
                            return;
                        }
                        result = net4mqtt::proxy::local_socks(
                            &c.mqtt_url,
                            listener,
                            ("-", &alias),
                            Some(c.domain.clone()),
                            Some(net4mqtt::proxy::VDataConfig {
                                receiver: Some(sender.clone()),
                                ..Default::default()
                            }),
                            Some(net4mqtt::proxy::XDataConfig {
                                sender: Some(x_sender.clone()),
                                receiver: None,
                            }),
                            false,
                        ) => {
                            match result {
                                Ok(_) => warn!("net4mqtt service ended, restarting"),
                                Err(e) => error!("net4mqtt error: {:?}", e),
                            }
                        }
                    }
                    select! {
                        _ = cancel_net4mqtt.cancelled() => {
                            info!("net4mqtt local_socks shutting down");
                            return;
                        }
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                }
            });
    });

    let cancel_discovery = cancel.clone();
    let discovery_nodes = cfg.nodes.clone();
    let discovery_rules = crate::config::compile_node_rules(&cfg.node_rules);
    let registry_discovery = registry.clone();
    let runtime_handle = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let dns = net4mqtt::kxdns::Kxdns::new(domain);
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(async move {
                loop {
                    select! {
                        _ = cancel_discovery.cancelled() => {
                            info!("net4mqtt discovery shutting down");
                            return;
                        }
                        msg = receiver.recv() => {
                            match msg {
                                Some((agent_id, _local_id, data)) => {
                                    if data.len() > 5 {
                                        let sub_max = crate::config::resolve_sub_max_compiled(
                                            &discovery_nodes,
                                            &discovery_rules,
                                            &agent_id,
                                        );
                                        let accepting = runtime_handle
                                            .spawn({
                                                let cluster = cluster.clone();
                                                let alias = agent_id.clone();
                                                async move {
                                                    cluster
                                                        .ensure_node(&alias, None)
                                                        .await
                                                        .unwrap_or(true)
                                                }
                                            })
                                            .await
                                            .unwrap_or(true);
                                        registry_discovery.upsert_node(
                                            agent_id.clone(),
                                            crate::node::NodeSpec {
                                                token: String::new(),
                                                kind: crate::node::NodeKind::Net4mqtt,
                                                url: format!("http://{}", dns.registry(&agent_id)),
                                                mode: crate::config::UpdateMode::default(),
                                                sub_max,
                                                accepting,
                                                max_peer_connections: None,
                                            },
                                        );
                                        registry_discovery.set_online(&agent_id, true, None);
                                    } else {
                                        registry_discovery.remove_node(&agent_id);
                                    }
                                }
                                None => {
                                    error!("net4mqtt discovery receiver channel closed");
                                    return;
                                }
                            }
                        }
                    }
                }
            });
    });

    tokio::spawn(async move {
        loop {
            select! {
                _ = cancel.cancelled() => {
                    info!("net4mqtt xdata handler shutting down");
                    return;
                }
                msg = x_receiver.recv() => {
                    match msg {
                        Some((alias, key, data)) => {
                            if key.as_str() != "streams" {
                                continue;
                            }
                            match serde_json::from_slice::<Vec<Stream>>(&data) {
                                Ok(streams) => {
                                    if let Err(e) = registry.apply_snapshot(&alias, streams) {
                                        warn!(alias, error = ?e, "failed to update node snapshot from net4mqtt");
                                    }
                                }
                                Err(err) => {
                                    registry.invalidate_snapshot(&alias);
                                    warn!(?err, "failed to decode net4mqtt streams");
                                }
                            }
                        }
                        None => {
                            error!("net4mqtt xdata receiver channel closed");
                            return;
                        }
                    }
                }
            }
        }
    });
}
