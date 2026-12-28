//! Persistent configuration for scheduled mining-world provisioning and resets.

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::environment::Environment;
use sunrise_plugin_sdk::error::{SdkError, SdkResult};

pub const CONFIG_PATH: &str = "miningworlds.toml";
pub const DEFAULT_FALLBACK_WORLD: &str = "minecraft:overworld";

/// Reserved vanilla dimensions that must never be provisioned or reset as mining worlds.
pub fn is_reserved_world_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "overworld"
            | "minecraft:overworld"
            | "world"
            | "nether"
            | "the_nether"
            | "minecraft:the_nether"
            | "end"
            | "the_end"
            | "minecraft:the_end"
    )
}

/// One configurable resource world managed by the plugin.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MiningWorldConfig {
    pub name: String,
    pub environment: String,
    pub generator: Option<String>,
    pub seed: i64,
    pub seed_step: i64,
    pub reset_interval_seconds: u64,
}

impl MiningWorldConfig {
    #[must_use]
    pub fn normalized(mut self) -> Option<Self> {
        self.name = self.name.trim().to_ascii_lowercase();
        if self.name.is_empty() || is_reserved_world_name(&self.name) {
            return None;
        }
        self.environment = canonical_environment(&self.environment).to_owned();
        self.generator = self
            .generator
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        self.reset_interval_seconds = self.reset_interval_seconds.max(1);
        Some(self)
    }

    #[must_use]
    pub fn environment_kind(&self) -> Environment {
        match self.environment.as_str() {
            "nether" => Environment::Nether,
            "end" => Environment::TheEnd,
            "custom" => Environment::Custom,
            _ => Environment::Normal,
        }
    }
}

fn canonical_environment(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "nether" | "the_nether" | "minecraft:the_nether" => "nether",
        "end" | "the_end" | "minecraft:the_end" => "end",
        "custom" => "custom",
        _ => "normal",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MiningWorldsConfig {
    pub enabled: bool,
    pub reset_warning_seconds: u64,
    pub fallback_world: String,
    pub fallback_x: f64,
    pub fallback_y: f64,
    pub fallback_z: f64,
    pub worlds: Vec<MiningWorldConfig>,
}

impl Default for MiningWorldsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            reset_warning_seconds: 10,
            fallback_world: DEFAULT_FALLBACK_WORLD.to_owned(),
            fallback_x: 0.0,
            fallback_y: 64.0,
            fallback_z: 0.0,
            worlds: vec![
                MiningWorldConfig {
                    name: "mining_overworld".to_owned(),
                    environment: "normal".to_owned(),
                    generator: Some("normal".to_owned()),
                    seed: 1001,
                    seed_step: 1000,
                    reset_interval_seconds: 3600,
                },
                MiningWorldConfig {
                    name: "mining_nether".to_owned(),
                    environment: "nether".to_owned(),
                    generator: Some("nether".to_owned()),
                    seed: 2002,
                    seed_step: 1000,
                    reset_interval_seconds: 3600,
                },
                MiningWorldConfig {
                    name: "mining_end".to_owned(),
                    environment: "end".to_owned(),
                    generator: Some("end".to_owned()),
                    seed: 3003,
                    seed_step: 1000,
                    reset_interval_seconds: 3600,
                },
            ],
        }
    }
}

fn finite_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() { value } else { fallback }
}

impl MiningWorldsConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.reset_warning_seconds = self.reset_warning_seconds.min(300);
        self.fallback_world = self.fallback_world.trim().to_ascii_lowercase();
        if self.fallback_world.is_empty() {
            self.fallback_world = DEFAULT_FALLBACK_WORLD.to_owned();
        }
        self.fallback_x = finite_or(self.fallback_x, 0.0);
        self.fallback_y = finite_or(self.fallback_y, 64.0);
        self.fallback_z = finite_or(self.fallback_z, 0.0);
        let mut seen = Vec::new();
        let mut worlds = Vec::new();
        for world in self.worlds {
            let Some(world) = world.normalized() else {
                continue;
            };
            if seen.iter().any(|name: &String| name == &world.name) {
                continue;
            }
            seen.push(world.name.clone());
            worlds.push(world);
        }
        self.worlds = worlds;
        self
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<MiningWorldsConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<MiningWorldsConfig>(&raw)
            .map(MiningWorldsConfig::normalized)
            .map_err(|err| SdkError::ConfigError(format!("invalid {CONFIG_PATH}: {err}"))),
        None => Ok(MiningWorldsConfig::default().normalized()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &MiningWorldsConfig) -> SdkResult<()> {
    let normalized = config.clone().normalized();
    let raw = toml::to_string(&normalized)
        .map_err(|err| SdkError::ConfigError(format!("failed to render {CONFIG_PATH}: {err}")))?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sunrise_plugin_sdk::config::MemoryConfigStore;

    #[test]
    fn defaults_are_normalized_and_cover_three_dimensions() {
        let config = MiningWorldsConfig::default().normalized();
        assert!(config.enabled);
        assert_eq!(config.reset_warning_seconds, 10);
        assert_eq!(config.fallback_world, DEFAULT_FALLBACK_WORLD);
        assert_eq!(config.worlds.len(), 3);
        assert_eq!(config.worlds[0].name, "mining_overworld");
        assert_eq!(config.worlds[0].environment_kind(), Environment::Normal);
        assert_eq!(config.worlds[1].environment_kind(), Environment::Nether);
        assert_eq!(config.worlds[2].environment_kind(), Environment::TheEnd);
    }

    #[test]
    fn normalization_filters_reserved_duplicate_and_empty_worlds() {
        let config = MiningWorldsConfig {
            fallback_world: "  ".to_owned(),
            fallback_x: f64::NAN,
            reset_warning_seconds: 999,
            worlds: vec![
                MiningWorldConfig {
                    name: " OverWorld ".to_owned(),
                    environment: "normal".to_owned(),
                    generator: None,
                    seed: 1,
                    seed_step: 1,
                    reset_interval_seconds: 0,
                },
                MiningWorldConfig {
                    name: " Mining_A ".to_owned(),
                    environment: "the_end".to_owned(),
                    generator: Some("  ".to_owned()),
                    seed: 1,
                    seed_step: 1,
                    reset_interval_seconds: 0,
                },
                MiningWorldConfig {
                    name: "mining_a".to_owned(),
                    environment: "nether".to_owned(),
                    generator: Some("nether".to_owned()),
                    seed: 2,
                    seed_step: 1,
                    reset_interval_seconds: 5,
                },
            ],
            ..MiningWorldsConfig::default()
        }
        .normalized();
        assert_eq!(config.fallback_world, DEFAULT_FALLBACK_WORLD);
        assert_eq!(config.fallback_x, 0.0);
        assert_eq!(config.reset_warning_seconds, 300);
        assert_eq!(config.worlds.len(), 1);
        assert_eq!(config.worlds[0].name, "mining_a");
        assert_eq!(config.worlds[0].environment, "end");
        assert_eq!(config.worlds[0].generator, None);
        assert_eq!(config.worlds[0].reset_interval_seconds, 1);
    }

    #[test]
    fn config_roundtrips_through_config_store() -> SdkResult<()> {
        let store = MemoryConfigStore::new();
        assert_eq!(
            load_config(&store)?,
            MiningWorldsConfig::default().normalized()
        );
        let config = MiningWorldsConfig {
            reset_warning_seconds: 5,
            fallback_world: "lobby".to_owned(),
            ..MiningWorldsConfig::default()
        };
        save_config(&store, &config)?;
        let loaded = load_config(&store)?;
        assert_eq!(loaded.reset_warning_seconds, 5);
        assert_eq!(loaded.fallback_world, "lobby");
        Ok(())
    }
}
