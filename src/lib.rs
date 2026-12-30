#![forbid(unsafe_code)]
//! `sunrise-miningworlds`: scheduled resource-world provisioning, evacuation and seed rotation.

pub mod config;
pub mod engine;
pub mod sdk_plugin;
pub mod service;
pub mod storage;

use std::sync::Arc;

use sunrise_plugin_sdk::folia::FoliaTaskId;
use sunrise_plugin_sdk::plugin::PluginMeta;

pub const PLUGIN_NAME: &str = "sunrise-miningworlds";

pub struct MiningWorldsPlugin {
    meta: PluginMeta,
    service: Arc<MiningWorldsService>,
    tick_task: Option<FoliaTaskId>,
}

impl MiningWorldsPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self {
            meta: sdk_plugin::plugin_meta(),
            service: Arc::new(MiningWorldsService::new(
                config::MiningWorldsConfig::default(),
            )),
            tick_task: None,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<MiningWorldsService> {
        Arc::clone(&self.service)
    }
}

impl Default for MiningWorldsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

pub use config::{
    CONFIG_PATH, DEFAULT_FALLBACK_WORLD, MiningWorldConfig, MiningWorldsConfig,
    is_reserved_world_name, load_config, save_config,
};
pub use engine::{MINING_PREFIX, ManagedWorldState, MiningWorldsEngine, PendingReset, PendingStep};
pub use sdk_plugin::{COMMAND_NAME, PERMISSION_NODE, panel_descriptor, plugin_meta};
pub use service::MiningWorldsService;
