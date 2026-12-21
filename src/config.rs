use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::str::FromStr;

use anyhow::{Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde_json::Value;

const ENV_PREFIX: &str = "LIVE777__";

pub fn apply_env(config: liveion::config::Config) -> Result<liveion::config::Config> {
    apply_env_from(config, std::env::vars_os())
}

struct Override {
    key: String,
    path: Vec<String>,
    value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum StringArrayTarget {
    HttpCors,
    AuthTokens,
    HooksOnStreamCreated,
    HooksOnStreamDeleted,
    HooksOnPublishStarted,
    HooksOnPublishStopped,
    HooksOnSourceChanged,
    SdpVideoCodecs,
    SdpAudioCodecs,
    WebRtcIceAddrs,
    #[cfg(feature = "recorder")]
    RecorderAutoStreams,
}

impl StringArrayTarget {
    fn path(self) -> &'static str {
        match self {
            Self::HttpCors => "http.cors",
            Self::AuthTokens => "auth.tokens",
            Self::HooksOnStreamCreated => "hooks.on_stream_created",
            Self::HooksOnStreamDeleted => "hooks.on_stream_deleted",
            Self::HooksOnPublishStarted => "hooks.on_publish_started",
            Self::HooksOnPublishStopped => "hooks.on_publish_stopped",
            Self::HooksOnSourceChanged => "hooks.on_source_changed",
            Self::SdpVideoCodecs => "sdp.video_codecs",
            Self::SdpAudioCodecs => "sdp.audio_codecs",
            Self::WebRtcIceAddrs => "webrtc.ice_addrs",
            #[cfg(feature = "recorder")]
            Self::RecorderAutoStreams => "recorder.auto_streams",
        }
    }

    fn vec_mut(self, cfg: &mut liveion::config::Config) -> &mut Vec<String> {
        match self {
            Self::HttpCors => &mut cfg.http.cors.0,
            Self::AuthTokens => &mut cfg.auth.tokens,
            Self::HooksOnStreamCreated => &mut cfg.hooks.hooks.on_stream_created,
            Self::HooksOnStreamDeleted => &mut cfg.hooks.hooks.on_stream_deleted,
            Self::HooksOnPublishStarted => &mut cfg.hooks.hooks.on_publish_started,
            Self::HooksOnPublishStopped => &mut cfg.hooks.hooks.on_publish_stopped,
            Self::HooksOnSourceChanged => &mut cfg.hooks.hooks.on_source_changed,
            Self::SdpVideoCodecs => &mut cfg.sdp.video_codecs,
            Self::SdpAudioCodecs => &mut cfg.sdp.audio_codecs,
            Self::WebRtcIceAddrs => &mut cfg.webrtc.ice_addrs,
            #[cfg(feature = "recorder")]
            Self::RecorderAutoStreams => &mut cfg.recorder.auto_streams,
        }
    }
}

struct IceServerOverride {
    first_key: String,
    server: iceserver::IceServer,
    indexed_urls: BTreeMap<usize, (String, String)>,
}

#[derive(Default)]
struct IndexedOverrides {
    string_arrays: BTreeMap<StringArrayTarget, BTreeMap<usize, (String, String)>>,
    ice_servers: BTreeMap<usize, IceServerOverride>,
}

impl IndexedOverrides {
    fn insert_string(&mut self, target: StringArrayTarget, index: usize, key: &str, value: &str) {
        self.string_arrays
            .entry(target)
            .or_default()
            .insert(index, (key.to_string(), value.to_string()));
    }

    fn ice_server_mut(&mut self, index: usize, key: &str) -> &mut IceServerOverride {
        self.ice_servers
            .entry(index)
            .or_insert_with(|| IceServerOverride {
                first_key: key.to_string(),
                server: iceserver::IceServer::default(),
                indexed_urls: BTreeMap::new(),
            })
    }

    fn apply(self, cfg: &mut liveion::config::Config) -> Result<()> {
        for (target, entries) in self.string_arrays {
            *target.vec_mut(cfg) = finalize_contiguous(target.path(), entries)?;
        }

        if !self.ice_servers.is_empty() {
            let entries = self
                .ice_servers
                .into_iter()
                .map(|(index, entry)| (index, (entry.first_key.clone(), entry)))
                .collect();
            let items = finalize_contiguous("ice_servers", entries)?;
            let mut servers = Vec::with_capacity(items.len());
            for (index, mut item) in items.into_iter().enumerate() {
                if !item.indexed_urls.is_empty() {
                    let path = format!("ice_servers.{index}.urls");
                    item.server.urls = finalize_contiguous(&path, item.indexed_urls)?;
                }
                servers.push(item.server);
            }
            cfg.ice_servers = servers;
        }
        Ok(())
    }
}

fn apply_env_from<I>(
    mut config: liveion::config::Config,
    vars: I,
) -> Result<liveion::config::Config>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let overrides = collect_overrides(vars)?;
    if overrides.is_empty() {
        return Ok(config);
    }

    let mut indexed = IndexedOverrides::default();
    for item in &overrides {
        apply_override(&mut config, &mut indexed, item)?;
    }
    indexed.apply(&mut config)?;
    Ok(config)
}

fn collect_overrides<I>(vars: I) -> Result<Vec<Override>>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut overrides = Vec::new();
    for (key, value) in vars {
        let Some(key) = key.to_str() else {
            continue;
        };
        let Some(raw_path) = key.strip_prefix(ENV_PREFIX) else {
            continue;
        };
        let value = value
            .into_string()
            .map_err(|_| anyhow!("{key}: value is not valid Unicode"))?;
        let path = parse_path(key, raw_path)?;
        overrides.push(Override {
            key: key.to_string(),
            path,
            value,
        });
    }

    overrides.sort_by(|left, right| left.key.cmp(&right.key));
    for (index, left) in overrides.iter().enumerate() {
        for right in &overrides[index + 1..] {
            if left.path == right.path {
                bail!(
                    "{} and {} refer to the same config path",
                    left.key,
                    right.key
                );
            }
            if is_path_prefix(&left.path, &right.path) || is_path_prefix(&right.path, &left.path) {
                bail!("{} conflicts with {}", left.key, right.key);
            }
        }
    }
    Ok(overrides)
}

fn parse_path(key: &str, raw_path: &str) -> Result<Vec<String>> {
    if raw_path.is_empty() {
        bail!("{key}: missing config path");
    }
    raw_path
        .split("__")
        .map(|segment| {
            if segment.is_empty()
                || !segment
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '_')
            {
                bail!("{key}: invalid config path segment {segment:?}");
            }
            Ok(segment.to_ascii_lowercase())
        })
        .collect()
}

fn is_path_prefix(prefix: &[String], path: &[String]) -> bool {
    prefix.len() < path.len()
        && prefix
            .iter()
            .zip(path)
            .all(|(prefix, segment)| prefix == segment)
}

fn parse_array_index(segment: &str) -> Result<usize> {
    if (segment.len() > 1 && segment.starts_with('0'))
        || segment.is_empty()
        || !segment.bytes().all(|byte| byte.is_ascii_digit())
    {
        bail!(
            "invalid array index {segment:?} (expected a 0-based non-negative integer without leading zeros)"
        );
    }
    segment.parse::<usize>().map_err(|_| {
        anyhow!(
            "invalid array index {segment:?} (expected a 0-based non-negative integer without leading zeros)"
        )
    })
}

fn finalize_contiguous<V>(path: &str, entries: BTreeMap<usize, (String, V)>) -> Result<Vec<V>> {
    let mut values = Vec::with_capacity(entries.len());
    for (expected_index, (actual_index, (key, value))) in entries.into_iter().enumerate() {
        if actual_index != expected_index {
            bail!(
                "{key}: array indices for {path:?} must start at 0 and be contiguous (missing index {expected_index})"
            );
        }
        values.push(value);
    }
    Ok(values)
}

fn apply_override(
    cfg: &mut liveion::config::Config,
    indexed: &mut IndexedOverrides,
    item: &Override,
) -> Result<()> {
    let key = item.key.as_str();
    let raw = item.value.as_str();
    let segments = item.path.iter().map(String::as_str).collect::<Vec<_>>();
    let with_key = |error: anyhow::Error| anyhow!("{key}: {error}");

    match segments.as_slice() {
        ["http"] => replace_json_object(&mut cfg.http, raw).map_err(with_key),
        ["http", "listen"] => {
            cfg.http.listen = parse_socket_addr(raw).map_err(with_key)?;
            Ok(())
        }
        ["http", "cors"] => replace_json_array(&mut cfg.http.cors, raw).map_err(with_key),
        ["http", "cors", idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.insert_string(StringArrayTarget::HttpCors, index, key, raw);
            Ok(())
        }

        ["ice_servers"] => replace_json_array(&mut cfg.ice_servers, raw).map_err(with_key),
        ["ice_servers", idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            let entry = indexed.ice_server_mut(index, key);
            replace_json_object(&mut entry.server, raw).map_err(with_key)
        }
        ["ice_servers", idx, "urls"] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            let entry = indexed.ice_server_mut(index, key);
            replace_json_array(&mut entry.server.urls, raw).map_err(with_key)
        }
        ["ice_servers", idx, "urls", url_idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            let url_index = parse_array_index(url_idx).map_err(with_key)?;
            let entry = indexed.ice_server_mut(index, key);
            entry
                .indexed_urls
                .insert(url_index, (key.to_string(), raw.to_string()));
            Ok(())
        }
        ["ice_servers", idx, "username"] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.ice_server_mut(index, key).server.username = raw.to_string();
            Ok(())
        }
        ["ice_servers", idx, "credential"] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.ice_server_mut(index, key).server.credential = raw.to_string();
            Ok(())
        }

        ["auth"] => replace_json_object(&mut cfg.auth, raw).map_err(with_key),
        ["auth", "secret"] => {
            cfg.auth.secret = raw.to_string();
            Ok(())
        }
        ["auth", "tokens"] => replace_json_array(&mut cfg.auth.tokens, raw).map_err(with_key),
        ["auth", "tokens", idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.insert_string(StringArrayTarget::AuthTokens, index, key, raw);
            Ok(())
        }

        ["log"] => replace_json_object(&mut cfg.log, raw).map_err(with_key),
        ["log", "level"] => {
            cfg.log.level = raw.to_string();
            Ok(())
        }

        ["strategy"] => replace_json_object(&mut cfg.strategy, raw).map_err(with_key),
        ["strategy", "cascade_push_close_sub"] => {
            cfg.strategy.cascade_push_close_sub = parse_bool(raw).map_err(with_key)?;
            Ok(())
        }
        ["strategy", "auto_create_whip"] => {
            cfg.strategy.auto_create_whip = parse_bool(raw).map_err(with_key)?;
            Ok(())
        }
        ["strategy", "auto_create_whep"] => {
            cfg.strategy.auto_create_whep = parse_bool(raw).map_err(with_key)?;
            Ok(())
        }
        ["strategy", "override_publisher"] => {
            cfg.strategy.override_publisher = parse_bool(raw).map_err(with_key)?;
            Ok(())
        }
        ["strategy", "auto_delete_whip"] => {
            cfg.strategy.auto_delete_whip =
                api::strategy::AutoDestrayTime(parse_int(raw).map_err(with_key)?);
            Ok(())
        }
        ["strategy", "auto_delete_whep"] => {
            cfg.strategy.auto_delete_whep =
                api::strategy::AutoDestrayTime(parse_int(raw).map_err(with_key)?);
            Ok(())
        }

        ["hooks"] => replace_json_object(&mut cfg.hooks, raw).map_err(with_key),
        ["hooks", "on_stream_created"] => {
            replace_json_array(&mut cfg.hooks.hooks.on_stream_created, raw).map_err(with_key)
        }
        ["hooks", "on_stream_created", idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.insert_string(StringArrayTarget::HooksOnStreamCreated, index, key, raw);
            Ok(())
        }
        ["hooks", "on_stream_deleted"] => {
            replace_json_array(&mut cfg.hooks.hooks.on_stream_deleted, raw).map_err(with_key)
        }
        ["hooks", "on_stream_deleted", idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.insert_string(StringArrayTarget::HooksOnStreamDeleted, index, key, raw);
            Ok(())
        }
        ["hooks", "on_publish_started"] => {
            replace_json_array(&mut cfg.hooks.hooks.on_publish_started, raw).map_err(with_key)
        }
        ["hooks", "on_publish_started", idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.insert_string(StringArrayTarget::HooksOnPublishStarted, index, key, raw);
            Ok(())
        }
        ["hooks", "on_publish_stopped"] => {
            replace_json_array(&mut cfg.hooks.hooks.on_publish_stopped, raw).map_err(with_key)
        }
        ["hooks", "on_publish_stopped", idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.insert_string(StringArrayTarget::HooksOnPublishStopped, index, key, raw);
            Ok(())
        }
        ["hooks", "on_source_changed"] => {
            replace_json_array(&mut cfg.hooks.hooks.on_source_changed, raw).map_err(with_key)
        }
        ["hooks", "on_source_changed", idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.insert_string(StringArrayTarget::HooksOnSourceChanged, index, key, raw);
            Ok(())
        }
        ["hooks", "timeout_ms"] => {
            cfg.hooks.timeout_ms = parse_int(raw).map_err(with_key)?;
            Ok(())
        }
        ["hooks", "on_error"] => {
            cfg.hooks.on_error = parse_on_error(raw).map_err(with_key)?;
            Ok(())
        }

        ["sdp"] => replace_json_object(&mut cfg.sdp, raw).map_err(with_key),
        ["sdp", "video_codecs"] => {
            replace_json_array(&mut cfg.sdp.video_codecs, raw).map_err(with_key)
        }
        ["sdp", "video_codecs", idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.insert_string(StringArrayTarget::SdpVideoCodecs, index, key, raw);
            Ok(())
        }
        ["sdp", "audio_codecs"] => {
            replace_json_array(&mut cfg.sdp.audio_codecs, raw).map_err(with_key)
        }
        ["sdp", "audio_codecs", idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.insert_string(StringArrayTarget::SdpAudioCodecs, index, key, raw);
            Ok(())
        }

        ["webrtc"] => replace_json_object(&mut cfg.webrtc, raw).map_err(with_key),
        ["webrtc", "ice_addrs"] => {
            replace_json_array(&mut cfg.webrtc.ice_addrs, raw).map_err(with_key)
        }
        ["webrtc", "ice_addrs", idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.insert_string(StringArrayTarget::WebRtcIceAddrs, index, key, raw);
            Ok(())
        }
        ["webrtc", "ice_lite"] => {
            cfg.webrtc.ice_lite = parse_bool(raw).map_err(with_key)?;
            Ok(())
        }

        ["stream"] => replace_json_object(&mut cfg.stream, raw).map_err(with_key),
        ["stream", ..] => {
            bail!("{key}: per-stream paths are not supported; set LIVE777__STREAM to a JSON object")
        }

        #[cfg(feature = "usage")]
        ["usage"] => replace_json_object(&mut cfg.usage, raw).map_err(with_key),
        #[cfg(feature = "usage")]
        ["usage", "database"] => {
            cfg.usage.database = parse_opt_string(raw);
            Ok(())
        }
        #[cfg(feature = "usage")]
        ["usage", "node_id"] => {
            cfg.usage.node_id = raw.to_string();
            Ok(())
        }
        #[cfg(not(feature = "usage"))]
        ["usage", ..] => {
            bail!("{key}: config section \"usage\" requires the \"usage\" feature")
        }

        #[cfg(feature = "net4mqtt")]
        ["net4mqtt"] => replace_opt_json_object(&mut cfg.net4mqtt, raw).map_err(with_key),
        #[cfg(feature = "net4mqtt")]
        ["net4mqtt", "mqtt_url"] => {
            cfg.net4mqtt.get_or_insert_with(Default::default).mqtt_url = raw.to_string();
            Ok(())
        }
        #[cfg(feature = "net4mqtt")]
        ["net4mqtt", "alias"] => {
            cfg.net4mqtt.get_or_insert_with(Default::default).alias = raw.to_string();
            Ok(())
        }
        #[cfg(not(feature = "net4mqtt"))]
        ["net4mqtt", ..] => {
            bail!("{key}: config section \"net4mqtt\" requires the \"net4mqtt\" feature")
        }

        #[cfg(feature = "recorder")]
        ["recorder"] => replace_json_object(&mut cfg.recorder, raw).map_err(with_key),
        #[cfg(feature = "recorder")]
        ["recorder", "auto_streams"] => {
            replace_json_array(&mut cfg.recorder.auto_streams, raw).map_err(with_key)
        }
        #[cfg(feature = "recorder")]
        ["recorder", "auto_streams", idx] => {
            let index = parse_array_index(idx).map_err(with_key)?;
            indexed.insert_string(StringArrayTarget::RecorderAutoStreams, index, key, raw);
            Ok(())
        }
        #[cfg(feature = "recorder")]
        ["recorder", "storage"] => {
            replace_json_object(&mut cfg.recorder.storage, raw).map_err(with_key)
        }
        #[cfg(feature = "recorder")]
        ["recorder", "storage", ..] => {
            bail!(
                "{key}: nested recorder.storage paths are not supported; set LIVE777__RECORDER__STORAGE to a JSON object"
            )
        }
        #[cfg(feature = "recorder")]
        ["recorder", "node_alias"] => {
            cfg.recorder.node_alias = parse_opt_string(raw);
            Ok(())
        }
        #[cfg(feature = "recorder")]
        ["recorder", "index_path"] => {
            cfg.recorder.index_path = parse_opt_string(raw);
            Ok(())
        }
        #[cfg(feature = "recorder")]
        ["recorder", "max_recording_seconds"] => {
            cfg.recorder.max_recording_seconds = parse_int(raw).map_err(with_key)?;
            Ok(())
        }
        #[cfg(feature = "recorder")]
        ["recorder", "upload"] => {
            replace_json_object(&mut cfg.recorder.upload, raw).map_err(with_key)
        }
        #[cfg(feature = "recorder")]
        ["recorder", "upload", "enabled"] => {
            cfg.recorder.upload.enabled = parse_bool(raw).map_err(with_key)?;
            Ok(())
        }
        #[cfg(feature = "recorder")]
        ["recorder", "upload", "liveman_url"] => {
            cfg.recorder.upload.liveman_url = raw.to_string();
            Ok(())
        }
        #[cfg(feature = "recorder")]
        ["recorder", "upload", "liveman_token"] => {
            cfg.recorder.upload.liveman_token = raw.to_string();
            Ok(())
        }
        #[cfg(feature = "recorder")]
        ["recorder", "upload", "queue_path"] => {
            cfg.recorder.upload.queue_path = raw.to_string();
            Ok(())
        }
        #[cfg(feature = "recorder")]
        ["recorder", "upload", "local_dir"] => {
            cfg.recorder.upload.local_dir = raw.to_string();
            Ok(())
        }
        #[cfg(feature = "recorder")]
        ["recorder", "upload", "presign_ttl_seconds"] => {
            cfg.recorder.upload.presign_ttl_seconds = parse_int(raw).map_err(with_key)?;
            Ok(())
        }
        #[cfg(feature = "recorder")]
        ["recorder", "upload", "interval_ms"] => {
            cfg.recorder.upload.interval_ms = parse_int(raw).map_err(with_key)?;
            Ok(())
        }
        #[cfg(feature = "recorder")]
        ["recorder", "upload", "concurrency"] => {
            cfg.recorder.upload.concurrency = parse_int(raw).map_err(with_key)?;
            Ok(())
        }
        #[cfg(not(feature = "recorder"))]
        ["recorder", ..] => {
            bail!("{key}: config section \"recorder\" requires the \"recorder\" feature")
        }

        #[cfg(feature = "rtsp")]
        ["rtsp"] => replace_json_object(&mut cfg.rtsp, raw).map_err(with_key),
        #[cfg(feature = "rtsp")]
        ["rtsp", "listen"] => {
            cfg.rtsp.listen = raw.to_string();
            Ok(())
        }
        #[cfg(feature = "rtsp")]
        ["rtsp", "max_connections"] => {
            cfg.rtsp.max_connections = parse_int(raw).map_err(with_key)?;
            Ok(())
        }
        #[cfg(feature = "rtsp")]
        ["rtsp", "session_timeout"] => {
            cfg.rtsp.session_timeout = parse_int(raw).map_err(with_key)?;
            Ok(())
        }
        #[cfg(feature = "rtsp")]
        ["rtsp", "realm"] => {
            cfg.rtsp.realm = raw.to_string();
            Ok(())
        }
        #[cfg(not(feature = "rtsp"))]
        ["rtsp", ..] => {
            bail!("{key}: config section \"rtsp\" requires the \"rtsp\" feature")
        }

        _ => bail!("{key}: unknown config path {:?}", item.path.join(".")),
    }
}

fn parse_bool(raw: &str) -> Result<bool> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!("expected true or false"),
    }
}

fn parse_int<T: FromStr>(raw: &str) -> Result<T> {
    raw.parse::<T>().map_err(|_| anyhow!("expected an integer"))
}

fn parse_socket_addr(raw: &str) -> Result<SocketAddr> {
    raw.parse::<SocketAddr>()
        .map_err(|error| anyhow!("invalid socket address: {error}"))
}

fn parse_on_error(raw: &str) -> Result<liveion::config::OnError> {
    match raw {
        "stop" => Ok(liveion::config::OnError::Stop),
        "continue" => Ok(liveion::config::OnError::Continue),
        _ => bail!("expected stop or continue"),
    }
}

#[cfg(any(feature = "usage", feature = "recorder"))]
fn parse_opt_string(raw: &str) -> Option<String> {
    if raw.is_empty() || raw == "null" {
        None
    } else {
        Some(raw.to_string())
    }
}

fn replace_json_array<T: DeserializeOwned>(target: &mut T, raw: &str) -> Result<()> {
    let value = parse_json(raw)?;
    if !value.is_array() {
        bail!("expected a JSON array");
    }
    *target = deserialize_value(value)?;
    Ok(())
}

fn replace_json_object<T: DeserializeOwned>(target: &mut T, raw: &str) -> Result<()> {
    let value = parse_json(raw)?;
    if !value.is_object() {
        bail!("expected a JSON object");
    }
    *target = deserialize_value(value)?;
    Ok(())
}

#[cfg(feature = "net4mqtt")]
fn replace_opt_json_object<T: DeserializeOwned>(target: &mut Option<T>, raw: &str) -> Result<()> {
    if raw.is_empty() || raw == "null" {
        *target = None;
        return Ok(());
    }
    let value = parse_json(raw)?;
    if !value.is_object() {
        bail!("expected a JSON object or null");
    }
    *target = Some(deserialize_value(value)?);
    Ok(())
}

fn parse_json(raw: &str) -> Result<Value> {
    serde_json::from_str(raw).map_err(|error| anyhow!("invalid JSON: {error}"))
}

fn deserialize_value<T: DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value)
        .map_err(|error| anyhow!("invalid value: {}", sanitize_deser_error(&error)))
}

fn sanitize_deser_error(error: &serde_json::Error) -> String {
    let message = error.to_string();
    for prefix in ["invalid type: ", "invalid value: ", "unknown variant "] {
        if let Some(rest) = message.strip_prefix(prefix) {
            let sanitized_prefix = prefix.trim_end();
            return match rest.find(", expected ") {
                Some(index) => format!("{sanitized_prefix}{}", &rest[index..]),
                None => sanitized_prefix.to_string(),
            };
        }
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(entries: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        entries
            .iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect()
    }

    fn base_config() -> liveion::config::Config {
        toml::from_str(
            r#"
[http]
listen = "0.0.0.0:7777"
[auth]
secret = "file-secret"
tokens = ["file-token"]
[log]
level = "warn"
[webrtc]
ice_lite = true
ice_addrs = ["udp://auto"]
[stream.FileStream]
on_demand = false
"#,
        )
        .unwrap()
    }

    fn apply(
        config: liveion::config::Config,
        entries: &[(&str, &str)],
    ) -> Result<liveion::config::Config> {
        apply_env_from(config, vars(entries))
    }

    fn assert_all_value_paths_supported(path: &[String], value: &Value) {
        if !path.is_empty() {
            let key = format!("{ENV_PREFIX}{}", path.join("__").to_ascii_uppercase());
            let raw = match value {
                Value::String(text) => text.clone(),
                Value::Bool(flag) => flag.to_string(),
                Value::Number(number) => number.to_string(),
                Value::Null => "null".to_string(),
                Value::Array(_) | Value::Object(_) => serde_json::to_string(value).unwrap(),
            };
            let result = apply(liveion::config::Config::default(), &[(&key, &raw)]);
            assert!(result.is_ok(), "failed for {key}={raw}: {result:?}");

            if value.is_array() {
                let indexed_key = if path == ["ice_servers"] {
                    format!("{key}__0__URLS__0")
                } else {
                    format!("{key}__0")
                };
                let indexed_value = "value";
                let indexed_result = apply(
                    liveion::config::Config::default(),
                    &[(&indexed_key, indexed_value)],
                );
                assert!(
                    indexed_result.is_ok(),
                    "failed for {indexed_key}={indexed_value}: {indexed_result:?}"
                );
            }
        }

        if path == ["stream"] || path == ["recorder", "storage"] {
            return;
        }

        if let Value::Object(map) = value {
            for (field, child) in map {
                let mut child_path = path.to_vec();
                child_path.push(field.clone());
                assert_all_value_paths_supported(&child_path, child);
            }
        }
    }

    #[test]
    fn all_config_fields_are_covered_by_env_paths() {
        #[cfg_attr(not(feature = "net4mqtt"), allow(unused_mut))]
        let mut cfg = liveion::config::Config::default();
        #[cfg(feature = "net4mqtt")]
        {
            cfg.net4mqtt = Some(Default::default());
        }
        let value = serde_json::to_value(cfg).unwrap();
        assert_all_value_paths_supported(&[], &value);
    }

    #[test]
    fn no_overrides_preserves_toml_and_stream_names() {
        let cfg = apply(base_config(), &[]).unwrap();
        assert_eq!(cfg.http.listen.to_string(), "0.0.0.0:7777");
        assert_eq!(cfg.auth.secret, "file-secret");
        assert_eq!(cfg.auth.tokens, ["file-token"]);
        assert!(cfg.stream.streams.contains_key("FileStream"));
        assert!(!cfg.stream.streams.contains_key("filestream"));
    }

    #[test]
    fn unrelated_live777_variables_are_ignored() {
        let cfg = apply(
            base_config(),
            &[
                ("LIVE777_STREAM", "ignored"),
                ("LIVE777_WEBRTC_DISABLE_MDNS", "1"),
                ("LIVE777_WAYLAND_DRM_DEVICE", "/dev/dri/card0"),
            ],
        )
        .unwrap();
        assert!(cfg.stream.streams.contains_key("FileStream"));
        assert!(cfg.webrtc.ice_lite);
    }

    #[test]
    fn overrides_scalars_without_changing_string_types() {
        let cfg = apply(
            base_config(),
            &[
                ("LIVE777__HTTP__LISTEN", "127.0.0.1:0"),
                ("LIVE777__LOG__LEVEL", "debug"),
                ("LIVE777__AUTH__SECRET", "1234"),
                ("LIVE777__WEBRTC__ICE_LITE", "false"),
                ("LIVE777__STRATEGY__AUTO_DELETE_WHIP", "60000"),
                ("LIVE777__STRATEGY__AUTO_DELETE_WHEP", "-1"),
            ],
        )
        .unwrap();
        assert_eq!(cfg.http.listen.to_string(), "127.0.0.1:0");
        assert_eq!(cfg.log.level, "debug");
        assert_eq!(cfg.auth.secret, "1234");
        assert!(!cfg.webrtc.ice_lite);
        assert_eq!(cfg.strategy.auto_delete_whip.0, 60_000);
        assert_eq!(cfg.strategy.auto_delete_whep.0, -1);
        cfg.validate().unwrap();
    }

    #[test]
    fn strict_integer_parsing() {
        for raw in ["1.5", "1e3", " 60 ", "60 "] {
            let error = apply(
                base_config(),
                &[("LIVE777__STRATEGY__AUTO_DELETE_WHIP", raw)],
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("LIVE777__STRATEGY__AUTO_DELETE_WHIP"),
                "{error}"
            );
        }
        let error = apply(base_config(), &[("LIVE777__HOOKS__TIMEOUT_MS", "-1")]).unwrap_err();
        assert!(error.to_string().contains("LIVE777__HOOKS__TIMEOUT_MS"));
    }

    #[test]
    fn hooks_overrides() {
        let cfg = apply(
            base_config(),
            &[
                ("LIVE777__HOOKS__ON_STREAM_CREATED", r#"["/up.sh"]"#),
                ("LIVE777__HOOKS__ON_STREAM_DELETED", r#"["/down.sh"]"#),
                ("LIVE777__HOOKS__ON_PUBLISH_STARTED", r#"["/pub-up.sh"]"#),
                ("LIVE777__HOOKS__ON_PUBLISH_STOPPED", r#"["/pub-down.sh"]"#),
                ("LIVE777__HOOKS__ON_SOURCE_CHANGED", r#"["/src.sh"]"#),
                ("LIVE777__HOOKS__TIMEOUT_MS", "3000"),
                ("LIVE777__HOOKS__ON_ERROR", "continue"),
            ],
        )
        .unwrap();
        assert_eq!(cfg.hooks.hooks.on_stream_created, ["/up.sh"]);
        assert_eq!(cfg.hooks.hooks.on_stream_deleted, ["/down.sh"]);
        assert_eq!(cfg.hooks.hooks.on_publish_started, ["/pub-up.sh"]);
        assert_eq!(cfg.hooks.hooks.on_publish_stopped, ["/pub-down.sh"]);
        assert_eq!(cfg.hooks.hooks.on_source_changed, ["/src.sh"]);
        assert_eq!(cfg.hooks.timeout_ms, 3000);
        assert_eq!(cfg.hooks.on_error, liveion::config::OnError::Continue);
    }

    #[test]
    fn replaces_arrays_and_supports_ice_server_objects() {
        let cfg = apply(
            base_config(),
            &[
                ("LIVE777__AUTH__TOKENS", r#"["env-token","token,with,commas"]"#),
                (
                    "LIVE777__WEBRTC__ICE_ADDRS",
                    r#"["udp://127.0.0.1:0","tcp://127.0.0.1:0"]"#,
                ),
                (
                    "LIVE777__ICE_SERVERS",
                    r#"[{"urls":["stun:stun.example.com:3478"],"username":"user","credential":"1234"}]"#,
                ),
            ],
        )
        .unwrap();
        assert_eq!(cfg.auth.tokens, ["env-token", "token,with,commas"]);
        assert_eq!(
            cfg.webrtc.ice_addrs,
            ["udp://127.0.0.1:0", "tcp://127.0.0.1:0"]
        );
        assert_eq!(cfg.ice_servers.len(), 1);
        assert_eq!(cfg.ice_servers[0].username, "user");
        assert_eq!(cfg.ice_servers[0].credential, "1234");
        cfg.validate().unwrap();
    }

    #[test]
    fn indexed_string_arrays_replace_whole_toml_arrays_in_numeric_order() {
        let mut base = base_config();
        base.auth.tokens = vec!["old-0".to_string(), "old-1".to_string()];

        // Setting only index 0 must replace the entire TOML array (no lingering old-1).
        let cfg = apply(base.clone(), &[("LIVE777__AUTH__TOKENS__0", "only-one")]).unwrap();
        assert_eq!(cfg.auth.tokens, ["only-one"]);

        let cfg = apply(
            base,
            &[
                ("LIVE777__AUTH__TOKENS__0", "1234"),
                ("LIVE777__AUTH__TOKENS__1", "token,with,commas"),
                ("LIVE777__WEBRTC__ICE_ADDRS__0", "udp://127.0.0.1:0"),
                ("LIVE777__WEBRTC__ICE_ADDRS__1", "tcp://127.0.0.1:0"),
                ("LIVE777__HTTP__CORS__0", "https://a.example.com"),
                ("LIVE777__HTTP__CORS__1", "https://b.example.com"),
                ("LIVE777__SDP__VIDEO_CODECS__0", "H264"),
                ("LIVE777__HOOKS__ON_STREAM_CREATED__0", "/hook-0.sh"),
            ],
        )
        .unwrap();
        assert_eq!(cfg.auth.tokens, ["1234", "token,with,commas"]);
        assert_eq!(
            cfg.webrtc.ice_addrs,
            ["udp://127.0.0.1:0", "tcp://127.0.0.1:0"]
        );
        assert_eq!(
            cfg.http.cors.0,
            ["https://a.example.com", "https://b.example.com"]
        );
        assert_eq!(cfg.sdp.video_codecs, ["H264"]);
        assert_eq!(cfg.hooks.hooks.on_stream_created, ["/hook-0.sh"]);
        cfg.validate().unwrap();

        // Numeric ordering beyond index 9 ("10" sorts after "9", not after "1").
        let keys: Vec<String> = (0..=10)
            .map(|i| format!("LIVE777__AUTH__TOKENS__{i}"))
            .collect();
        let vals: Vec<String> = (0..=10).map(|i| format!("tok-{i}")).collect();
        let entries: Vec<(&str, &str)> = keys
            .iter()
            .zip(&vals)
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let cfg = apply(base_config(), &entries).unwrap();
        assert_eq!(cfg.auth.tokens, vals);
    }

    #[cfg(feature = "recorder")]
    #[test]
    fn indexed_recorder_auto_streams_replaces_array() {
        let mut base = liveion::config::Config::default();
        base.recorder.auto_streams = vec!["old-a".to_string(), "old-b".to_string()];
        let cfg = apply(base, &[("LIVE777__RECORDER__AUTO_STREAMS__0", "cam-*")]).unwrap();
        assert_eq!(cfg.recorder.auto_streams, ["cam-*"]);
    }

    #[test]
    fn indexed_ice_servers_support_nested_fields_and_mixed_element_forms() {
        let mut base = base_config();
        base.ice_servers = vec![
            iceserver::IceServer {
                urls: vec!["stun:old-0.example.com:3478".to_string()],
                username: "old-u".to_string(),
                credential: "old-p".to_string(),
            },
            iceserver::IceServer {
                urls: vec!["stun:old-1.example.com:3478".to_string()],
                username: String::new(),
                credential: String::new(),
            },
        ];

        let cfg = apply(
            base,
            &[
                (
                    "LIVE777__ICE_SERVERS__0__URLS__0",
                    "turn:turn0.example.com:3478",
                ),
                (
                    "LIVE777__ICE_SERVERS__0__URLS__1",
                    "turns:turn0.example.com:5349",
                ),
                ("LIVE777__ICE_SERVERS__0__USERNAME", "user"),
                ("LIVE777__ICE_SERVERS__0__CREDENTIAL", "1234"),
                (
                    "LIVE777__ICE_SERVERS__1__URLS",
                    r#"["stun:stun1.example.com:3478"]"#,
                ),
                (
                    "LIVE777__ICE_SERVERS__2",
                    r#"{"urls":["stun:stun2.example.com:3478"]}"#,
                ),
            ],
        )
        .unwrap();
        assert_eq!(cfg.ice_servers.len(), 3);
        assert_eq!(
            cfg.ice_servers[0].urls,
            [
                "turn:turn0.example.com:3478",
                "turns:turn0.example.com:5349"
            ]
        );
        assert_eq!(cfg.ice_servers[0].username, "user");
        assert_eq!(cfg.ice_servers[0].credential, "1234");
        assert_eq!(cfg.ice_servers[1].urls, ["stun:stun1.example.com:3478"]);
        assert_eq!(cfg.ice_servers[2].urls, ["stun:stun2.example.com:3478"]);
        cfg.validate().unwrap();
    }

    #[test]
    fn rejects_sparse_leading_zero_invalid_and_conflicting_array_indices() {
        // 1-based start without index 0.
        let error = apply(base_config(), &[("LIVE777__AUTH__TOKENS__1", "a")])
            .unwrap_err()
            .to_string();
        assert!(error.contains("LIVE777__AUTH__TOKENS__1"), "{error}");
        assert!(error.contains("missing index 0"), "{error}");

        // Sparse gap between 0 and 2.
        let error = apply(
            base_config(),
            &[
                ("LIVE777__AUTH__TOKENS__0", "a"),
                ("LIVE777__AUTH__TOKENS__2", "c"),
            ],
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("LIVE777__AUTH__TOKENS__2"), "{error}");
        assert!(error.contains("missing index 1"), "{error}");

        // Huge index fails fast without huge allocation.
        let error = apply(base_config(), &[("LIVE777__AUTH__TOKENS__999999999", "a")])
            .unwrap_err()
            .to_string();
        assert!(error.contains("missing index 0"), "{error}");

        // Sparse gap in ice_servers and ice_servers.0.urls.
        let error = apply(base_config(), &[("LIVE777__ICE_SERVERS__1__USERNAME", "u")])
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("LIVE777__ICE_SERVERS__1__USERNAME"),
            "{error}"
        );
        assert!(error.contains("missing index 0"), "{error}");

        let error = apply(
            base_config(),
            &[("LIVE777__ICE_SERVERS__0__URLS__1", "stun:a")],
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("LIVE777__ICE_SERVERS__0__URLS__1"),
            "{error}"
        );
        assert!(error.contains("missing index 0"), "{error}");

        // Leading zeros and non-numeric indices.
        for bad_key in [
            "LIVE777__AUTH__TOKENS__00",
            "LIVE777__AUTH__TOKENS__01",
            "LIVE777__AUTH__TOKENS__foo",
        ] {
            let error = apply(base_config(), &[(bad_key, "a")])
                .unwrap_err()
                .to_string();
            assert!(error.contains(bad_key), "{error}");
            assert!(error.contains("invalid array index"), "{error}");
        }

        // Trailing segment after string array element.
        let error = apply(base_config(), &[("LIVE777__AUTH__TOKENS__0__EXTRA", "a")])
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown config path"), "{error}");

        // Mixing whole JSON and indexed forms is rejected as a parent/child conflict.
        for pair in [
            [
                ("LIVE777__AUTH__TOKENS", r#"["a"]"#),
                ("LIVE777__AUTH__TOKENS__0", "b"),
            ],
            [
                ("LIVE777__ICE_SERVERS", r#"[{"urls":["stun:a"]}]"#),
                ("LIVE777__ICE_SERVERS__0__USERNAME", "u"),
            ],
            [
                ("LIVE777__ICE_SERVERS__0", r#"{"urls":["stun:a"]}"#),
                ("LIVE777__ICE_SERVERS__0__USERNAME", "u"),
            ],
            [
                ("LIVE777__ICE_SERVERS__0__URLS", r#"["stun:a"]"#),
                ("LIVE777__ICE_SERVERS__0__URLS__0", "stun:b"),
            ],
        ] {
            let error = apply(base_config(), &pair).unwrap_err().to_string();
            assert!(error.contains("conflicts"), "{error}");
        }
    }

    #[test]
    fn empty_array_clears_existing_values() {
        let cfg = apply(base_config(), &[("LIVE777__AUTH__TOKENS", "[]")]).unwrap();
        assert!(cfg.auth.tokens.is_empty());
    }

    #[test]
    fn stream_json_replaces_the_map_and_preserves_case() {
        let cfg = apply(
            base_config(),
            &[(
                "LIVE777__STREAM",
                r#"{"CameraA":{"on_demand":true},"cameraa":{"on_demand":false}}"#,
            )],
        )
        .unwrap();
        assert_eq!(cfg.stream.streams.len(), 2);
        assert!(cfg.stream.streams["CameraA"].on_demand);
        assert!(!cfg.stream.streams["cameraa"].on_demand);
        assert!(!cfg.stream.streams.contains_key("FileStream"));
    }

    #[test]
    fn rejects_per_stream_environment_paths() {
        let error = apply(
            base_config(),
            &[("LIVE777__STREAM__CAMERAA__ON_DEMAND", "true")],
        )
        .unwrap_err();
        assert!(error.to_string().contains("LIVE777__STREAM"));
    }

    #[test]
    fn rejects_invalid_values_and_unknown_paths() {
        for entries in [
            &[("LIVE777__WEBRTC__ICE_LITE", "yes")][..],
            &[("LIVE777__WEBRTC__ICE_ADDRS", "udp://auto")][..],
            &[("LIVE777__HTTP__LISTEN", "not-an-addr")][..],
            &[("LIVE777__UNKNOWN", "value")][..],
            &[("LIVE777__HTTP__LISTEN__EXTRA", "value")][..],
        ] {
            let key = entries[0].0;
            let error = apply(base_config(), entries).unwrap_err();
            assert!(error.to_string().contains(key), "{error}: missing {key}");
        }
    }

    #[test]
    fn multi_var_errors_identify_only_the_offending_key_and_redact_values() {
        for (bad_key, bad_value, secret) in [
            ("LIVE777__HTTP__LISTEN", "not-an-addr", "not-an-addr"),
            ("LIVE777__HOOKS__ON_ERROR", "secret-bad", "secret-bad"),
            ("LIVE777__AUTH__TOKENS", "[123456]", "123456"),
            (
                "LIVE777__ICE_SERVERS",
                r#"[{"urls":["turn:turn.example.com"],"credential":987654}]"#,
                "987654",
            ),
        ] {
            let error = apply(
                base_config(),
                &[
                    ("LIVE777__AUTH__SECRET", "keep-secret-quiet"),
                    ("LIVE777__LOG__LEVEL", "debug"),
                    (bad_key, bad_value),
                ],
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains(bad_key), "{error}: missing {bad_key}");
            assert!(
                !error.contains("LIVE777__AUTH__SECRET"),
                "{error}: should not blame unrelated key"
            );
            assert!(
                !error.contains("LIVE777__LOG__LEVEL"),
                "{error}: should not blame unrelated key"
            );
            assert!(!error.contains(secret), "{error}: leaked value {secret}");
            assert!(
                !error.contains("keep-secret-quiet"),
                "{error}: leaked unrelated secret"
            );
        }
    }

    #[test]
    fn rejects_duplicate_and_parent_child_paths() {
        let error = apply(
            base_config(),
            &[
                ("LIVE777__HTTP__LISTEN", "127.0.0.1:7777"),
                ("LIVE777__HTTP__listen", "127.0.0.1:7778"),
            ],
        )
        .unwrap_err();
        assert!(error.to_string().contains("same config path"));

        let error = apply(
            base_config(),
            &[
                ("LIVE777__HTTP", r#"{"listen":"127.0.0.1:7777"}"#),
                ("LIVE777__HTTP__LISTEN", "127.0.0.1:7778"),
            ],
        )
        .unwrap_err();
        assert!(error.to_string().contains("conflicts"));
    }

    #[cfg(feature = "usage")]
    #[test]
    fn optional_usage_database_preserves_strings_and_clears_consistently() {
        let cfg = apply(
            liveion::config::Config::default(),
            &[("LIVE777__USAGE__DATABASE", "1234")],
        )
        .unwrap();
        assert_eq!(cfg.usage.database.as_deref(), Some("1234"));

        let cfg = apply(
            liveion::config::Config::default(),
            &[("LIVE777__USAGE__DATABASE", "[edge-1]")],
        )
        .unwrap();
        assert_eq!(cfg.usage.database.as_deref(), Some("[edge-1]"));

        let mut with_db = liveion::config::Config::default();
        with_db.usage.database = Some("/tmp/wal".to_string());
        let cfg = apply(with_db.clone(), &[("LIVE777__USAGE__DATABASE", "{edge}")]).unwrap();
        assert_eq!(cfg.usage.database.as_deref(), Some("{edge}"));
        assert!(
            apply(with_db.clone(), &[("LIVE777__USAGE__DATABASE", "")])
                .unwrap()
                .usage
                .database
                .is_none()
        );
        assert!(
            apply(with_db, &[("LIVE777__USAGE__DATABASE", "null")])
                .unwrap()
                .usage
                .database
                .is_none()
        );
    }

    #[cfg(not(feature = "usage"))]
    #[test]
    fn usage_section_reports_missing_feature() {
        let error = apply(base_config(), &[("LIVE777__USAGE__NODE_ID", "node-1")]).unwrap_err();
        assert!(error.to_string().contains("usage"));
    }

    #[cfg(feature = "net4mqtt")]
    #[test]
    fn net4mqtt_overrides_work_with_and_without_toml_section() {
        let cfg = apply(
            base_config(),
            &[
                ("LIVE777__NET4MQTT__ALIAS", "edge-1"),
                ("LIVE777__NET4MQTT__MQTT_URL", "mqtt://broker:1883"),
            ],
        )
        .unwrap();
        let net4mqtt = cfg.net4mqtt.unwrap();
        assert_eq!(net4mqtt.alias, "edge-1");
        assert_eq!(net4mqtt.mqtt_url, "mqtt://broker:1883");

        let with_section: liveion::config::Config = toml::from_str(
            r#"
[net4mqtt]
alias = "file-alias"
mqtt_url = "mqtt://file-broker:1883"
"#,
        )
        .unwrap();
        let updated = apply(
            with_section.clone(),
            &[("LIVE777__NET4MQTT__ALIAS", "env-alias")],
        )
        .unwrap()
        .net4mqtt
        .unwrap();
        assert_eq!(updated.alias, "env-alias");
        assert_eq!(updated.mqtt_url, "mqtt://file-broker:1883");

        assert!(
            apply(
                with_section.clone(),
                &[(
                    "LIVE777__NET4MQTT",
                    r#"{"alias":"obj","mqtt_url":"mqtt://obj:1883"}"#,
                )],
            )
            .unwrap()
            .net4mqtt
            .is_some()
        );
        assert!(
            apply(with_section.clone(), &[("LIVE777__NET4MQTT", "null")])
                .unwrap()
                .net4mqtt
                .is_none()
        );
        assert!(
            apply(with_section.clone(), &[("LIVE777__NET4MQTT", "")])
                .unwrap()
                .net4mqtt
                .is_none()
        );

        let error = apply(with_section, &[("LIVE777__NET4MQTT", "not-json-secret")])
            .unwrap_err()
            .to_string();
        assert!(error.contains("LIVE777__NET4MQTT"));
        assert!(!error.contains("not-json-secret"));
    }

    #[cfg(not(feature = "net4mqtt"))]
    #[test]
    fn net4mqtt_section_reports_missing_feature() {
        let error = apply(base_config(), &[("LIVE777__NET4MQTT__ALIAS", "edge-1")]).unwrap_err();
        assert!(error.to_string().contains("net4mqtt"));
    }

    #[cfg(feature = "recorder")]
    #[test]
    fn replaces_tagged_storage_and_rejects_nested_storage_paths() {
        let cfg = apply(
            liveion::config::Config::default(),
            &[
                ("LIVE777__RECORDER__MAX_RECORDING_SECONDS", "60"),
                ("LIVE777__RECORDER__NODE_ALIAS", "[edge-1]"),
                ("LIVE777__RECORDER__INDEX_PATH", "{index}"),
                ("LIVE777__RECORDER__UPLOAD__ENABLED", "true"),
                ("LIVE777__RECORDER__UPLOAD__CONCURRENCY", "4"),
                (
                    "LIVE777__RECORDER__STORAGE",
                    r#"{"type":"s3","bucket":"recordings","root":"/live777","secret_access_key":"1234"}"#,
                ),
            ],
        )
        .unwrap();
        assert_eq!(cfg.recorder.max_recording_seconds, 60);
        assert_eq!(cfg.recorder.node_alias.as_deref(), Some("[edge-1]"));
        assert_eq!(cfg.recorder.index_path.as_deref(), Some("{index}"));
        assert!(cfg.recorder.upload.enabled);
        assert_eq!(cfg.recorder.upload.concurrency, 4);
        match cfg.recorder.storage.clone() {
            storage::StorageConfig::S3 {
                bucket,
                root,
                secret_access_key,
                ..
            } => {
                assert_eq!(bucket, "recordings");
                assert_eq!(root, "/live777");
                assert_eq!(secret_access_key.as_deref(), Some("1234"));
            }
            other => panic!("expected S3 storage, got {other:?}"),
        }

        let error = apply(
            liveion::config::Config::default(),
            &[("LIVE777__RECORDER__STORAGE__BUCKET", "b")],
        )
        .unwrap_err();
        assert!(error.to_string().contains("LIVE777__RECORDER__STORAGE"));

        let error = apply(cfg.clone(), &[("LIVE777__RECORDER__STORAGE__TYPE", "fs")]).unwrap_err();
        assert!(error.to_string().contains("LIVE777__RECORDER__STORAGE"));

        let back_to_fs = apply(
            cfg.clone(),
            &[(
                "LIVE777__RECORDER__STORAGE",
                r#"{"type":"fs","root":"./local"}"#,
            )],
        )
        .unwrap();
        match back_to_fs.recorder.storage {
            storage::StorageConfig::Fs { root } => assert_eq!(root, "./local"),
            other => panic!("expected Fs storage, got {other:?}"),
        }

        let cleared = apply(
            cfg,
            &[
                ("LIVE777__RECORDER__NODE_ALIAS", "null"),
                ("LIVE777__RECORDER__INDEX_PATH", ""),
            ],
        )
        .unwrap();
        assert!(cleared.recorder.node_alias.is_none());
        assert!(cleared.recorder.index_path.is_none());
    }

    #[cfg(not(feature = "recorder"))]
    #[test]
    fn recorder_section_reports_missing_feature() {
        let error = apply(
            base_config(),
            &[("LIVE777__RECORDER__MAX_RECORDING_SECONDS", "60")],
        )
        .unwrap_err();
        assert!(error.to_string().contains("recorder"));
    }

    #[cfg(feature = "rtsp")]
    #[test]
    fn rtsp_overrides() {
        let cfg = apply(
            base_config(),
            &[
                ("LIVE777__RTSP__LISTEN", "127.0.0.1:0"),
                ("LIVE777__RTSP__MAX_CONNECTIONS", "32"),
                ("LIVE777__RTSP__SESSION_TIMEOUT", "120"),
                ("LIVE777__RTSP__REALM", "custom-realm"),
            ],
        )
        .unwrap();
        assert_eq!(cfg.rtsp.listen, "127.0.0.1:0");
        assert_eq!(cfg.rtsp.max_connections, 32);
        assert_eq!(cfg.rtsp.session_timeout, 120);
        assert_eq!(cfg.rtsp.realm, "custom-realm");
    }

    #[cfg(not(feature = "rtsp"))]
    #[test]
    fn rtsp_section_reports_missing_feature() {
        let error = apply(base_config(), &[("LIVE777__RTSP__LISTEN", "127.0.0.1:0")]).unwrap_err();
        assert!(error.to_string().contains("rtsp"));
    }
}
