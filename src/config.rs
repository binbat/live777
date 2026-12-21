use std::ffi::OsString;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

const ENV_PREFIX: &str = "LIVE777__";

pub fn apply_env<T>(config: T) -> Result<T>
where
    T: Serialize + DeserializeOwned,
{
    apply_env_from(config, std::env::vars_os())
}

struct Override {
    key: String,
    path: Vec<String>,
    value: String,
}

fn apply_env_from<T, I>(config: T, vars: I) -> Result<T>
where
    T: Serialize + DeserializeOwned,
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let overrides = collect_overrides(vars)?;
    if overrides.is_empty() {
        return Ok(config);
    }

    let keys = overrides
        .iter()
        .map(|item| item.key.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let mut value = serde_json::to_value(config)
        .context("failed to serialize config before applying environment overrides")?;
    for item in &overrides {
        apply_override(&mut value, item)?;
    }
    serde_json::from_value(value).map_err(|error| {
        anyhow!("environment overrides [{keys}] produced an invalid configuration: {error}")
    })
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

fn apply_override(root: &mut Value, item: &Override) -> Result<()> {
    let path = item.path.join(".");
    if item.path.len() > 1 && item.path[0] == "stream" {
        bail!(
            "{}: per-stream paths are not supported; set LIVE777__STREAM to a JSON object",
            item.key
        );
    }

    let mut parent = root;
    for segment in &item.path[..item.path.len() - 1] {
        parent = parent
            .as_object_mut()
            .and_then(|object| object.get_mut(segment))
            .ok_or_else(|| anyhow!("{}: unknown config path {path:?}", item.key))?;
    }

    let leaf = item.path.last().expect("config paths are non-empty");
    let current = parent
        .as_object_mut()
        .and_then(|object| object.get_mut(leaf))
        .ok_or_else(|| anyhow!("{}: unknown config path {path:?}", item.key))?;
    *current =
        parse_value(current, &item.value).map_err(|error| anyhow!("{}: {error}", item.key))?;
    Ok(())
}

fn parse_value(current: &Value, raw: &str) -> Result<Value> {
    match current {
        Value::String(_) => Ok(Value::String(raw.to_string())),
        Value::Bool(_) => match raw {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => bail!("expected true or false"),
        },
        Value::Number(_) => {
            let value = parse_json(raw)?;
            if !value.is_number() {
                bail!("expected a number");
            }
            Ok(value)
        }
        Value::Array(_) => {
            let value = parse_json(raw)?;
            if !value.is_array() {
                bail!("expected a JSON array");
            }
            Ok(value)
        }
        Value::Object(_) => {
            let value = parse_json(raw)?;
            if !value.is_object() {
                bail!("expected a JSON object");
            }
            Ok(value)
        }
        Value::Null => {
            if raw == "null" {
                Ok(Value::Null)
            } else if matches!(raw.trim_start().chars().next(), Some('[' | '{')) {
                parse_json(raw)
            } else {
                Ok(Value::String(raw.to_string()))
            }
        }
    }
}

fn parse_json(raw: &str) -> Result<Value> {
    serde_json::from_str(raw).map_err(|error| anyhow!("invalid JSON: {error}"))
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
            ],
        )
        .unwrap();
        assert_eq!(cfg.http.listen.to_string(), "127.0.0.1:0");
        assert_eq!(cfg.log.level, "debug");
        assert_eq!(cfg.auth.secret, "1234");
        assert!(!cfg.webrtc.ice_lite);
        assert_eq!(cfg.strategy.auto_delete_whip.0, 60_000);
        cfg.validate().unwrap();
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
    fn nullable_strings_remain_strings() {
        let cfg = apply(
            liveion::config::Config::default(),
            &[("LIVE777__USAGE__DATABASE", "1234")],
        )
        .unwrap();
        assert_eq!(cfg.usage.database.as_deref(), Some("1234"));
    }

    #[cfg(feature = "recorder")]
    #[test]
    fn replaces_tagged_storage_objects() {
        let cfg = apply(
            liveion::config::Config::default(),
            &[
                ("LIVE777__RECORDER__MAX_RECORDING_SECONDS", "60"),
                (
                    "LIVE777__RECORDER__STORAGE",
                    r#"{"type":"s3","bucket":"recordings","root":"/live777","secret_access_key":"1234"}"#,
                ),
            ],
        )
        .unwrap();
        assert_eq!(cfg.recorder.max_recording_seconds, 60);
        match cfg.recorder.storage {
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
    }
}
