//! Unknown-key detection for `vyn doctor` (FND-09).
//!
//! Loading stays lenient (`Config` and `PluginDef` have no
//! `deny_unknown_fields`, so old configs keep working). This module re-reads
//! the same files with `serde_ignored` and reports every key serde skipped,
//! with the closest known key when one is near enough to be a typo.

use std::path::{Path, PathBuf};

use serde::de::{self, Deserialize, Deserializer, Visitor};

use super::config::{resolve_plugins_dir, Config, PluginDef};

/// Keys vynm reads from the kernel config file; not typos.
const VYNM_KEYS: &[&str] = &[
    "registry_url",
    "marketplace_public_key",
    "registry_cache_ttl_secs",
    "allow_unsigned",
    "registries",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownKey {
    pub file: PathBuf,
    /// Dotted path, e.g. `plugins.0.restat` or `bridge.host`.
    pub path: String,
    /// Closest known key at the same level, if any.
    pub suggestion: Option<&'static str>,
}

/// Unknown keys in the config file and every `plugins.d/*.yaml` drop-in.
/// Parse errors are not reported here: `load_config` already fails on them.
pub fn unknown_keys(config_path: &str) -> Vec<UnknownKey> {
    let mut out = Vec::new();
    let Ok(content) = std::fs::read_to_string(config_path) else {
        return out;
    };
    let mut paths = Vec::new();
    let de = serde_yaml::Deserializer::from_str(&content);
    let Ok(cfg) = serde_ignored::deserialize(de, |p| paths.push(p.to_string())) else {
        return out;
    };
    let cfg: Config = cfg;
    let main = PathBuf::from(config_path);
    for p in paths {
        if VYNM_KEYS.contains(&p.as_str()) {
            continue;
        }
        out.push(UnknownKey {
            file: main.clone(),
            suggestion: suggest(&p),
            path: p,
        });
    }
    let dir = resolve_plugins_dir(config_path, cfg.plugins_dir.as_deref());
    out.extend(dropin_unknown_keys(&dir));
    out
}

fn dropin_unknown_keys(dir: &Path) -> Vec<UnknownKey> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut files: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "yaml" || e == "yml"))
        .collect();
    files.sort();
    for file in files {
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue;
        };
        let mut paths = Vec::new();
        let de = serde_yaml::Deserializer::from_str(&content);
        let r: Result<PluginDef, _> = serde_ignored::deserialize(de, |p| paths.push(p.to_string()));
        if r.is_err() {
            continue;
        }
        for p in paths {
            out.push(UnknownKey {
                file: file.clone(),
                suggestion: closest(&p, struct_fields::<PluginDef>()),
                path: p,
            });
        }
    }
    out
}

/// Suggestion for a path in the main config: top-level keys and keys of
/// inline `plugins:` entries; deeper paths get none.
fn suggest(path: &str) -> Option<&'static str> {
    let parts: Vec<&str> = path.split('.').collect();
    match parts.as_slice() {
        [key] => closest(key, struct_fields::<Config>()),
        ["plugins", idx, key] if idx.parse::<usize>().is_ok() => {
            closest(key, struct_fields::<PluginDef>())
        }
        _ => None,
    }
}

fn closest(key: &str, known: &'static [&'static str]) -> Option<&'static str> {
    let max = (key.len() / 3).max(2);
    known
        .iter()
        .map(|k| (levenshtein(key, k), *k))
        .filter(|(d, _)| *d <= max)
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != *cb);
            cur.push(sub.min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Field names of a derived struct, read from what its `Deserialize` impl
/// passes to `deserialize_struct`.
fn struct_fields<'de, T: Deserialize<'de>>() -> &'static [&'static str] {
    struct Probe<'a>(&'a mut &'static [&'static str]);
    #[derive(Debug)]
    struct Stop;
    impl std::fmt::Display for Stop {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("stop")
        }
    }
    impl std::error::Error for Stop {}
    impl de::Error for Stop {
        fn custom<M: std::fmt::Display>(_: M) -> Self {
            Stop
        }
    }
    impl<'de> Deserializer<'de> for Probe<'_> {
        type Error = Stop;
        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Stop> {
            Err(Stop)
        }
        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _: &'static str,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Stop> {
            *self.0 = fields;
            Err(Stop)
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }
    let mut fields: &'static [&'static str] = &[];
    let _ = T::deserialize(Probe(&mut fields));
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, body: &str) -> String {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn typos_are_reported_with_the_closest_key() {
        let d = tempfile::tempdir().unwrap();
        let cfg = write(
            d.path(),
            "config.yaml",
            "socket_path: /tmp/x.sock\nlog_levle: info\nregistry_url: https://r\n\
             plugins:\n  - id: a\n    binary: /bin/true\n    restat: always\n",
        );
        write(
            d.path(),
            "plugins.d/b.yaml",
            "id: b\nbinary: /bin/true\nlazzy: true\n",
        );
        let got = unknown_keys(&cfg);
        let pairs: Vec<(String, Option<&str>)> =
            got.iter().map(|u| (u.path.clone(), u.suggestion)).collect();
        assert_eq!(
            pairs,
            vec![
                ("log_levle".into(), Some("log_level")),
                ("plugins.0.restat".into(), Some("restart")),
                ("lazzy".into(), Some("lazy")),
            ]
        );
        assert!(got[2].file.ends_with("plugins.d/b.yaml"));
    }

    #[test]
    fn clean_config_has_no_unknown_keys() {
        let d = tempfile::tempdir().unwrap();
        let cfg = write(
            d.path(),
            "config.yaml",
            "socket_path: /tmp/x.sock\nplugins: []\n",
        );
        assert!(unknown_keys(&cfg).is_empty());
    }

    #[test]
    fn far_keys_get_no_suggestion() {
        assert_eq!(closest("zzzzzzzz", struct_fields::<PluginDef>()), None);
        assert!(struct_fields::<Config>().contains(&"socket_path"));
    }
}
