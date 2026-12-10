//! `config.yaml` as a YAML-1.1-resolved value tree plus typed getters.
//!
//! The tree is a `serde_json::Value` (insertion-ordered maps); YAML 1.1 scalars
//! (`on`/`off`/`yes`/`no`, `0x`, sexagesimal, ...) are resolved while loading.
//! Defaults come from upstream `hermes_cli/config_defaults.py`, generated once
//! into JSON by `tools/fixtures/dump_config_defaults.py`.

use serde_json::Value;

/// Upstream `_config_version` at the pin (`hermes_cli/config_defaults.py:2663`).
pub const CONFIG_VERSION: u64 = 57;

/// Effective configuration: user values deep-merged over upstream defaults.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// Merged tree (defaults + user file), env refs expanded.
    pub tree: Value,
}

impl Config {
    /// Dotted-path lookup (`"memory.memory_char_limit"`).
    pub fn get(&self, path: &str) -> Option<&Value> {
        path.split('.').try_fold(&self.tree, |v, k| v.get(k))
    }

    pub fn get_bool(&self, path: &str) -> Option<bool> {
        self.get(path)?.as_bool()
    }

    pub fn get_i64(&self, path: &str) -> Option<i64> {
        self.get(path)?.as_i64()
    }

    pub fn get_str(&self, path: &str) -> Option<&str> {
        self.get(path)?.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotted_get_walks_nested_maps() {
        let c = Config {
            tree: serde_json::json!({"memory": {"memory_char_limit": 2200}}),
        };
        assert_eq!(c.get_i64("memory.memory_char_limit"), Some(2200));
        assert_eq!(c.get("memory.missing"), None);
        assert_eq!(c.get("memory.memory_char_limit.deeper"), None);
    }
}
