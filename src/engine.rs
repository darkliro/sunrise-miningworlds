//! Deterministic mining-world state: seeds, schedules, reset countdown, audit queue and panel.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::environment::Environment;
use sunrise_plugin_sdk::ops::AuditRecord;

use crate::PLUGIN_NAME;
use crate::config::{MiningWorldsConfig, is_reserved_world_name};

pub const MINING_PREFIX: &str = "[MiningWorlds]";

#[derive(Clone, Debug, PartialEq)]
pub struct ManagedWorldState {
    pub name: String,
    pub environment: Environment,
    pub environment_name: String,
    pub generator: Option<String>,
    pub seed: i64,
    pub seed_step: i64,
    pub reset_interval_seconds: u64,
    pub provisioned: bool,
    pub active_players: usize,
    pub reset_count: u64,
    pub last_reset_millis: Option<u64>,
    pub next_reset_millis: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingReset {
    pub world: String,
    pub seed: Option<i64>,
    pub actor: String,
    pub started_millis: u64,
    pub total_seconds: u64,
    pub last_announced_seconds: u64,
}

impl PendingReset {
    #[must_use]
    pub fn remaining_seconds(&self, now_millis: u64) -> u64 {
        let elapsed = now_millis.saturating_sub(self.started_millis) / 1000;
        self.total_seconds.saturating_sub(elapsed)
    }
}

/// Crash-safe snapshot of runtime world state persisted under the plugin data directory.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MiningWorldsState {
    pub version: u32,
    #[serde(default)]
    pub total_resets: u64,
    #[serde(default)]
    pub worlds: BTreeMap<String, PersistedWorldState>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PersistedWorldState {
    pub seed: i64,
    pub provisioned: bool,
    pub reset_count: u64,
    pub last_reset_millis: Option<u64>,
    pub next_reset_millis: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingStep {
    Waiting,
    Announce {
        world: String,
        remaining_seconds: u64,
    },
    Execute(PendingReset),
}

pub struct MiningWorldsEngine {
    config: MiningWorldsConfig,
    worlds: Vec<ManagedWorldState>,
    pending_reset: Option<PendingReset>,
    pending_audit: Vec<AuditRecord>,
    revision: u64,
    last_now_millis: u64,
    total_resets: u64,
}

impl MiningWorldsEngine {
    #[must_use]
    pub fn new(config: MiningWorldsConfig) -> Self {
        let config = config.normalized();
        let worlds = config
            .worlds
            .iter()
            .map(|world| ManagedWorldState {
                name: world.name.clone(),
                environment: world.environment_kind(),
                environment_name: world.environment.clone(),
                generator: world.generator.clone(),
                seed: world.seed,
                seed_step: world.seed_step,
                reset_interval_seconds: world.reset_interval_seconds,
                provisioned: false,
                active_players: 0,
                reset_count: 0,
                last_reset_millis: None,
                next_reset_millis: None,
            })
            .collect();
        Self {
            config,
            worlds,
            pending_reset: None,
            pending_audit: Vec::new(),
            revision: 1,
            last_now_millis: 0,
            total_resets: 0,
        }
    }

    #[must_use]
    pub fn config(&self) -> &MiningWorldsConfig {
        &self.config
    }

    pub fn replace_config(&mut self, config: MiningWorldsConfig) {
        let config = config.normalized();
        let previous = std::mem::take(&mut self.worlds);
        self.worlds = config
            .worlds
            .iter()
            .map(|world| ManagedWorldState {
                name: world.name.clone(),
                environment: world.environment_kind(),
                environment_name: world.environment.clone(),
                generator: world.generator.clone(),
                seed: world.seed,
                seed_step: world.seed_step,
                reset_interval_seconds: world.reset_interval_seconds,
                provisioned: false,
                active_players: 0,
                reset_count: 0,
                last_reset_millis: None,
                next_reset_millis: None,
            })
            .collect();
        for old in previous {
            if let Some(existing) = self
                .worlds
                .iter_mut()
                .find(|world| world.name.eq_ignore_ascii_case(&old.name))
            {
                existing.seed = old.seed;
                existing.provisioned = old.provisioned;
                existing.active_players = old.active_players;
                existing.reset_count = old.reset_count;
                existing.last_reset_millis = old.last_reset_millis;
                existing.next_reset_millis = old.next_reset_millis;
            }
        }
        self.config = config;
        self.pending_reset = None;
        self.revision = self.revision.saturating_add(1);
    }

    #[must_use]
    pub fn worlds(&self) -> &[ManagedWorldState] {
        &self.worlds
    }

    #[must_use]
    pub fn world(&self, name: &str) -> Option<&ManagedWorldState> {
        self.worlds
            .iter()
            .find(|world| world.name.eq_ignore_ascii_case(name))
    }

    pub fn world_mut(&mut self, name: &str) -> Option<&mut ManagedWorldState> {
        self.worlds
            .iter_mut()
            .find(|world| world.name.eq_ignore_ascii_case(name))
    }

    #[must_use]
    pub fn pending_reset(&self) -> Option<&PendingReset> {
        self.pending_reset.as_ref()
    }

    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    #[must_use]
    pub fn total_resets(&self) -> u64 {
        self.total_resets
    }

    #[must_use]
    pub fn pending_audit_count(&self) -> usize {
        self.pending_audit.len()
    }

    pub fn push_audit(&mut self, record: AuditRecord) {
        self.pending_audit.push(record);
    }

    pub fn take_audit(&mut self) -> Vec<AuditRecord> {
        std::mem::take(&mut self.pending_audit)
    }

    pub fn restore_audit(&mut self, mut records: Vec<AuditRecord>) {
        records.append(&mut self.pending_audit);
        self.pending_audit = records;
    }

    pub fn mark_now(&mut self, now_millis: u64) {
        self.last_now_millis = now_millis;
    }

    pub fn set_provisioned(&mut self, name: &str, now_millis: u64) {
        if let Some(world) = self.world_mut(name)
            && !world.provisioned
        {
            world.provisioned = true;
            world.next_reset_millis.get_or_insert(
                now_millis.saturating_add(world.reset_interval_seconds.saturating_mul(1000)),
            );
            self.revision = self.revision.saturating_add(1);
        }
    }

    pub fn set_player_counts(&mut self, counts: &BTreeMap<String, usize>) {
        let mut changed = false;
        for world in &mut self.worlds {
            let count = counts
                .get(&world.name.to_ascii_lowercase())
                .copied()
                .unwrap_or(0);
            if world.active_players != count {
                world.active_players = count;
                changed = true;
            }
        }
        if changed {
            self.revision = self.revision.saturating_add(1);
        }
    }

    pub fn begin_pending_reset(
        &mut self,
        world_name: &str,
        seed: Option<i64>,
        actor: &str,
        now_millis: u64,
        warning_seconds: u64,
    ) -> Result<PendingReset, String> {
        let normalized = world_name.trim().to_ascii_lowercase();
        if is_reserved_world_name(&normalized) {
            return Err(format!(
                "refusing to reset reserved default world '{world_name}'"
            ));
        }
        if let Some(pending) = &self.pending_reset {
            return Err(format!(
                "a reset is already in progress for '{}'",
                pending.world
            ));
        }
        let Some(world) = self.world(&normalized) else {
            return Err(format!("'{world_name}' is not a configured mining world"));
        };
        if !world.provisioned {
            return Err(format!("mining world '{}' is not provisioned", world.name));
        }
        if self.config.fallback_world.eq_ignore_ascii_case(&world.name) {
            return Err(format!(
                "fallback world '{}' cannot also be the reset target",
                self.config.fallback_world
            ));
        }
        let pending = PendingReset {
            world: world.name.clone(),
            seed,
            actor: actor.to_owned(),
            started_millis: now_millis,
            total_seconds: warning_seconds,
            last_announced_seconds: warning_seconds,
        };
        self.pending_reset = Some(pending.clone());
        self.revision = self.revision.saturating_add(1);
        Ok(pending)
    }

    pub fn step_pending(&mut self, now_millis: u64) -> PendingStep {
        let Some(pending) = self.pending_reset.as_ref() else {
            return PendingStep::Waiting;
        };
        if pending.total_seconds == 0 {
            return match self.pending_reset.take() {
                Some(pending) => PendingStep::Execute(pending),
                None => PendingStep::Waiting,
            };
        }
        let remaining = pending.remaining_seconds(now_millis);
        if remaining == 0 {
            return match self.pending_reset.take() {
                Some(pending) => PendingStep::Execute(pending),
                None => PendingStep::Waiting,
            };
        }
        let should_announce = pending.last_announced_seconds != remaining;
        if should_announce {
            let world = pending.world.clone();
            let Some(pending) = self.pending_reset.as_mut() else {
                return PendingStep::Waiting;
            };
            pending.last_announced_seconds = remaining;
            PendingStep::Announce {
                world,
                remaining_seconds: remaining,
            }
        } else {
            PendingStep::Waiting
        }
    }

    pub fn due_world(&self, now_millis: u64) -> Option<String> {
        if self.pending_reset.is_some() {
            return None;
        }
        self.worlds
            .iter()
            .filter(|world| world.provisioned)
            .filter_map(|world| {
                let due = world.next_reset_millis?;
                if due <= now_millis {
                    Some((due, world.name.clone()))
                } else {
                    None
                }
            })
            .min_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)))
            .map(|(_, name)| name)
    }

    pub fn next_seed_for(&self, world_name: &str, explicit: Option<i64>) -> Option<i64> {
        if explicit.is_some() {
            return explicit;
        }
        self.world(world_name)
            .map(|world| world.seed.wrapping_add(world.seed_step))
    }

    pub fn apply_reset_success(
        &mut self,
        world_name: &str,
        new_seed: i64,
        now_millis: u64,
        evacuated_players: usize,
    ) {
        self.pending_reset = None;
        if let Some(world) = self.world_mut(world_name) {
            world.seed = new_seed;
            world.reset_count = world.reset_count.saturating_add(1);
            world.last_reset_millis = Some(now_millis);
            world.next_reset_millis =
                Some(now_millis.saturating_add(world.reset_interval_seconds.saturating_mul(1000)));
            world.active_players = world.active_players.saturating_sub(evacuated_players);
            if evacuated_players > 0 {
                world.active_players = 0;
            }
        }
        self.total_resets = self.total_resets.saturating_add(1);
        self.revision = self.revision.saturating_add(1);
    }

    pub fn apply_reset_failure(&mut self, world_name: &str, now_millis: u64) {
        self.pending_reset = None;
        if let Some(world) = self.world_mut(world_name) {
            world.next_reset_millis =
                Some(now_millis.saturating_add(world.reset_interval_seconds.saturating_mul(1000)));
        }
        self.revision = self.revision.saturating_add(1);
    }

    pub fn record_provision_error(&mut self, record: AuditRecord) {
        self.push_audit(record);
    }

    /// Exports runtime seeds, schedules and reset counters for crash-safe persistence.
    #[must_use]
    pub fn export_state(&self) -> MiningWorldsState {
        let worlds = self
            .worlds
            .iter()
            .map(|world| {
                (
                    world.name.clone(),
                    PersistedWorldState {
                        seed: world.seed,
                        provisioned: world.provisioned,
                        reset_count: world.reset_count,
                        last_reset_millis: world.last_reset_millis,
                        next_reset_millis: world.next_reset_millis,
                    },
                )
            })
            .collect();
        MiningWorldsState {
            version: 1,
            total_resets: self.total_resets,
            worlds,
        }
    }

    /// Restores persisted seeds, schedules and counters onto configured worlds.
    pub fn import_state(&mut self, state: &MiningWorldsState) {
        for world in &mut self.worlds {
            if let Some(saved) = state.worlds.get(&world.name) {
                world.seed = saved.seed;
                world.provisioned = saved.provisioned;
                world.reset_count = saved.reset_count;
                world.last_reset_millis = saved.last_reset_millis;
                world.next_reset_millis = saved.next_reset_millis;
            }
        }
        self.total_resets = state.total_resets;
        self.revision = self.revision.saturating_add(1);
    }

    #[must_use]
    pub fn fallback_location(&self) -> (String, f64, f64, f64) {
        (
            self.config.fallback_world.clone(),
            self.config.fallback_x,
            self.config.fallback_y,
            self.config.fallback_z,
        )
    }

    #[must_use]
    pub fn reset_warning_seconds(&self) -> u64 {
        self.config.reset_warning_seconds
    }

    #[must_use]
    pub fn status_line(&self) -> String {
        let provisioned = self.worlds.iter().filter(|world| world.provisioned).count();
        let pending = self
            .pending_reset
            .as_ref()
            .map(|pending| {
                format!(
                    "{} ({}s remaining)",
                    pending.world,
                    pending.remaining_seconds(self.last_now_millis)
                )
            })
            .unwrap_or_else(|| "none".to_owned());
        format!(
            "{MINING_PREFIX} worlds={} provisioned={} fallback={} warning={}s pending={} resets={} pending_audit={}",
            self.worlds.len(),
            provisioned,
            self.config.fallback_world,
            self.config.reset_warning_seconds,
            pending,
            self.total_resets,
            self.pending_audit.len(),
        )
    }

    #[must_use]
    pub fn world_lines(&self, prefix: &str) -> Vec<String> {
        self.worlds
            .iter()
            .map(|world| {
                let next = world
                    .next_reset_millis
                    .map(|due| {
                        let remaining = due.saturating_sub(self.last_now_millis);
                        format!("{}s", remaining.div_ceil(1000))
                    })
                    .unwrap_or_else(|| "n/a".to_owned());
                format!(
                    "{prefix} {}: env={} generator={} seed={} next_reset_in={} players={} resets={} provisioned={}",
                    world.name,
                    world.environment_name,
                    world.generator.as_deref().unwrap_or("default"),
                    world.seed,
                    next,
                    world.active_players,
                    world.reset_count,
                    world.provisioned,
                )
            })
            .collect()
    }

    #[must_use]
    pub fn panel_descriptor(&self) -> PanelDescriptor {
        let provisioned = self.worlds.iter().filter(|world| world.provisioned).count();
        let total_players: usize = self.worlds.iter().map(|world| world.active_players).sum();
        let pending = self
            .pending_reset
            .as_ref()
            .map(|pending| {
                format!(
                    "{} remaining={}s total={}s actor={}",
                    pending.world,
                    pending.remaining_seconds(self.last_now_millis),
                    pending.total_seconds,
                    pending.actor
                )
            })
            .unwrap_or_else(|| "none".to_owned());
        let rows = self
            .worlds
            .iter()
            .map(|world| {
                let next = world
                    .next_reset_millis
                    .map(|due| {
                        due.saturating_sub(self.last_now_millis)
                            .div_ceil(1000)
                            .to_string()
                    })
                    .unwrap_or_else(|| "n/a".to_owned());
                vec![
                    world.name.clone(),
                    world.environment_name.clone(),
                    world
                        .generator
                        .clone()
                        .unwrap_or_else(|| "default".to_owned()),
                    world.seed.to_string(),
                    next,
                    world.active_players.to_string(),
                    world.reset_count.to_string(),
                    world.provisioned.to_string(),
                ]
            })
            .collect();
        let widgets = vec![
            PanelWidget::new(Component::text(format!(
                "worlds={} provisioned={} fallback={} warning={}s pending_reset={} resets={} pending_audit={}",
                self.worlds.len(),
                provisioned,
                self.config.fallback_world,
                self.config.reset_warning_seconds,
                pending,
                self.total_resets,
                self.pending_audit.len(),
            ))),
            PanelWidget::metric("mining_worlds", self.worlds.len() as f64),
            PanelWidget::metric("provisioned_worlds", provisioned as f64),
            PanelWidget::metric("active_players", total_players as f64),
            PanelWidget::metric("total_resets", self.total_resets as f64),
            PanelWidget::Table {
                columns: vec![
                    "world".to_owned(),
                    "environment".to_owned(),
                    "generator".to_owned(),
                    "seed".to_owned(),
                    "next_reset_in_seconds".to_owned(),
                    "players".to_owned(),
                    "resets".to_owned(),
                    "provisioned".to_owned(),
                ],
                rows,
            },
        ];
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Mining Worlds"))
            .with_revision(self.revision)
            .with_widgets(widgets)
    }
}

#[cfg(test)]
mod tests {
    use sunrise_plugin_sdk::admin_panel::PanelWidget;

    use super::*;
    use crate::config::MiningWorldConfig;

    fn config() -> MiningWorldsConfig {
        MiningWorldsConfig {
            reset_warning_seconds: 2,
            fallback_world: "overworld".to_owned(),
            worlds: vec![MiningWorldConfig {
                name: "mining_overworld".to_owned(),
                environment: "normal".to_owned(),
                generator: Some("normal".to_owned()),
                seed: 42,
                seed_step: 100,
                reset_interval_seconds: 60,
            }],
            ..MiningWorldsConfig::default()
        }
        .normalized()
    }

    #[test]
    fn provisioning_sets_schedule_and_renders_panel() {
        let mut engine = MiningWorldsEngine::new(config());
        engine.set_provisioned("mining_overworld", 1_000);
        let world = engine.world("mining_overworld").cloned();
        assert!(world.as_ref().is_some_and(|world| world.provisioned));
        assert_eq!(
            world.as_ref().and_then(|world| world.next_reset_millis),
            Some(61_000)
        );
        let mut counts = BTreeMap::new();
        counts.insert("mining_overworld".to_owned(), 3);
        engine.set_player_counts(&counts);
        let panel = engine.panel_descriptor();
        assert_eq!(panel.id, PLUGIN_NAME);
        assert!(panel.widgets.iter().any(|widget| matches!(
            widget,
            PanelWidget::Table { rows, .. } if rows.len() == 1 && rows[0][0] == "mining_overworld" && rows[0][3] == "42" && rows[0][5] == "3"
        )));
        assert!(engine.status_line().contains("provisioned=1"));
    }

    #[test]
    fn reset_refuses_default_and_unprovisioned_worlds() {
        let mut engine = MiningWorldsEngine::new(config());
        let reserved = engine.begin_pending_reset("overworld", None, "CONSOLE", 0, 2);
        assert!(reserved.is_err());
        let unprovisioned = engine.begin_pending_reset("mining_overworld", None, "CONSOLE", 0, 2);
        assert!(unprovisioned.is_err());
    }

    #[test]
    fn countdown_announces_and_rotates_seed_deterministically() {
        let mut engine = MiningWorldsEngine::new(config());
        engine.set_provisioned("mining_overworld", 0);
        let pending = engine.begin_pending_reset("mining_overworld", None, "CONSOLE", 0, 2);
        assert!(pending.is_ok());
        assert_eq!(engine.step_pending(0), PendingStep::Waiting);
        assert_eq!(
            engine.step_pending(1_000),
            PendingStep::Announce {
                world: "mining_overworld".to_owned(),
                remaining_seconds: 1
            }
        );
        match engine.step_pending(2_000) {
            PendingStep::Execute(pending) => {
                assert_eq!(pending.world, "mining_overworld");
                let next = engine.next_seed_for(&pending.world, pending.seed);
                assert_eq!(next, Some(142));
                engine.apply_reset_success(&pending.world, next.unwrap_or_default(), 2_000, 1);
            }
            other => panic!("expected execute, got {other:?}"),
        }
        let world = engine.world("mining_overworld");
        assert_eq!(world.map(|world| world.seed), Some(142));
        assert_eq!(world.map(|world| world.reset_count), Some(1));
        assert_eq!(
            world.and_then(|world| world.next_reset_millis),
            Some(62_000)
        );
    }

    #[test]
    fn due_world_returns_earliest_scheduled_reset() {
        let mut engine = MiningWorldsEngine::new(config());
        engine.set_provisioned("mining_overworld", 0);
        assert_eq!(engine.due_world(59_999), None);
        assert_eq!(
            engine.due_world(60_000).as_deref(),
            Some("mining_overworld")
        );
    }
}
