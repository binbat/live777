use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde::de::{
    self, DeserializeOwned, Deserializer, IntoDeserializer, MapAccess, SeqAccess, Visitor,
};
use serde_json::Value;

pub(crate) struct EnvSpec {
    prefix: &'static str,
    whole_value_only: &'static [(&'static str, &'static str)],
    disabled_features: &'static [&'static str],
}

impl EnvSpec {
    fn whole_value_only_message(&self, path: &str) -> Option<&'static str> {
        self.whole_value_only
            .iter()
            .find(|(candidate, _)| *candidate == path)
            .map(|(_, message)| *message)
    }

    fn disabled_feature_section(&self, path: &str) -> Option<&'static str> {
        let section = path.split('.').next()?;
        self.disabled_features
            .iter()
            .copied()
            .find(|feature| *feature == section)
    }
}

pub(crate) trait EnvConfig: Serialize + DeserializeOwned {
    const ENV_SPEC: EnvSpec;
}

impl EnvConfig for liveion::config::Config {
    const ENV_SPEC: EnvSpec = EnvSpec {
        prefix: "LIVE777__",
        whole_value_only: &[
            (
                "stream",
                "per-stream paths are not supported; set LIVE777__STREAM to a JSON object",
            ),
            #[cfg(feature = "recorder")]
            (
                "recorder.storage",
                "nested recorder.storage paths are not supported; set LIVE777__RECORDER__STORAGE to a JSON object",
            ),
        ],
        disabled_features: &[
            #[cfg(not(feature = "usage"))]
            "usage",
            #[cfg(not(feature = "net4mqtt"))]
            "net4mqtt",
            #[cfg(not(feature = "recorder"))]
            "recorder",
            #[cfg(not(feature = "rtsp"))]
            "rtsp",
        ],
    };
}

impl EnvConfig for liveman::config::Config {
    const ENV_SPEC: EnvSpec = EnvSpec {
        prefix: "LIVEMAN__",
        whole_value_only: &[
            #[cfg(feature = "recorder")]
            (
                "recorder.storage",
                "nested recorder.storage paths are not supported; set LIVEMAN__RECORDER__STORAGE to a JSON object",
            ),
            #[cfg(feature = "usage")]
            (
                "usage.turns",
                "nested usage.turns paths are not supported; set LIVEMAN__USAGE__TURNS to a JSON array",
            ),
        ],
        disabled_features: &[
            #[cfg(not(feature = "usage"))]
            "usage",
            #[cfg(not(feature = "net4mqtt"))]
            "net4mqtt",
            #[cfg(not(feature = "recorder"))]
            "recorder",
        ],
    };
}

pub(crate) fn apply_env<T: EnvConfig>(config: T) -> Result<T> {
    apply_env_from(config, std::env::vars_os(), &T::ENV_SPEC)
}

struct Override {
    key: String,
    path: Vec<String>,
    value: String,
}

#[derive(Debug)]
struct EnvError(String);

impl EnvError {
    fn with_key(self, prefix: &str, key: &str) -> Self {
        if self.0.starts_with(prefix) {
            self
        } else {
            Self(format!("{key}: {}", self.0))
        }
    }

    fn from_json(key: &str, error: serde_json::Error) -> Self {
        Self(format!(
            "{key}: invalid value: {}",
            sanitize_error_message(&error.to_string())
        ))
    }

    fn from_base(error: serde_json::Error) -> Self {
        Self(sanitize_error_message(&error.to_string()))
    }
}

impl fmt::Display for EnvError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for EnvError {}

impl de::Error for EnvError {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self(sanitize_error_message(&message.to_string()))
    }
}

enum EnvTree<'a> {
    Leaf {
        key: &'a str,
        value: &'a str,
    },
    Branch {
        first_key: &'a str,
        children: BTreeMap<&'a str, EnvTree<'a>>,
    },
}

impl<'a> EnvTree<'a> {
    fn first_key(&self) -> &'a str {
        match self {
            Self::Leaf { key, .. } => key,
            Self::Branch { first_key, .. } => first_key,
        }
    }

    fn leaf_keys(&self, out: &mut Vec<&'a str>) {
        match self {
            Self::Leaf { key, .. } => out.push(key),
            Self::Branch { children, .. } => {
                for child in children.values() {
                    child.leaf_keys(out);
                }
            }
        }
    }

    fn first_leaf_path(&self, prefix: &str) -> (&'a str, String) {
        match self {
            Self::Leaf { key, .. } => (key, prefix.to_string()),
            Self::Branch { children, .. } => {
                let (segment, child) = children.iter().next().expect("branches are non-empty");
                let child_path = join_path(prefix, segment);
                child.first_leaf_path(&child_path)
            }
        }
    }
}

fn build_env_tree(overrides: &[Override]) -> EnvTree<'_> {
    let mut root = EnvTree::Branch {
        first_key: overrides[0].key.as_str(),
        children: BTreeMap::new(),
    };
    for item in overrides {
        let mut current = &mut root;
        let last_index = item.path.len() - 1;
        for (index, segment) in item.path.iter().enumerate() {
            let EnvTree::Branch { children, .. } = current else {
                unreachable!("conflict check prevents parent/child overrides");
            };
            if index == last_index {
                children.insert(
                    segment.as_str(),
                    EnvTree::Leaf {
                        key: item.key.as_str(),
                        value: item.value.as_str(),
                    },
                );
                break;
            }
            current = children
                .entry(segment.as_str())
                .or_insert_with(|| EnvTree::Branch {
                    first_key: item.key.as_str(),
                    children: BTreeMap::new(),
                });
        }
    }
    root
}

fn join_path(prefix: &str, segment: &str) -> String {
    if prefix.is_empty() {
        segment.to_string()
    } else {
        format!("{prefix}.{segment}")
    }
}

fn path_error(spec: &EnvSpec, key: &str, full_path: &str) -> EnvError {
    if let Some(feature) = spec.disabled_feature_section(full_path) {
        EnvError(format!(
            "{key}: config section \"{feature}\" requires the \"{feature}\" feature"
        ))
    } else {
        EnvError(format!("{key}: unknown config path {full_path:?}"))
    }
}

struct OverlayDeserializer<'a> {
    spec: &'static EnvSpec,
    base: Option<&'a Value>,
    env: Option<&'a EnvTree<'a>>,
    path: String,
}

impl<'a> OverlayDeserializer<'a> {
    fn unknown_path_error(&self, env: &'a EnvTree<'a>) -> EnvError {
        let (key, full_path) = env.first_leaf_path(&self.path);
        path_error(self.spec, key, &full_path)
    }

    fn require_leaf(
        &self,
        env: &'a EnvTree<'a>,
    ) -> std::result::Result<(&'a str, &'a str), EnvError> {
        match env {
            EnvTree::Leaf { key, value } => Ok((key, value)),
            EnvTree::Branch { .. } => Err(self.unknown_path_error(env)),
        }
    }

    fn base_or_err(&self) -> &'a Value {
        self.base.expect("base value exists when env is None")
    }
}

macro_rules! forward_int {
    ($method:ident, $visit:ident, $ty:ty) => {
        fn $method<V: Visitor<'de>>(
            self,
            visitor: V,
        ) -> std::result::Result<V::Value, Self::Error> {
            let Some(env) = self.env else {
                return self
                    .base_or_err()
                    .$method(visitor)
                    .map_err(EnvError::from_base);
            };
            let (key, raw) = self.require_leaf(env)?;
            let parsed =
                parse_int::<$ty>(raw).map_err(|error| EnvError(format!("{key}: {error}")))?;
            visitor
                .$visit(parsed)
                .map_err(|error: EnvError| error.with_key(self.spec.prefix, key))
        }
    };
}

impl<'de> Deserializer<'de> for OverlayDeserializer<'de> {
    type Error = EnvError;

    fn deserialize_any<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let Some(env) = self.env else {
            return self
                .base_or_err()
                .deserialize_any(visitor)
                .map_err(EnvError::from_base);
        };
        if matches!(env, EnvTree::Branch { .. })
            && let Some(message) = self.spec.whole_value_only_message(&self.path)
        {
            return Err(EnvError(format!("{}: {message}", env.first_key())));
        }
        match env {
            EnvTree::Leaf { value, .. } => match self.base {
                Some(Value::Bool(_)) => self.deserialize_bool(visitor),
                Some(Value::Number(number)) if number.is_u64() => self.deserialize_u64(visitor),
                Some(Value::Number(_)) => self.deserialize_i64(visitor),
                Some(Value::Array(_)) => self.deserialize_seq(visitor),
                Some(Value::Object(_)) => self.deserialize_map(visitor),
                Some(Value::Null) if value.is_empty() || *value == "null" => visitor.visit_none(),
                Some(Value::String(_)) | Some(Value::Null) | None => self.deserialize_str(visitor),
            },
            EnvTree::Branch { .. } => match self.base {
                Some(Value::Array(_)) => self.deserialize_seq(visitor),
                Some(Value::Object(_)) => self.deserialize_map(visitor),
                _ => Err(self.unknown_path_error(env)),
            },
        }
    }

    fn deserialize_bool<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let Some(env) = self.env else {
            return self
                .base_or_err()
                .deserialize_bool(visitor)
                .map_err(EnvError::from_base);
        };
        let (key, raw) = self.require_leaf(env)?;
        let parsed = parse_bool(raw).map_err(|error| EnvError(format!("{key}: {error}")))?;
        visitor
            .visit_bool(parsed)
            .map_err(|error: EnvError| error.with_key(self.spec.prefix, key))
    }

    forward_int!(deserialize_i8, visit_i8, i8);
    forward_int!(deserialize_i16, visit_i16, i16);
    forward_int!(deserialize_i32, visit_i32, i32);
    forward_int!(deserialize_i64, visit_i64, i64);
    forward_int!(deserialize_u8, visit_u8, u8);
    forward_int!(deserialize_u16, visit_u16, u16);
    forward_int!(deserialize_u32, visit_u32, u32);
    forward_int!(deserialize_u64, visit_u64, u64);

    fn deserialize_f32<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let Some(env) = self.env else {
            return self
                .base_or_err()
                .deserialize_f32(visitor)
                .map_err(EnvError::from_base);
        };
        let (key, raw) = self.require_leaf(env)?;
        let parsed = raw
            .parse::<f32>()
            .map_err(|_| EnvError(format!("{key}: expected a number")))?;
        visitor
            .visit_f32(parsed)
            .map_err(|error: EnvError| error.with_key(self.spec.prefix, key))
    }

    fn deserialize_f64<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let Some(env) = self.env else {
            return self
                .base_or_err()
                .deserialize_f64(visitor)
                .map_err(EnvError::from_base);
        };
        let (key, raw) = self.require_leaf(env)?;
        let parsed = raw
            .parse::<f64>()
            .map_err(|_| EnvError(format!("{key}: expected a number")))?;
        visitor
            .visit_f64(parsed)
            .map_err(|error: EnvError| error.with_key(self.spec.prefix, key))
    }

    fn deserialize_char<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_str(visitor)
    }

    fn deserialize_str<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let Some(env) = self.env else {
            return self
                .base_or_err()
                .deserialize_str(visitor)
                .map_err(EnvError::from_base);
        };
        let (key, raw) = self.require_leaf(env)?;
        visitor
            .visit_str(raw)
            .map_err(|error: EnvError| error.with_key(self.spec.prefix, key))
    }

    fn deserialize_string<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let Some(env) = self.env else {
            return self
                .base_or_err()
                .deserialize_bytes(visitor)
                .map_err(EnvError::from_base);
        };
        let (key, _) = self.require_leaf(env)?;
        Err(EnvError(format!("{key}: byte arrays are not supported")))
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let Some(env) = self.env else {
            return self
                .base_or_err()
                .deserialize_option(visitor)
                .map_err(EnvError::from_base);
        };
        if let EnvTree::Leaf { value, .. } = env
            && (value.is_empty() || *value == "null")
        {
            return visitor.visit_none();
        }
        visitor.visit_some(self)
    }

    fn deserialize_unit<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let Some(env) = self.env else {
            return self
                .base_or_err()
                .deserialize_unit(visitor)
                .map_err(EnvError::from_base);
        };
        Err(self.unknown_path_error(env))
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let Some(env) = self.env else {
            return self
                .base_or_err()
                .deserialize_seq(visitor)
                .map_err(EnvError::from_base);
        };
        if matches!(env, EnvTree::Branch { .. })
            && let Some(message) = self.spec.whole_value_only_message(&self.path)
        {
            return Err(EnvError(format!("{}: {message}", env.first_key())));
        }
        match env {
            EnvTree::Leaf { key, value } => {
                let json =
                    parse_json(value).map_err(|error| EnvError(format!("{key}: {error}")))?;
                if !json.is_array() {
                    return Err(EnvError(format!("{key}: expected a JSON array")));
                }
                json.deserialize_seq(visitor)
                    .map_err(|error| EnvError::from_json(key, error))
            }
            EnvTree::Branch { children, .. } => {
                let mut indexed = BTreeMap::new();
                for (segment, child) in children {
                    let child_key = child.first_key();
                    let index = parse_array_index(segment)
                        .map_err(|error| EnvError(format!("{child_key}: {error}")))?;
                    indexed.insert(index, (child_key, child));
                }
                let items = finalize_contiguous(&self.path, indexed)
                    .map_err(|error| EnvError(error.to_string()))?;
                visitor.visit_seq(OverlaySeqAccess {
                    spec: self.spec,
                    items: items.into_iter().enumerate(),
                    path: self.path,
                })
            }
        }
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let Some(env) = self.env else {
            return self
                .base_or_err()
                .deserialize_map(visitor)
                .map_err(EnvError::from_base);
        };
        if matches!(env, EnvTree::Branch { .. })
            && let Some(message) = self.spec.whole_value_only_message(&self.path)
        {
            return Err(EnvError(format!("{}: {message}", env.first_key())));
        }
        match env {
            EnvTree::Leaf { key, value } => {
                let json =
                    parse_json(value).map_err(|error| EnvError(format!("{key}: {error}")))?;
                if !json.is_object() {
                    return Err(EnvError(format!("{key}: expected a JSON object")));
                }
                json.deserialize_map(visitor)
                    .map_err(|error| EnvError::from_json(key, error))
            }
            EnvTree::Branch { children, .. } => {
                let base_map = self.base.and_then(Value::as_object);
                if let Some(base_map) = base_map {
                    for (field, child) in children {
                        if !base_map.contains_key(*field) {
                            let child_path = join_path(&self.path, field);
                            return Err(path_error(self.spec, child.first_key(), &child_path));
                        }
                    }
                }
                let prefix = self.spec.prefix;
                visitor
                    .visit_map(OverlayMapAccess::new(
                        self.spec, base_map, children, self.path,
                    ))
                    .map_err(|error| {
                        if error.0.starts_with(prefix) {
                            error
                        } else {
                            let mut keys = Vec::new();
                            env.leaf_keys(&mut keys);
                            EnvError(format!("{}: {}", keys.join(", "), error.0))
                        }
                    })
            }
        }
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let Some(env) = self.env else {
            return self
                .base_or_err()
                .deserialize_struct(name, fields, visitor)
                .map_err(EnvError::from_base);
        };
        if matches!(env, EnvTree::Branch { .. })
            && let Some(message) = self.spec.whole_value_only_message(&self.path)
        {
            return Err(EnvError(format!("{}: {message}", env.first_key())));
        }
        match env {
            EnvTree::Leaf { key, value } => {
                let json =
                    parse_json(value).map_err(|error| EnvError(format!("{key}: {error}")))?;
                if !json.is_object() {
                    return Err(EnvError(format!("{key}: expected a JSON object")));
                }
                json.deserialize_struct(name, fields, visitor)
                    .map_err(|error| EnvError::from_json(key, error))
            }
            EnvTree::Branch { children, .. } => {
                for (field, child) in children {
                    if !fields.contains(field) {
                        let child_path = join_path(&self.path, field);
                        return Err(path_error(self.spec, child.first_key(), &child_path));
                    }
                }
                let base_map = self.base.and_then(Value::as_object);
                visitor.visit_map(OverlayMapAccess::new(
                    self.spec, base_map, children, self.path,
                ))
            }
        }
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let Some(env) = self.env else {
            return self
                .base_or_err()
                .deserialize_enum(name, variants, visitor)
                .map_err(EnvError::from_base);
        };
        let (key, raw) = self.require_leaf(env)?;
        visitor
            .visit_enum(raw.into_deserializer())
            .map_err(|error: EnvError| error.with_key(self.spec.prefix, key))
    }

    fn deserialize_identifier<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        if let Some(env) = self.env {
            return Err(self.unknown_path_error(env));
        }
        visitor.visit_unit()
    }
}

struct OverlaySeqAccess<'a> {
    spec: &'static EnvSpec,
    items: std::iter::Enumerate<std::vec::IntoIter<&'a EnvTree<'a>>>,
    path: String,
}

impl<'de> SeqAccess<'de> for OverlaySeqAccess<'de> {
    type Error = EnvError;

    fn next_element_seed<T: de::DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> std::result::Result<Option<T::Value>, Self::Error> {
        let Some((index, env)) = self.items.next() else {
            return Ok(None);
        };
        let child_path = format!("{}.{index}", self.path);
        seed.deserialize(OverlayDeserializer {
            spec: self.spec,
            base: None,
            env: Some(env),
            path: child_path,
        })
        .map(Some)
    }
}

struct OverlayMapAccess<'a> {
    spec: &'static EnvSpec,
    base_map: Option<&'a serde_json::Map<String, Value>>,
    base_iter: Option<serde_json::map::Iter<'a>>,
    env_children: &'a BTreeMap<&'a str, EnvTree<'a>>,
    env_iter: std::collections::btree_map::Iter<'a, &'a str, EnvTree<'a>>,
    path: String,
    pending_base: Option<&'a Value>,
    pending_env: Option<(&'a str, &'a EnvTree<'a>)>,
}

impl<'a> OverlayMapAccess<'a> {
    fn new(
        spec: &'static EnvSpec,
        base_map: Option<&'a serde_json::Map<String, Value>>,
        env_children: &'a BTreeMap<&'a str, EnvTree<'a>>,
        path: String,
    ) -> Self {
        Self {
            spec,
            base_map,
            base_iter: base_map.map(|map| map.iter()),
            env_children,
            env_iter: env_children.iter(),
            path,
            pending_base: None,
            pending_env: None,
        }
    }
}

impl<'de> MapAccess<'de> for OverlayMapAccess<'de> {
    type Error = EnvError;

    fn next_key_seed<K: de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> std::result::Result<Option<K::Value>, Self::Error> {
        if let Some(base_iter) = &mut self.base_iter {
            for (key, value) in base_iter.by_ref() {
                if self.env_children.contains_key(key.as_str()) {
                    continue;
                }
                self.pending_base = Some(value);
                return seed.deserialize(key.as_str().into_deserializer()).map(Some);
            }
            self.base_iter = None;
        }
        if let Some((key, env)) = self.env_iter.next() {
            self.pending_env = Some((*key, env));
            return seed.deserialize((*key).into_deserializer()).map(Some);
        }
        Ok(None)
    }

    fn next_value_seed<V: de::DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        if let Some((key, env)) = self.pending_env.take() {
            let base = self.base_map.and_then(|map| map.get(key));
            return seed.deserialize(OverlayDeserializer {
                spec: self.spec,
                base,
                env: Some(env),
                path: join_path(&self.path, key),
            });
        }
        let base = self
            .pending_base
            .take()
            .expect("next_value_seed called after next_key_seed");
        seed.deserialize(OverlayDeserializer {
            spec: self.spec,
            base: Some(base),
            env: None,
            path: self.path.to_string(),
        })
    }
}

fn apply_env_from<T, I>(config: T, vars: I, spec: &'static EnvSpec) -> Result<T>
where
    T: Serialize + DeserializeOwned,
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let overrides = collect_overrides(vars, spec.prefix)?;
    if overrides.is_empty() {
        return Ok(config);
    }

    let base = serde_json::to_value(&config)
        .context("failed to serialize config before applying environment overrides")?;
    let env_tree = build_env_tree(&overrides);
    T::deserialize(OverlayDeserializer {
        spec,
        base: Some(&base),
        env: Some(&env_tree),
        path: String::new(),
    })
    .map_err(|error| anyhow!("{error}"))
}

fn collect_overrides<I>(vars: I, prefix: &str) -> Result<Vec<Override>>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut overrides = Vec::new();
    for (key, value) in vars {
        let Some(key) = key.to_str() else {
            continue;
        };
        let Some(raw_path) = key.strip_prefix(prefix) else {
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

fn finalize_contiguous<V>(path: &str, entries: BTreeMap<usize, (&str, V)>) -> Result<Vec<V>> {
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

fn parse_json(raw: &str) -> Result<Value> {
    serde_json::from_str(raw).map_err(|error| anyhow!("invalid JSON: {error}"))
}

fn sanitize_error_message(message: &str) -> String {
    for prefix in ["invalid type: ", "invalid value: ", "unknown variant "] {
        if let Some(rest) = message.strip_prefix(prefix) {
            let sanitized_prefix = prefix.trim_end();
            return match rest.find(", expected ") {
                Some(index) => format!("{sanitized_prefix}{}", &rest[index..]),
                None => sanitized_prefix.to_string(),
            };
        }
    }
    message.to_string()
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
        apply_env_from(
            config,
            vars(entries),
            &<liveion::config::Config as EnvConfig>::ENV_SPEC,
        )
    }

    fn apply_liveman(
        config: liveman::config::Config,
        entries: &[(&str, &str)],
    ) -> Result<liveman::config::Config> {
        apply_env_from(
            config,
            vars(entries),
            &<liveman::config::Config as EnvConfig>::ENV_SPEC,
        )
    }

    fn assert_all_value_paths_supported(path: &[String], value: &Value) {
        if !path.is_empty() {
            let key = format!(
                "{}{}",
                <liveion::config::Config as EnvConfig>::ENV_SPEC.prefix,
                path.join("__").to_ascii_uppercase()
            );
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
    fn overrides_webrtc_ice_external_ips_and_type() {
        let cfg = apply(
            base_config(),
            &[
                (
                    "LIVE777__WEBRTC__ICE_EXTERNAL_IPS",
                    r#"["1.1.1.1 / 10.6.0.4", "2001:db8::10"]"#,
                ),
                ("LIVE777__WEBRTC__ICE_EXTERNAL_IP_TYPE", "srflx"),
                ("LIVE777__WEBRTC__ICE_LITE", "false"),
            ],
        )
        .unwrap();
        assert_eq!(
            cfg.webrtc.ice_external_ips,
            vec!["1.1.1.1 / 10.6.0.4".to_string(), "2001:db8::10".to_string()]
        );
        assert_eq!(
            cfg.webrtc.ice_external_ip_type,
            api::webrtc::IceExternalIpType::Srflx
        );
        assert!(!cfg.webrtc.ice_lite);
        cfg.validate().unwrap();

        let indexed = apply(
            base_config(),
            &[
                ("LIVE777__WEBRTC__ICE_EXTERNAL_IPS__0", "203.0.113.10"),
                ("LIVE777__WEBRTC__ICE_EXTERNAL_IPS__1", "2001:db8::10"),
            ],
        )
        .unwrap();
        assert_eq!(
            indexed.webrtc.ice_external_ips,
            vec!["203.0.113.10".to_string(), "2001:db8::10".to_string()]
        );
        assert_eq!(
            indexed.webrtc.ice_external_ip_type,
            api::webrtc::IceExternalIpType::Host
        );
        indexed.validate().unwrap();

        let srflx_with_lite = apply(
            base_config(),
            &[
                ("LIVE777__WEBRTC__ICE_EXTERNAL_IPS", r#"["203.0.113.10"]"#),
                ("LIVE777__WEBRTC__ICE_EXTERNAL_IP_TYPE", "srflx"),
            ],
        )
        .unwrap();
        assert!(srflx_with_lite.webrtc.ice_lite);
        let err = srflx_with_lite.validate().unwrap_err().to_string();
        assert!(err.contains("ice_lite = false"), "unexpected error: {err}");

        assert!(
            apply(
                base_config(),
                &[("LIVE777__WEBRTC__ICE_EXTERNAL_IP_TYPE", "relay")],
            )
            .is_err()
        );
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

        let error = apply(base_config(), &[("LIVE777__HOOKS__UNKNOWN", "1")])
            .unwrap_err()
            .to_string();
        assert!(error.contains("LIVE777__HOOKS__UNKNOWN"), "{error}");
        assert!(error.contains("unknown config path"), "{error}");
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
            apply(with_db.clone(), &[("LIVE777__USAGE__DATABASE", "null")])
                .unwrap()
                .usage
                .database
                .is_none()
        );
        let error = apply(with_db, &[("LIVE777__USAGE__DATABASE__EXTRA", "x")])
            .unwrap_err()
            .to_string();
        assert!(error.contains("LIVE777__USAGE__DATABASE__EXTRA"), "{error}");
        assert!(error.contains("unknown config path"), "{error}");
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

    fn assert_all_liveman_value_paths_supported(path: &[String], value: &Value) {
        if !path.is_empty() {
            let key = format!(
                "{}{}",
                <liveman::config::Config as EnvConfig>::ENV_SPEC.prefix,
                path.join("__").to_ascii_uppercase()
            );
            let raw = match value {
                Value::String(text) => text.clone(),
                Value::Bool(flag) => flag.to_string(),
                Value::Number(number) => number.to_string(),
                Value::Null => "null".to_string(),
                Value::Array(_) | Value::Object(_) => serde_json::to_string(value).unwrap(),
            };
            let result = apply_liveman(liveman::config::Config::default(), &[(&key, &raw)]);
            assert!(result.is_ok(), "failed for {key}={raw}: {result:?}");

            if value.is_array() && path != ["usage", "turns"] {
                let path_refs: Vec<&str> = path.iter().map(String::as_str).collect();
                let indexed_entries: Vec<(String, &'static str)> = match path_refs.as_slice() {
                    ["liveion"] | ["nodes"] => vec![(format!("{key}__0__ALIAS"), "node-0")],
                    ["node_rules"] => vec![(format!("{key}__0__PATTERN"), "edge-*")],
                    ["auth", "accounts"] => vec![(format!("{key}__0__USERNAME"), "admin")],
                    ["extra_ice", "ice_servers"] => {
                        vec![(format!("{key}__0__URLS__0"), "stun:stun.example.com:3478")]
                    }
                    _ => vec![(format!("{key}__0"), "value")],
                };
                let borrowed: Vec<(&str, &str)> = indexed_entries
                    .iter()
                    .map(|(k, v)| (k.as_str(), *v))
                    .collect();
                let indexed_result = apply_liveman(liveman::config::Config::default(), &borrowed);
                assert!(
                    indexed_result.is_ok(),
                    "failed for {indexed_entries:?}: {indexed_result:?}"
                );
            }
        }

        if path == ["recorder", "storage"] || path == ["usage", "turns"] {
            return;
        }

        if let Value::Object(map) = value {
            for (field, child) in map {
                let mut child_path = path.to_vec();
                child_path.push(field.clone());
                assert_all_liveman_value_paths_supported(&child_path, child);
            }
        }
    }

    #[test]
    fn all_liveman_config_fields_are_covered_by_env_paths() {
        #[cfg_attr(not(feature = "net4mqtt"), allow(unused_mut))]
        let mut cfg = liveman::config::Config::default();
        cfg.extra_ice.coturn = Some(Default::default());
        cfg.extra_ice.cloudflare = Some(Default::default());
        #[cfg(feature = "net4mqtt")]
        {
            cfg.net4mqtt = Some(Default::default());
        }
        let value = serde_json::to_value(cfg).unwrap();
        assert_all_liveman_value_paths_supported(&[], &value);
    }

    #[test]
    fn liveman_overrides_scalars_arrays_nodes_and_optional_sections() {
        let mut base = liveman::config::Config::default();
        base.auth.tokens = vec!["old-0".to_string(), "old-1".to_string()];
        base.extra_ice.cloudflare = Some(liveman::config::Cloudflare {
            key_id: "old-id".to_string(),
            api_token: "old-token".to_string(),
            ttl: 60,
        });

        let cfg = apply_liveman(
            base,
            &[
                ("LIVEMAN__HTTP__LISTEN", "127.0.0.1:0"),
                ("LIVEMAN__HTTP__PUBLIC", "https://live.example.com"),
                ("LIVEMAN__DATABASE__URL", "sqlite://./env.db?mode=rwc"),
                ("LIVEMAN__CASCADE__MODE", "pull"),
                ("LIVEMAN__CASCADE__CHECK_TICK_TIME", "30000"),
                ("LIVEMAN__AUTH__TOKENS__0", "only-token"),
                ("LIVEMAN__AUTH__ACCOUNTS__0__USERNAME", "admin"),
                ("LIVEMAN__AUTH__ACCOUNTS__0__PASSWORD", "1234"),
                ("LIVEMAN__NODES__0__ALIAS", "edge-0"),
                ("LIVEMAN__NODES__0__URL", "http://127.0.0.1:17777"),
                ("LIVEMAN__NODES__0__TOKEN", "5678"),
                ("LIVEMAN__NODES__0__MODE", "sse"),
                ("LIVEMAN__NODES__0__SUB_MAX", "2"),
                ("LIVEMAN__NODE_RULES__0__PATTERN", "edge-*"),
                ("LIVEMAN__NODE_RULES__0__SUB_MAX", "4"),
                (
                    "LIVEMAN__EXTRA_ICE__COTURN__URLS__0",
                    "turn:turn.example.com:3478",
                ),
                ("LIVEMAN__EXTRA_ICE__COTURN__SECRET", "9999"),
                ("LIVEMAN__EXTRA_ICE__CLOUDFLARE", "null"),
                ("LIVEMAN__AUTO_RECORD__AUTO_STREAMS__0", "cam-*"),
            ],
        )
        .unwrap();
        assert_eq!(cfg.http.listen.to_string(), "127.0.0.1:0");
        assert_eq!(cfg.http.public, "https://live.example.com");
        assert_eq!(cfg.database.url, "sqlite://./env.db?mode=rwc");
        assert!(matches!(
            cfg.cascade.mode,
            liveman::config::CascadeMode::Pull
        ));
        assert_eq!(cfg.cascade.check_tick_time.0, 30_000);
        assert_eq!(cfg.auth.tokens, ["only-token"]);
        assert_eq!(cfg.auth.accounts.len(), 1);
        assert_eq!(cfg.auth.accounts[0].username, "admin");
        assert_eq!(cfg.auth.accounts[0].password, "1234");
        assert_eq!(cfg.nodes.len(), 1);
        assert_eq!(cfg.nodes[0].alias, "edge-0");
        assert_eq!(cfg.nodes[0].token, "5678");
        assert_eq!(cfg.nodes[0].mode, liveman::config::UpdateMode::Sse);
        assert_eq!(cfg.nodes[0].sub_max, Some(2));
        assert_eq!(cfg.node_rules.len(), 1);
        assert_eq!(cfg.node_rules[0].pattern, "edge-*");
        assert_eq!(cfg.node_rules[0].sub_max, Some(4));
        let coturn = cfg.extra_ice.coturn.as_ref().unwrap();
        assert_eq!(coturn.urls, ["turn:turn.example.com:3478"]);
        assert_eq!(coturn.secret, "9999");
        assert!(cfg.extra_ice.cloudflare.is_none());
        assert_eq!(cfg.auto_record.auto_streams, ["cam-*"]);
        let mut cfg = cfg;
        cfg.validate().unwrap();
    }

    #[cfg(feature = "usage")]
    #[test]
    fn liveman_usage_turns_require_whole_json_array() {
        let cfg = apply_liveman(
            liveman::config::Config::default(),
            &[(
                "LIVEMAN__USAGE__TURNS",
                r#"[{"kind":"coturn","id":"turn-1","urls":["turn:turn.example.com:3478"],"secret":"1234"}]"#,
            )],
        )
        .unwrap();
        assert_eq!(cfg.usage.turns.len(), 1);

        let error = apply_liveman(
            liveman::config::Config::default(),
            &[("LIVEMAN__USAGE__TURNS__0__ID", "turn-1")],
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("LIVEMAN__USAGE__TURNS"), "{error}");
    }

    #[cfg(not(feature = "usage"))]
    #[test]
    fn liveman_usage_section_reports_missing_feature() {
        let error = apply_liveman(
            liveman::config::Config::default(),
            &[("LIVEMAN__USAGE__TURNS", "[]")],
        )
        .unwrap_err();
        assert!(error.to_string().contains("usage"));
    }

    #[cfg(feature = "recorder")]
    #[test]
    fn liveman_recorder_storage_requires_whole_json_object() {
        let cfg = apply_liveman(
            liveman::config::Config::default(),
            &[(
                "LIVEMAN__RECORDER__STORAGE",
                r#"{"type":"s3","bucket":"b","root":"/","secret_access_key":"1234"}"#,
            )],
        )
        .unwrap();
        assert!(matches!(
            cfg.recorder.storage,
            storage::StorageConfig::S3 { .. }
        ));

        let error = apply_liveman(
            liveman::config::Config::default(),
            &[("LIVEMAN__RECORDER__STORAGE__BUCKET", "b")],
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("LIVEMAN__RECORDER__STORAGE"), "{error}");
    }

    #[cfg(not(feature = "recorder"))]
    #[test]
    fn liveman_recorder_section_reports_missing_feature() {
        let error = apply_liveman(
            liveman::config::Config::default(),
            &[("LIVEMAN__RECORDER__STORAGE", "{}")],
        )
        .unwrap_err();
        assert!(error.to_string().contains("recorder"));
    }

    #[cfg(feature = "net4mqtt")]
    #[test]
    fn liveman_net4mqtt_overrides_and_disables() {
        let cfg = apply_liveman(
            liveman::config::Config::default(),
            &[
                ("LIVEMAN__NET4MQTT__ALIAS", "mgr-0"),
                ("LIVEMAN__NET4MQTT__LISTEN", "127.0.0.1:1077"),
            ],
        )
        .unwrap();
        let net4mqtt = cfg.net4mqtt.unwrap();
        assert_eq!(net4mqtt.alias, "mgr-0");
        assert_eq!(net4mqtt.listen.to_string(), "127.0.0.1:1077");

        let with_net4mqtt = liveman::config::Config {
            net4mqtt: Some(Default::default()),
            ..Default::default()
        };
        assert!(
            apply_liveman(with_net4mqtt, &[("LIVEMAN__NET4MQTT", "null")])
                .unwrap()
                .net4mqtt
                .is_none()
        );
    }

    #[cfg(not(feature = "net4mqtt"))]
    #[test]
    fn liveman_net4mqtt_section_reports_missing_feature() {
        let error = apply_liveman(
            liveman::config::Config::default(),
            &[("LIVEMAN__NET4MQTT__ALIAS", "mgr-0")],
        )
        .unwrap_err();
        assert!(error.to_string().contains("net4mqtt"));
    }
}
