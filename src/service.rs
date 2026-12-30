//! Host-orchestrated provisioning, scheduled/manual resets, evacuation, backups and auditing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sunrise_plugin_sdk::actor::CommandActor;
use sunrise_plugin_sdk::admin_panel::PanelDescriptor;
use sunrise_plugin_sdk::chunk_world::{ChunkTicketOwner, WorldCreateOptions};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::error::{SdkError, SdkResult};
use sunrise_plugin_sdk::identity::{PlayerId, WorldId};
use sunrise_plugin_sdk::ops::AuditRecord;
use sunrise_plugin_sdk::prelude::ServerContext;
use sunrise_plugin_sdk::spatial::Location;
use sunrise_plugin_sdk::world_snapshot::{
    ResetPlan, SnapshotFormat, SnapshotOwner, SnapshotRequest, WorldSpec,
};

use crate::PLUGIN_NAME;
use crate::config::{MiningWorldsConfig, is_reserved_world_name, load_config, save_config};
use crate::engine::{
    MINING_PREFIX, ManagedWorldState, MiningWorldsEngine, MiningWorldsState, PendingReset,
    PendingStep,
};
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

const STATE_FILE: &str = "miningworlds-state.json";
const STATE_VERSION: u32 = 1;

struct ServiceState {
    engine: MiningWorldsEngine,
    owner: Option<ChunkTicketOwner>,
    snapshot_owner: Option<SnapshotOwner>,
    data_dir: Option<PathBuf>,
}

/// Thread-safe mining-world service exported through the host `ServiceRegistry`.
pub struct MiningWorldsService {
    inner: Mutex<ServiceState>,
    write_lock: Arc<Mutex<()>>,
}

impl MiningWorldsService {
    #[must_use]
    pub fn new(config: MiningWorldsConfig) -> Self {
        Self {
            inner: Mutex::new(ServiceState {
                engine: MiningWorldsEngine::new(config),
                owner: None,
                snapshot_owner: None,
                data_dir: None,
            }),
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ServiceState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets the confined plugin data directory used for runtime state persistence.
    pub fn set_data_dir(&self, dir: PathBuf) {
        self.lock().data_dir = Some(dir);
    }

    /// Loads persisted seeds, schedules and reset counters, if present.
    pub fn load_state(&self) -> Result<bool, String> {
        let Some(dir) = self.lock().data_dir.clone() else {
            return Ok(false);
        };
        let path = confined_read_path(&dir, Path::new(STATE_FILE))
            .map_err(|err| format!("resolve {STATE_FILE}: {err}"))?;
        if !path.exists() {
            return Ok(false);
        }
        let bytes =
            std::fs::read(&path).map_err(|err| format!("read {}: {err}", path.display()))?;
        let state: MiningWorldsState =
            serde_json::from_slice(&bytes).map_err(|err| format!("parse {STATE_FILE}: {err}"))?;
        if state.version != STATE_VERSION {
            return Err(format!(
                "unsupported {STATE_FILE} version {} (expected {STATE_VERSION})",
                state.version
            ));
        }
        self.lock().engine.import_state(&state);
        Ok(true)
    }

    fn state_snapshot(&self) -> Option<(PathBuf, MiningWorldsState)> {
        let state = self.lock();
        let dir = state.data_dir.clone()?;
        Some((dir, state.engine.export_state()))
    }

    /// Atomically persists runtime state; never called while holding the state mutex.
    pub fn persist_state(&self) -> Result<(), String> {
        let Some((dir, snapshot)) = self.state_snapshot() else {
            return Ok(());
        };
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        write_state(&dir, &snapshot)
    }

    /// Persists a state snapshot on a background thread so scheduler ticks never block on I/O.
    pub fn persist_state_async(&self) {
        let Some((dir, snapshot)) = self.state_snapshot() else {
            return;
        };
        let write_lock = Arc::clone(&self.write_lock);
        std::thread::spawn(move || {
            let _guard = write_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = write_state(&dir, &snapshot);
        });
    }

    pub fn set_host_bindings(&self, owner: ChunkTicketOwner, snapshot_owner: SnapshotOwner) {
        let mut state = self.lock();
        state.owner = Some(owner);
        state.snapshot_owner = Some(snapshot_owner);
    }

    #[must_use]
    pub fn config(&self) -> MiningWorldsConfig {
        self.lock().engine.config().clone()
    }

    pub fn replace_config(&self, config: MiningWorldsConfig) {
        self.lock().engine.replace_config(config);
    }

    pub fn load(&self, store: &dyn ConfigStore) -> SdkResult<MiningWorldsConfig> {
        let config = load_config(store)?;
        self.replace_config(config.clone());
        Ok(config)
    }

    pub fn persist(&self, store: &dyn ConfigStore) -> SdkResult<()> {
        save_config(store, &self.config())
    }

    pub fn mark_now(&self, now_millis: u64) {
        self.lock().engine.mark_now(now_millis);
    }

    #[must_use]
    pub fn worlds(&self) -> Vec<ManagedWorldState> {
        self.lock().engine.worlds().to_vec()
    }

    #[must_use]
    pub fn pending_reset_info(&self) -> Option<PendingReset> {
        self.lock().engine.pending_reset().cloned()
    }

    #[must_use]
    pub fn pending_audit_count(&self) -> usize {
        self.lock().engine.pending_audit_count()
    }

    #[must_use]
    pub fn total_resets(&self) -> u64 {
        self.lock().engine.total_resets()
    }

    #[must_use]
    pub fn status_line(&self) -> String {
        self.lock().engine.status_line()
    }

    #[must_use]
    pub fn world_lines(&self, prefix: &str) -> Vec<String> {
        self.lock().engine.world_lines(prefix)
    }

    #[must_use]
    pub fn panel_descriptor(&self) -> PanelDescriptor {
        self.lock().engine.panel_descriptor()
    }

    pub fn refresh_player_counts(&self, server: &mut dyn ServerContext) {
        let mut counts: BTreeMap<String, usize> = self
            .lock()
            .engine
            .worlds()
            .iter()
            .map(|world| (world.name.to_ascii_lowercase(), 0))
            .collect();
        for player_id in server.online_player_ids() {
            let mut world_name = None;
            server.with_player(player_id, &mut |player| {
                world_name = Some(player.location().world.as_str().to_ascii_lowercase());
            });
            if let Some(name) = world_name
                && let Some(slot) = counts.get_mut(&name)
            {
                *slot = slot.saturating_add(1);
            }
        }
        self.lock().engine.set_player_counts(&counts);
    }

    fn flush_audit_locked(
        &self,
        state: &mut ServiceState,
        server: &mut dyn ServerContext,
    ) -> usize {
        let mut records = state.engine.take_audit();
        if records.is_empty() {
            return 0;
        }
        let Some(sink) = server.audit_sink() else {
            state.engine.restore_audit(records);
            return 0;
        };
        let mut delivered = 0usize;
        let mut failed = Vec::new();
        for record in records.drain(..) {
            match sink.record(record.clone()) {
                Ok(()) => delivered = delivered.saturating_add(1),
                Err(_) => failed.push(record),
            }
        }
        let _ = sink.flush();
        if !failed.is_empty() {
            state.engine.restore_audit(failed);
        }
        delivered
    }

    pub fn flush_audit(&self, server: &mut dyn ServerContext) -> usize {
        let mut state = self.lock();
        self.flush_audit_locked(&mut state, server)
    }

    fn record_audit(&self, server: &mut dyn ServerContext, record: AuditRecord) {
        {
            let mut state = self.lock();
            state.engine.push_audit(record);
            let _ = self.flush_audit_locked(&mut state, server);
        }
    }

    pub fn provision_worlds(&self, server: &mut dyn ServerContext, now_millis: u64) -> Vec<String> {
        let mut messages = Vec::new();
        let owner = self.lock().owner.clone();
        let targets: Vec<ManagedWorldState> = {
            let mut state = self.lock();
            state.engine.mark_now(now_millis);
            state
                .engine
                .worlds()
                .iter()
                .filter(|world| !world.provisioned)
                .cloned()
                .collect()
        };
        for target in targets {
            let id = match WorldId::new(&target.name) {
                Ok(id) => id,
                Err(err) => {
                    let message = format!(
                        "{MINING_PREFIX} invalid mining world id '{}': {err}",
                        target.name
                    );
                    self.record_failed_provision(server, &target.name, &message, now_millis);
                    messages.push(message);
                    continue;
                }
            };
            if is_reserved_world_name(target.name.as_str()) {
                let message = format!(
                    "{MINING_PREFIX} refusing to provision reserved default world '{}'",
                    target.name
                );
                self.record_failed_provision(server, &target.name, &message, now_millis);
                messages.push(message);
                continue;
            }
            let already_present = server.world_ids().iter().any(|existing| existing == &id);
            let result: SdkResult<()> = if already_present {
                Ok(())
            } else if let Some(host) = server.world_lifecycle_host() {
                let mut spec = WorldSpec::new(id.clone())
                    .with_environment(target.environment)
                    .with_seed(target.seed);
                if let Some(generator) = &target.generator {
                    spec = spec.with_generator(generator.clone());
                }
                host.provision(spec).map(|_| ())
            } else if let (Some(host), Some(owner)) = (server.chunk_world_host(), owner.as_ref()) {
                let mut options = WorldCreateOptions::new();
                options.generator = target.generator.clone();
                options.seed = Some(target.seed);
                host.create_world(owner, &id, options).map(|_| ())
            } else {
                Err(SdkError::Unsupported(
                    "WorldLifecycleHost or ChunkWorldHost is required to provision mining worlds"
                        .to_owned(),
                ))
            };
            match result {
                Ok(()) => {
                    self.lock().engine.set_provisioned(&target.name, now_millis);
                    messages.push(format!(
                        "{MINING_PREFIX} Provisioned mining world '{}' (env={} generator={} seed={})",
                        target.name,
                        target.environment_name,
                        target.generator.as_deref().unwrap_or("default"),
                        target.seed,
                    ));
                }
                Err(err) => {
                    let message = format!(
                        "{MINING_PREFIX} Failed to provision '{}': {err}",
                        target.name
                    );
                    self.record_failed_provision(server, &target.name, &message, now_millis);
                    messages.push(message);
                }
            }
        }
        let _ = self.flush_audit(server);
        self.persist_state_async();
        messages
    }

    fn record_failed_provision(
        &self,
        server: &mut dyn ServerContext,
        world: &str,
        detail: &str,
        now_millis: u64,
    ) {
        let record = AuditRecord::new(PLUGIN_NAME, "scheduler", "provision_world")
            .with_timestamp_millis(now_millis)
            .with_target(world)
            .with_detail(detail)
            .with_success(false);
        self.record_audit(server, record);
    }

    pub fn start_reset(
        &self,
        server: &mut dyn ServerContext,
        world_name: &str,
        seed: Option<i64>,
        actor: &str,
        now_millis: u64,
    ) -> Result<String, String> {
        self.mark_now(now_millis);
        if is_reserved_world_name(world_name) {
            let detail = "refused: reserved default world";
            let record = AuditRecord::new(PLUGIN_NAME, actor, "reset_world")
                .with_timestamp_millis(now_millis)
                .with_target(world_name)
                .with_detail(detail)
                .with_success(false);
            self.record_audit(server, record);
            return Err(format!(
                "{MINING_PREFIX} Refusing to reset reserved default world '{world_name}'"
            ));
        }
        let warning_seconds = self.lock().engine.reset_warning_seconds();
        let begin_result = {
            let mut state = self.lock();
            state
                .engine
                .begin_pending_reset(world_name, seed, actor, now_millis, warning_seconds)
        };
        let pending = match begin_result {
            Ok(pending) => pending,
            Err(err) => {
                let record = AuditRecord::new(PLUGIN_NAME, actor, "reset_world")
                    .with_timestamp_millis(now_millis)
                    .with_target(world_name)
                    .with_detail(format!("refused: {err}"))
                    .with_success(false);
                self.record_audit(server, record);
                return Err(format!("{MINING_PREFIX} {err}"));
            }
        };
        if pending.total_seconds == 0 {
            let step = {
                let mut state = self.lock();
                state.engine.step_pending(now_millis)
            };
            let pending = match step {
                PendingStep::Execute(pending) => pending,
                _ => return Err(format!("{MINING_PREFIX} reset did not start")),
            };
            return match self.execute_pending_reset(server, &pending, now_millis) {
                Ok(messages) => Ok(messages.join(" | ")),
                Err(message) => Err(message),
            };
        }
        let seed_detail = pending
            .seed
            .map(|seed| seed.to_string())
            .unwrap_or_else(|| "rotated".to_owned());
        let line = format!(
            "{MINING_PREFIX} Reset of '{}' starting in {}s (seed {})",
            pending.world, pending.total_seconds, seed_detail
        );
        server.broadcast(&Component::text(line.clone()));
        Ok(line)
    }

    pub fn tick(&self, server: &mut dyn ServerContext, now_millis: u64) -> Vec<String> {
        self.refresh_player_counts(server);
        self.lock().engine.mark_now(now_millis);
        let mut messages = Vec::new();
        let due = self.lock().engine.due_world(now_millis);
        if let Some(world) = due {
            let warning_seconds = self.lock().engine.reset_warning_seconds();
            let begin_result = {
                let mut state = self.lock();
                state.engine.begin_pending_reset(
                    &world,
                    None,
                    "scheduler",
                    now_millis,
                    warning_seconds,
                )
            };
            match begin_result {
                Ok(pending) => {
                    if pending.total_seconds > 0 {
                        let line = format!(
                            "{MINING_PREFIX} Scheduled reset of '{}' starting in {}s",
                            pending.world, pending.total_seconds
                        );
                        server.broadcast(&Component::text(line.clone()));
                        messages.push(line);
                    }
                }
                Err(err) => {
                    let message = format!("{MINING_PREFIX} {err}");
                    messages.push(message);
                }
            }
        }
        let step = {
            let mut state = self.lock();
            state.engine.step_pending(now_millis)
        };
        match step {
            PendingStep::Waiting => {}
            PendingStep::Announce {
                world,
                remaining_seconds,
            } => {
                let line = format!(
                    "{MINING_PREFIX} Resetting '{world}' in {remaining_seconds}s - evacuate now"
                );
                server.broadcast(&Component::text(line.clone()));
                messages.push(line);
            }
            PendingStep::Execute(pending) => {
                match self.execute_pending_reset(server, &pending, now_millis) {
                    Ok(lines) => messages.extend(lines),
                    Err(line) => messages.push(line),
                }
            }
        }
        let _ = self.flush_audit(server);
        self.persist_state_async();
        messages
    }

    fn execute_pending_reset(
        &self,
        server: &mut dyn ServerContext,
        pending: &PendingReset,
        now_millis: u64,
    ) -> Result<Vec<String>, String> {
        let world_state = { self.lock().engine.world(&pending.world).cloned() };
        let Some(world_state) = world_state else {
            return self.fail_reset(
                server,
                pending,
                now_millis,
                format!("world '{}' is no longer configured", pending.world),
            );
        };
        let (fallback_world, fallback_x, fallback_y, fallback_z) =
            self.lock().engine.fallback_location();
        let target_id = match WorldId::new(&world_state.name) {
            Ok(id) => id,
            Err(err) => {
                return self.fail_reset(
                    server,
                    pending,
                    now_millis,
                    format!("invalid world id: {err}"),
                );
            }
        };
        let fallback_id = match WorldId::new(&fallback_world) {
            Ok(id) => id,
            Err(err) => {
                return self.fail_reset(
                    server,
                    pending,
                    now_millis,
                    format!("invalid fallback world id: {err}"),
                );
            }
        };
        if target_id == fallback_id {
            return self.fail_reset(
                server,
                pending,
                now_millis,
                format!("fallback world '{fallback_world}' cannot equal reset target"),
            );
        }
        let evacuees = self.players_in_world(server, &target_id);
        if !evacuees.is_empty() && !server.world_ids().iter().any(|id| id == &fallback_id) {
            return self.fail_reset(
                server,
                pending,
                now_millis,
                format!("fallback world '{fallback_world}' is not loaded"),
            );
        }
        let destination = Location::at(fallback_id, fallback_x, fallback_y, fallback_z);
        let mut evacuated = 0usize;
        let mut failed_players = Vec::new();
        for (player_id, player_name) in &evacuees {
            let mut moved = false;
            let mut still_in_target = true;
            let mut teleport_error = None;
            server.with_player(*player_id, &mut |player| {
                still_in_target = player.location().world == target_id;
                if !still_in_target {
                    return;
                }
                match player.teleport(destination.clone()) {
                    Ok(()) => {
                        moved = true;
                        still_in_target = player.location().world == target_id;
                    }
                    Err(err) => teleport_error = Some(err.to_string()),
                }
            });
            if moved && !still_in_target {
                evacuated = evacuated.saturating_add(1);
            } else {
                failed_players.push(match teleport_error {
                    Some(err) => format!("{player_name} ({err})"),
                    None => player_name.clone(),
                });
            }
        }
        if !failed_players.is_empty() {
            return self.fail_reset(
                server,
                pending,
                now_millis,
                format!("failed to evacuate players: {}", failed_players.join(", ")),
            );
        }
        let backup_detail = {
            let snapshot_owner = self.lock().snapshot_owner.clone();
            match (snapshot_owner, server.world_snapshot_host()) {
                (Some(owner), Some(host)) => {
                    let path = format!(
                        "miningworlds/pre-reset-{}-{now_millis}.tar.gz",
                        pending.world
                    );
                    match SnapshotRequest::new(target_id.clone(), path, SnapshotFormat::TarGz) {
                        Ok(request) => match host.snapshot_world(&owner, request) {
                            Ok(job) => format!("backup_job={}", job.0),
                            Err(err) => format!("backup_failed={err}"),
                        },
                        Err(err) => format!("backup_failed={err}"),
                    }
                }
                _ => "backup=none".to_owned(),
            }
        };
        let new_seed = self
            .lock()
            .engine
            .next_seed_for(&pending.world, pending.seed)
            .unwrap_or(world_state.seed);
        let reset_result: SdkResult<()> = match server.world_lifecycle_host() {
            Some(host) => {
                let plan = ResetPlan::new(target_id.clone())
                    .with_regenerate(true)
                    .with_seed(new_seed);
                host.reset(plan)
            }
            None => Err(SdkError::Unsupported(
                "WorldLifecycleHost is not available".to_owned(),
            )),
        };
        match reset_result {
            Ok(()) => {
                self.lock().engine.apply_reset_success(
                    &pending.world,
                    new_seed,
                    now_millis,
                    evacuated,
                );
                self.persist_state_async();
                let line = format!(
                    "{MINING_PREFIX} Mining world '{}' reset complete: seed={} evacuated={} {}",
                    pending.world, new_seed, evacuated, backup_detail
                );
                server.broadcast(&Component::text(line.clone()));
                let record = AuditRecord::new(PLUGIN_NAME, pending.actor.clone(), "reset_world")
                    .with_timestamp_millis(now_millis)
                    .with_target(&pending.world)
                    .with_detail(format!(
                        "seed={new_seed} evacuated={evacuated} {backup_detail}"
                    ))
                    .with_success(true);
                self.record_audit(server, record);
                self.refresh_player_counts(server);
                Ok(vec![line])
            }
            Err(err) => self.fail_reset(
                server,
                pending,
                now_millis,
                format!("WorldLifecycleHost reset failed: {err}"),
            ),
        }
    }

    fn players_in_world(
        &self,
        server: &mut dyn ServerContext,
        world_id: &WorldId,
    ) -> Vec<(PlayerId, String)> {
        let mut players = Vec::new();
        for player_id in server.online_player_ids() {
            let mut inside = false;
            let mut name = String::new();
            server.with_player(player_id, &mut |player| {
                if &player.location().world == world_id {
                    inside = true;
                    name = player.name().to_owned();
                }
            });
            if inside {
                players.push((player_id, name));
            }
        }
        players
    }

    fn fail_reset(
        &self,
        server: &mut dyn ServerContext,
        pending: &PendingReset,
        now_millis: u64,
        reason: String,
    ) -> Result<Vec<String>, String> {
        self.lock()
            .engine
            .apply_reset_failure(&pending.world, now_millis);
        self.persist_state_async();
        let line = format!(
            "{MINING_PREFIX} Mining world '{}' reset failed: {reason}",
            pending.world
        );
        server.broadcast(&Component::text(line.clone()));
        let record = AuditRecord::new(PLUGIN_NAME, pending.actor.clone(), "reset_world")
            .with_timestamp_millis(now_millis)
            .with_target(&pending.world)
            .with_detail(format!("failed: {reason}"))
            .with_success(false);
        self.record_audit(server, record);
        Err(line)
    }

    pub fn teleport_player(
        &self,
        server: &mut dyn ServerContext,
        actor: &CommandActor,
        target_name: Option<&str>,
    ) -> Result<String, String> {
        let Some(player_id) = actor.player_id() else {
            return Err(format!("{MINING_PREFIX} Only a player can use /mining tp"));
        };
        let target = {
            let state = self.lock();
            match target_name {
                Some(name) => state.engine.world(name).cloned(),
                None => state.engine.worlds().first().cloned(),
            }
        };
        let Some(target) = target else {
            return Err(format!(
                "{MINING_PREFIX} No configured mining world matches the request"
            ));
        };
        if !target.provisioned {
            return Err(format!(
                "{MINING_PREFIX} Mining world '{}' is not provisioned",
                target.name
            ));
        }
        let world_id = WorldId::new(&target.name)
            .map_err(|err| format!("{MINING_PREFIX} invalid world id: {err}"))?;
        let mut safe_y = 64.0_f64;
        server.with_world(&world_id, &mut |world| {
            safe_y = f64::from(world.highest_block_y(0, 0).saturating_add(1).max(1));
        });
        let destination = Location::at(world_id, 0.0, safe_y, 0.0);
        let mut teleport_result = None;
        let found = server.with_player(player_id, &mut |player| {
            teleport_result = Some(player.teleport(destination.clone()));
        });
        if !found {
            return Err(format!("{MINING_PREFIX} Player is not online"));
        }
        match teleport_result {
            Some(Ok(())) => Ok(format!(
                "{MINING_PREFIX} Teleported to mining world '{}'",
                target.name
            )),
            Some(Err(err)) => Err(format!("{MINING_PREFIX} Teleport failed: {err}")),
            None => Err(format!("{MINING_PREFIX} Teleport failed")),
        }
    }
}

fn write_state(dir: &Path, state: &MiningWorldsState) -> Result<(), String> {
    let path = confined_write_path(dir, Path::new(STATE_FILE))
        .map_err(|err| format!("resolve {STATE_FILE}: {err}"))?;
    let json =
        serde_json::to_vec_pretty(state).map_err(|err| format!("serialize {STATE_FILE}: {err}"))?;
    atomic_write(&path, &json).map_err(|err| format!("write {}: {err}", path.display()))
}

pub type SharedMiningWorldsService = Arc<MiningWorldsService>;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::config::MiningWorldConfig;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sunrise-miningworlds-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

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
    fn crash_restart_restores_seeds_and_next_reset() {
        let dir = temp_dir("restart");
        let first = MiningWorldsService::new(config());
        first.set_data_dir(dir.clone());
        first
            .lock()
            .engine
            .set_provisioned("mining_overworld", 1_000);
        first
            .lock()
            .engine
            .apply_reset_success("mining_overworld", 142, 2_000, 0);
        first.persist_state().expect("persist state");

        let restarted = MiningWorldsService::new(config());
        restarted.set_data_dir(dir.clone());
        assert!(restarted.load_state().expect("load state"));
        let world = restarted
            .worlds()
            .into_iter()
            .find(|world| world.name == "mining_overworld")
            .expect("world");
        assert_eq!(world.seed, 142);
        assert_eq!(world.reset_count, 1);
        assert!(world.provisioned);
        assert_eq!(restarted.total_resets(), 1);
        assert_eq!(world.next_reset_millis, Some(62_000));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_traversal_and_symlinked_state_paths() {
        let dir = temp_dir("confined");
        std::fs::create_dir_all(dir.join("real")).expect("real");
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).expect("symlink");
        assert!(confined_write_path(&dir, Path::new("../escape.json")).is_err());
        #[cfg(unix)]
        assert!(confined_write_path(&dir, Path::new("link/state.json")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
