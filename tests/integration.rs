use std::path::Path;

use sunrise_miningworlds::{
    CONFIG_PATH, MiningWorldConfig, MiningWorldsConfig, MiningWorldsPlugin, MiningWorldsService,
    PLUGIN_NAME,
};
use sunrise_plugin_sdk::actor::{CommandActor, VecMessageSink};
use sunrise_plugin_sdk::admin::{BanList, OperatorList, Whitelist};
use sunrise_plugin_sdk::admin_panel::PanelWidget;
use sunrise_plugin_sdk::capabilities::BatchHost;
use sunrise_plugin_sdk::chunk_world::ChunkWorldHost;
use sunrise_plugin_sdk::command::{
    CommandDispatcher, CommandHandler, CommandOwner, CommandSpec, TabCompleter,
};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::custom_entity::CustomEntityHost;
use sunrise_plugin_sdk::display::DisplayHost;
use sunrise_plugin_sdk::effect::EffectHost;
use sunrise_plugin_sdk::entity::EntityId;
use sunrise_plugin_sdk::error::{SdkError, SdkResult};
use sunrise_plugin_sdk::event::EventBus;
use sunrise_plugin_sdk::feedback::FeedbackSink;
use sunrise_plugin_sdk::folia::{
    AsyncScheduler, EntityScheduler, FoliaHost, FoliaSchedulerHandle, GlobalRegionScheduler,
    RegionScheduler, TestFoliaScheduler,
};
use sunrise_plugin_sdk::hologram::HologramHost;
use sunrise_plugin_sdk::identity::{PlayerId, PlayerRef, WorldId};
use sunrise_plugin_sdk::inventory_tx::InventoryTxHost;
use sunrise_plugin_sdk::lifecycle::PluginLogger;
use sunrise_plugin_sdk::live_host::LiveServerHost;
use sunrise_plugin_sdk::manager::{PluginManager, PluginState};
use sunrise_plugin_sdk::network::NetworkHost;
use sunrise_plugin_sdk::ops::{AuditRecord, AuditSink};
use sunrise_plugin_sdk::permission::PermissionProvider;
use sunrise_plugin_sdk::player::{MockPlayer, OfflinePlayer, Player};
use sunrise_plugin_sdk::plugin::{CommandResult, ServiceRegistry};
use sunrise_plugin_sdk::recipe::RecipeRegistry;
use sunrise_plugin_sdk::scoreboard::Scoreboard;
use sunrise_plugin_sdk::server::{CommandHost, DynScheduler, PluginHost, ServerContext, TickPhase};
use sunrise_plugin_sdk::spatial::Location;
use sunrise_plugin_sdk::world::{ContainerWorld, MockWorld, World};
use sunrise_plugin_sdk::world_snapshot::{
    ResetPlan, SnapshotJobId, SnapshotOwner, SnapshotRequest, SnapshotResult, WorldLifecycleHost,
    WorldSnapshotHost, WorldSpec,
};

struct FakeLifecycleHost {
    provisioned: Vec<WorldSpec>,
    resets: Vec<ResetPlan>,
    fail_next_reset: bool,
}

impl FakeLifecycleHost {
    fn new() -> Self {
        Self {
            provisioned: Vec::new(),
            resets: Vec::new(),
            fail_next_reset: false,
        }
    }
}

impl WorldLifecycleHost for FakeLifecycleHost {
    fn provision(&mut self, spec: WorldSpec) -> SdkResult<WorldId> {
        let id = spec.id.clone();
        self.provisioned.push(spec);
        Ok(id)
    }

    fn reset(&mut self, plan: ResetPlan) -> SdkResult<()> {
        if self.fail_next_reset {
            self.fail_next_reset = false;
            return Err(SdkError::PluginError("simulated reset failure".to_owned()));
        }
        self.resets.push(plan);
        Ok(())
    }

    fn delete(&mut self, _world: &WorldId) -> SdkResult<bool> {
        Ok(true)
    }
}

struct FakeAuditSink {
    records: Vec<AuditRecord>,
}

impl FakeAuditSink {
    fn new() -> Self {
        Self {
            records: Vec::new(),
        }
    }
}

impl AuditSink for FakeAuditSink {
    fn record(&mut self, record: AuditRecord) -> SdkResult<()> {
        self.records.push(record);
        Ok(())
    }
}

struct FakeSnapshotHost {
    requests: Vec<SnapshotRequest>,
    next_job: u64,
}

impl FakeSnapshotHost {
    fn new() -> Self {
        Self {
            requests: Vec::new(),
            next_job: 1,
        }
    }
}

impl WorldSnapshotHost for FakeSnapshotHost {
    fn snapshot_world(
        &mut self,
        _owner: &SnapshotOwner,
        request: SnapshotRequest,
    ) -> SdkResult<SnapshotJobId> {
        let job = SnapshotJobId::new(self.next_job);
        self.next_job = self.next_job.saturating_add(1);
        self.requests.push(request);
        Ok(job)
    }

    fn take_snapshot_results(&mut self, _owner: &SnapshotOwner) -> Vec<SnapshotResult> {
        Vec::new()
    }

    fn cancel_snapshot(&mut self, _owner: &SnapshotOwner, _job: SnapshotJobId) -> SdkResult<bool> {
        Ok(true)
    }

    fn remove_snapshot_archive(
        &mut self,
        _owner: &SnapshotOwner,
        _job: SnapshotJobId,
    ) -> SdkResult<bool> {
        Ok(true)
    }
}

struct TestHost {
    inner: LiveServerHost,
    lifecycle: FakeLifecycleHost,
    lifecycle_enabled: bool,
    audit: FakeAuditSink,
    snapshots: FakeSnapshotHost,
    folia: Option<TestFoliaScheduler>,
}

impl TestHost {
    fn new() -> Self {
        Self {
            inner: LiveServerHost::new(),
            lifecycle: FakeLifecycleHost::new(),
            lifecycle_enabled: true,
            audit: FakeAuditSink::new(),
            snapshots: FakeSnapshotHost::new(),
            folia: Some(TestFoliaScheduler::new()),
        }
    }

    fn server_mut(&mut self) -> &mut LiveServerHost {
        &mut self.inner
    }

    fn commands(&self) -> &CommandDispatcher {
        self.inner.commands()
    }

    fn folia_mut(&mut self) -> &mut TestFoliaScheduler {
        match self.folia.as_mut() {
            Some(scheduler) => scheduler,
            None => panic!("test scheduler missing"),
        }
    }

    fn add_fallback_world(&mut self) -> SdkResult<()> {
        let world = self.world("overworld")?;
        self.inner.server_mut().add_world(MockWorld::new(world));
        Ok(())
    }

    fn world(&self, name: &str) -> SdkResult<WorldId> {
        WorldId::new(name)
    }

    fn add_player_in(&mut self, id: u128, name: &str, world: &str) -> SdkResult<()> {
        let world = self.world(world)?;
        self.inner.server_mut().add_player(MockPlayer::new(
            PlayerId::new(id),
            name,
            Location::at(world, 1.0, 64.0, 1.0),
        ));
        Ok(())
    }

    fn player_location(&self, id: u128) -> Option<Location> {
        self.inner
            .server()
            .mock_player(PlayerId::new(id))
            .map(Player::location)
    }

    fn broadcasts(&self) -> Vec<String> {
        self.inner
            .server()
            .broadcasts()
            .iter()
            .map(Component::to_plain_text)
            .collect()
    }
}

impl CommandHost for TestHost {
    fn commands_mut(&mut self) -> &mut CommandDispatcher {
        CommandHost::commands_mut(&mut self.inner)
    }
}

impl FoliaHost for TestHost {
    fn cancel_plugin(&mut self, plugin: &str) -> usize {
        let cancelled = self.folia_mut().cancel_all_for_plugin(plugin);
        cancelled + FoliaHost::cancel_plugin(&mut self.inner, plugin)
    }
}

impl PluginHost for TestHost {
    fn cancel_plugin_tasks(&mut self, name: &str) -> usize {
        PluginHost::cancel_plugin_tasks(&mut self.inner, name)
    }

    fn revoke_plugin_generations(&mut self, name: &str) {
        PluginHost::revoke_plugin_generations(&mut self.inner, name);
    }
}

impl ServerContext for TestHost {
    fn with_world(&mut self, id: &WorldId, f: &mut dyn FnMut(&mut dyn World)) -> bool {
        ServerContext::with_world(&mut self.inner, id, f)
    }

    fn batch_host(&mut self) -> Option<&mut dyn BatchHost> {
        ServerContext::batch_host(&mut self.inner)
    }

    fn chunk_world_host(&mut self) -> Option<&mut dyn ChunkWorldHost> {
        ServerContext::chunk_world_host(&mut self.inner)
    }

    fn display_host(&mut self) -> Option<&mut dyn DisplayHost> {
        ServerContext::display_host(&mut self.inner)
    }

    fn inventory_tx_host(&mut self) -> Option<&mut dyn InventoryTxHost> {
        ServerContext::inventory_tx_host(&mut self.inner)
    }

    fn network_host(&mut self) -> Option<&mut dyn NetworkHost> {
        ServerContext::network_host(&mut self.inner)
    }

    fn custom_entity_host(&mut self) -> Option<&mut dyn CustomEntityHost> {
        ServerContext::custom_entity_host(&mut self.inner)
    }

    fn effect_host(&mut self) -> Option<&mut dyn EffectHost> {
        ServerContext::effect_host(&mut self.inner)
    }

    fn hologram_host(&mut self) -> Option<&mut dyn HologramHost> {
        ServerContext::hologram_host(&mut self.inner)
    }

    fn world_snapshot_host(&mut self) -> Option<&mut dyn WorldSnapshotHost> {
        Some(&mut self.snapshots)
    }

    fn world_lifecycle_host(&mut self) -> Option<&mut dyn WorldLifecycleHost> {
        if self.lifecycle_enabled {
            Some(&mut self.lifecycle)
        } else {
            None
        }
    }

    fn audit_sink(&mut self) -> Option<&mut dyn AuditSink> {
        Some(&mut self.audit)
    }

    fn player_by_entity(&self, id: EntityId) -> Option<PlayerId> {
        ServerContext::player_by_entity(&self.inner, id)
    }

    fn is_primary_thread(&self) -> bool {
        ServerContext::is_primary_thread(&self.inner)
    }

    fn tick_phase(&self) -> TickPhase {
        ServerContext::tick_phase(&self.inner)
    }

    fn with_container_world(
        &mut self,
        id: &WorldId,
        f: &mut dyn FnMut(&mut dyn ContainerWorld),
    ) -> bool {
        ServerContext::with_container_world(&mut self.inner, id, f)
    }

    fn world_ids(&self) -> Vec<WorldId> {
        ServerContext::world_ids(&self.inner)
    }

    fn online_players(&self) -> Vec<PlayerRef> {
        ServerContext::online_players(&self.inner)
    }

    fn with_player(&mut self, id: PlayerId, f: &mut dyn FnMut(&mut dyn Player)) -> bool {
        ServerContext::with_player(&mut self.inner, id, f)
    }

    fn player_by_name(&self, name: &str) -> Option<PlayerId> {
        ServerContext::player_by_name(&self.inner, name)
    }

    fn online_player_ids(&self) -> Vec<PlayerId> {
        ServerContext::online_player_ids(&self.inner)
    }

    fn offline_player(&self, id: PlayerId) -> Option<&dyn OfflinePlayer> {
        ServerContext::offline_player(&self.inner, id)
    }

    fn offline_player_by_name(&self, name: &str) -> Option<&dyn OfflinePlayer> {
        ServerContext::offline_player_by_name(&self.inner, name)
    }

    fn broadcast(&mut self, msg: &Component) {
        ServerContext::broadcast(&mut self.inner, msg);
    }

    fn send_plugin_message(
        &mut self,
        player: PlayerId,
        channel: &str,
        data: &[u8],
    ) -> SdkResult<()> {
        ServerContext::send_plugin_message(&mut self.inner, player, channel, data)
    }

    fn feedback_mut(&mut self) -> &mut dyn FeedbackSink {
        ServerContext::feedback_mut(&mut self.inner)
    }

    fn permissions(&self) -> &dyn PermissionProvider {
        ServerContext::permissions(&self.inner)
    }

    fn permissions_mut(&mut self) -> &mut dyn PermissionProvider {
        ServerContext::permissions_mut(&mut self.inner)
    }

    fn config(&self) -> &dyn ConfigStore {
        ServerContext::config(&self.inner)
    }

    fn logger(&self) -> &dyn PluginLogger {
        ServerContext::logger(&self.inner)
    }

    fn data_dir(&self) -> &Path {
        ServerContext::data_dir(&self.inner)
    }

    fn folia_handle(&self) -> FoliaSchedulerHandle {
        ServerContext::folia_handle(&self.inner)
    }

    fn scheduler_mut(&mut self) -> &mut dyn DynScheduler {
        ServerContext::scheduler_mut(&mut self.inner)
    }

    fn services(&self) -> &ServiceRegistry {
        ServerContext::services(&self.inner)
    }

    fn services_mut(&mut self) -> &mut ServiceRegistry {
        ServerContext::services_mut(&mut self.inner)
    }

    fn scoreboard(&self) -> &Scoreboard {
        ServerContext::scoreboard(&self.inner)
    }

    fn scoreboard_mut(&mut self) -> &mut Scoreboard {
        ServerContext::scoreboard_mut(&mut self.inner)
    }

    fn ban_list_mut(&mut self) -> &mut BanList {
        ServerContext::ban_list_mut(&mut self.inner)
    }

    fn whitelist_mut(&mut self) -> &mut Whitelist {
        ServerContext::whitelist_mut(&mut self.inner)
    }

    fn operators_mut(&mut self) -> &mut OperatorList {
        ServerContext::operators_mut(&mut self.inner)
    }

    fn register_command(
        &mut self,
        owner: CommandOwner<'_>,
        spec: CommandSpec,
        handler: CommandHandler,
    ) -> SdkResult<()> {
        ServerContext::register_command(&mut self.inner, owner, spec, handler)
    }

    fn register_command_with_completer(
        &mut self,
        owner: CommandOwner<'_>,
        spec: CommandSpec,
        handler: CommandHandler,
        completer: TabCompleter,
    ) -> SdkResult<()> {
        ServerContext::register_command_with_completer(
            &mut self.inner,
            owner,
            spec,
            handler,
            completer,
        )
    }

    fn recipes_mut(&mut self) -> &mut RecipeRegistry {
        ServerContext::recipes_mut(&mut self.inner)
    }

    fn event_bus(&self) -> &EventBus {
        ServerContext::event_bus(&self.inner)
    }

    fn event_bus_mut(&mut self) -> &mut EventBus {
        ServerContext::event_bus_mut(&mut self.inner)
    }

    fn global_scheduler_mut(&mut self) -> &mut dyn GlobalRegionScheduler {
        self.folia_mut()
    }

    fn region_scheduler_mut(&mut self) -> &mut dyn RegionScheduler {
        self.folia_mut()
    }

    fn entity_scheduler_mut(&mut self) -> &mut dyn EntityScheduler {
        self.folia_mut()
    }

    fn async_scheduler_mut(&mut self) -> &mut dyn AsyncScheduler {
        self.folia_mut()
    }

    fn dispatch_depth(&self) -> usize {
        ServerContext::dispatch_depth(&self.inner)
    }

    fn enter_dispatch(&mut self) -> SdkResult<()> {
        ServerContext::enter_dispatch(&mut self.inner)
    }

    fn exit_dispatch(&mut self) {
        ServerContext::exit_dispatch(&mut self.inner);
    }
}

fn write_config(host: &mut TestHost, config: &MiningWorldsConfig) -> SdkResult<()> {
    let raw = toml::to_string(config)
        .map_err(|err| SdkError::ConfigError(format!("render config: {err}")))?;
    host.server_mut()
        .server_mut()
        .config_mut()
        .save_raw(&format!("{PLUGIN_NAME}/{CONFIG_PATH}"), &raw)
}

fn setup(
    config: MiningWorldsConfig,
) -> SdkResult<(TestHost, PluginManager, std::sync::Arc<MiningWorldsService>)> {
    let mut host = TestHost::new();
    host.add_fallback_world()?;
    write_config(&mut host, &config)?;
    let plugin = MiningWorldsPlugin::new();
    let service = plugin.service();
    let mut manager = PluginManager::new();
    manager.register(Box::new(plugin))?;
    manager.enable_plugin(PLUGIN_NAME, &mut host)?;
    Ok((host, manager, service))
}

fn default_test_config() -> MiningWorldsConfig {
    MiningWorldsConfig {
        reset_warning_seconds: 0,
        fallback_world: "overworld".to_owned(),
        worlds: vec![
            MiningWorldConfig {
                name: "mining_overworld".to_owned(),
                environment: "normal".to_owned(),
                generator: Some("normal".to_owned()),
                seed: 1001,
                seed_step: 1000,
                reset_interval_seconds: 60,
            },
            MiningWorldConfig {
                name: "mining_nether".to_owned(),
                environment: "nether".to_owned(),
                generator: Some("nether".to_owned()),
                seed: 2002,
                seed_step: 1000,
                reset_interval_seconds: 60,
            },
        ],
        ..MiningWorldsConfig::default()
    }
}

fn dispatch(
    host: &mut TestHost,
    actor: &CommandActor,
    line: &str,
) -> (SdkResult<CommandResult>, Vec<String>) {
    let dispatcher = std::mem::take(CommandHost::commands_mut(host));
    let mut sink = VecMessageSink::new();
    let result = dispatcher.dispatch(actor, host, line, &mut sink);
    *CommandHost::commands_mut(host) = dispatcher;
    (result, sink.messages().to_vec())
}

#[test]
fn provisioning_status_list_and_teleport_commands() -> SdkResult<()> {
    let (mut host, mut manager, service) = setup(default_test_config())?;
    assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
    assert!(host.services().contains::<MiningWorldsService>());
    let provisioned: Vec<String> = host
        .lifecycle
        .provisioned
        .iter()
        .map(|spec| spec.id.as_str().to_owned())
        .collect();
    assert_eq!(provisioned, vec!["mining_overworld", "mining_nether"]);
    assert!(service.worlds().iter().all(|world| world.provisioned));
    host.add_player_in(1, "Alice", "mining_overworld")?;

    let (result, messages) = dispatch(&mut host, &CommandActor::console(), "/mining status");
    assert!(result.map(|r| r.is_ok()).unwrap_or(false), "{messages:?}");
    assert!(
        messages
            .iter()
            .any(|line| line.contains("worlds=2") && line.contains("provisioned=2")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|line| line.contains("mining_overworld") && line.contains("players=1")),
        "{messages:?}"
    );

    let (result, messages) = dispatch(&mut host, &CommandActor::console(), "/mining list");
    assert!(result.map(|r| r.is_ok()).unwrap_or(false), "{messages:?}");
    assert!(messages.iter().any(|line| line.contains("mining_nether")));

    let actor = CommandActor::player(PlayerRef::new(PlayerId::new(1), "Alice"), None);
    let (result, messages) = dispatch(&mut host, &actor, "/mining tp mining_nether");
    assert!(result.map(|r| r.is_ok()).unwrap_or(false), "{messages:?}");
    assert!(messages.iter().any(|line| line.contains("Teleported")));
    assert_eq!(
        host.player_location(1)
            .map(|loc| loc.world.as_str().to_owned()),
        Some("mining_nether".to_owned())
    );
    let (result, _) = dispatch(&mut host, &CommandActor::console(), "/mining tp");
    assert!(matches!(result, Ok(CommandResult::Error(_))));

    manager.disable_plugin(PLUGIN_NAME, &mut host)?;
    assert_eq!(host.commands().command_count(), 0);
    Ok(())
}

#[test]
fn reset_refuses_default_world_and_audits() -> SdkResult<()> {
    let (mut host, mut manager, _service) = setup(default_test_config())?;
    let (result, messages) = dispatch(
        &mut host,
        &CommandActor::console(),
        "/mining reset overworld",
    );
    assert!(matches!(result, Ok(CommandResult::Error(_))));
    assert!(
        messages
            .iter()
            .any(|line| line.contains("Refusing to reset reserved default world")),
        "{messages:?}"
    );
    assert!(host.lifecycle.resets.is_empty());
    assert!(host.audit.records.iter().any(|record| {
        record.action == "reset_world"
            && record.target.as_deref() == Some("overworld")
            && !record.success
    }));
    manager.disable_plugin(PLUGIN_NAME, &mut host)?;
    Ok(())
}

#[test]
fn reset_evacuates_player_rotates_seed_and_audits() -> SdkResult<()> {
    let (mut host, mut manager, service) = setup(default_test_config())?;
    host.add_player_in(1, "Alice", "mining_overworld")?;
    let (result, messages) = dispatch(
        &mut host,
        &CommandActor::console(),
        "/mining reset mining_overworld",
    );
    assert!(result.map(|r| r.is_ok()).unwrap_or(false), "{messages:?}");
    assert!(
        messages
            .iter()
            .any(|line| line.contains("reset complete") && line.contains("seed=2001")),
        "{messages:?}"
    );
    assert_eq!(host.lifecycle.resets.len(), 1);
    let plan = &host.lifecycle.resets[0];
    assert_eq!(plan.world.as_str(), "mining_overworld");
    assert_eq!(plan.seed, Some(2001));
    let location = host.player_location(1);
    assert_eq!(
        location.as_ref().map(|loc| loc.world.as_str().to_owned()),
        Some("overworld".to_owned())
    );
    assert_eq!(
        location.as_ref().map(|loc| (loc.x, loc.y, loc.z)),
        Some((0.0, 64.0, 0.0))
    );
    assert_eq!(host.snapshots.requests.len(), 1);
    assert!(
        host.snapshots.requests[0]
            .path
            .to_string_lossy()
            .contains("pre-reset-mining_overworld")
    );
    let record = host
        .audit
        .records
        .iter()
        .find(|record| record.action == "reset_world" && record.success);
    assert!(record.is_some(), "{:?}", host.audit.records);
    if let Some(record) = record {
        assert_eq!(record.target.as_deref(), Some("mining_overworld"));
        assert!(
            record
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("seed=2001")
        );
        assert!(
            record
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("evacuated=1")
        );
        assert!(
            record
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("backup_job=1")
        );
    }

    let (result, _) = dispatch(
        &mut host,
        &CommandActor::console(),
        "/mining reset mining_overworld",
    );
    assert!(result.map(|r| r.is_ok()).unwrap_or(false));
    assert_eq!(host.lifecycle.resets[1].seed, Some(3001));

    let (result, _) = dispatch(
        &mut host,
        &CommandActor::console(),
        "/mining reset mining_overworld 777",
    );
    assert!(result.map(|r| r.is_ok()).unwrap_or(false));
    assert_eq!(host.lifecycle.resets[2].seed, Some(777));
    assert_eq!(
        service
            .worlds()
            .into_iter()
            .find(|world| world.name == "mining_overworld")
            .map(|world| world.seed),
        Some(777)
    );
    manager.disable_plugin(PLUGIN_NAME, &mut host)?;
    Ok(())
}

#[test]
fn countdown_warns_then_evacuates_before_lifecycle_reset() -> SdkResult<()> {
    let mut config = default_test_config();
    config.reset_warning_seconds = 2;
    let (mut host, mut manager, service) = setup(config)?;
    host.add_player_in(1, "Alice", "mining_overworld")?;

    let line = match service.start_reset(&mut host, "mining_overworld", None, "CONSOLE", 10_000) {
        Ok(line) => line,
        Err(err) => return Err(SdkError::PluginError(format!("start reset failed: {err}"))),
    };
    assert!(line.contains("starting in 2s"), "{line}");
    assert!(
        host.broadcasts()
            .iter()
            .any(|line| line.contains("starting in 2s")),
        "{:?}",
        host.broadcasts()
    );
    assert!(host.lifecycle.resets.is_empty());
    assert_eq!(
        host.player_location(1)
            .map(|loc| loc.world.as_str().to_owned()),
        Some("mining_overworld".to_owned())
    );

    service.tick(&mut host, 11_000);
    assert!(
        host.broadcasts()
            .iter()
            .any(|line| line.contains("Resetting 'mining_overworld' in 1s")),
        "{:?}",
        host.broadcasts()
    );
    assert!(host.lifecycle.resets.is_empty());

    service.tick(&mut host, 12_000);
    assert_eq!(host.lifecycle.resets.len(), 1);
    assert_eq!(
        host.player_location(1)
            .map(|loc| loc.world.as_str().to_owned()),
        Some("overworld".to_owned())
    );
    assert!(
        host.broadcasts()
            .iter()
            .any(|line| line.contains("reset complete"))
    );
    assert!(host.audit.records.iter().any(|record| {
        record.action == "reset_world" && record.success && record.actor == "CONSOLE"
    }));
    manager.disable_plugin(PLUGIN_NAME, &mut host)?;
    Ok(())
}

#[test]
fn scheduled_reset_triggers_from_tick_and_evacuates() -> SdkResult<()> {
    let mut config = default_test_config();
    config.worlds.truncate(1);
    let (mut host, mut manager, service) = setup(config)?;
    host.add_player_in(1, "Alice", "mining_overworld")?;
    let due = service
        .worlds()
        .into_iter()
        .find(|world| world.name == "mining_overworld")
        .and_then(|world| world.next_reset_millis)
        .unwrap_or_default();
    service.tick(&mut host, due.saturating_sub(1));
    assert!(host.lifecycle.resets.is_empty());
    service.tick(&mut host, due);
    assert_eq!(host.lifecycle.resets.len(), 1);
    assert_eq!(host.lifecycle.resets[0].world.as_str(), "mining_overworld");
    assert_eq!(
        host.player_location(1)
            .map(|loc| loc.world.as_str().to_owned()),
        Some("overworld".to_owned())
    );
    assert!(host.audit.records.iter().any(|record| {
        record.action == "reset_world" && record.actor == "scheduler" && record.success
    }));
    manager.disable_plugin(PLUGIN_NAME, &mut host)?;
    Ok(())
}

#[test]
fn failed_reset_keeps_player_evacuated_and_audits_failure() -> SdkResult<()> {
    let (mut host, mut manager, _service) = setup(default_test_config())?;
    host.add_player_in(1, "Alice", "mining_overworld")?;
    host.lifecycle.fail_next_reset = true;
    let (result, messages) = dispatch(
        &mut host,
        &CommandActor::console(),
        "/mining reset mining_overworld",
    );
    assert!(matches!(result, Ok(CommandResult::Error(_))));
    assert!(
        messages.iter().any(|line| line.contains("reset failed")),
        "{messages:?}"
    );
    assert!(host.audit.records.iter().any(|record| {
        record.action == "reset_world"
            && !record.success
            && record.target.as_deref() == Some("mining_overworld")
    }));
    assert_eq!(
        host.player_location(1)
            .map(|loc| loc.world.as_str().to_owned()),
        Some("overworld".to_owned())
    );
    manager.disable_plugin(PLUGIN_NAME, &mut host)?;
    Ok(())
}

#[test]
fn chunk_world_fallback_provisions_when_lifecycle_absent() -> SdkResult<()> {
    let mut host = TestHost::new();
    host.add_fallback_world()?;
    host.lifecycle_enabled = false;
    write_config(&mut host, &default_test_config())?;
    let plugin = MiningWorldsPlugin::new();
    let service = plugin.service();
    let mut manager = PluginManager::new();
    manager.register(Box::new(plugin))?;
    manager.enable_plugin(PLUGIN_NAME, &mut host)?;
    assert!(host.lifecycle.provisioned.is_empty());
    let ids = ServerContext::world_ids(&host);
    assert!(ids.iter().any(|id| id.as_str() == "mining_overworld"));
    assert!(ids.iter().any(|id| id.as_str() == "mining_nether"));
    assert!(service.worlds().iter().all(|world| world.provisioned));
    manager.disable_plugin(PLUGIN_NAME, &mut host)?;
    Ok(())
}

#[test]
fn panel_descriptor_exposes_worlds_seeds_schedule_and_players() -> SdkResult<()> {
    let (mut host, mut manager, service) = setup(default_test_config())?;
    host.add_player_in(1, "Alice", "mining_overworld")?;
    service.refresh_player_counts(&mut host);
    let panel = service.panel_descriptor();
    assert_eq!(panel.id, PLUGIN_NAME);
    assert!(panel.widgets.iter().any(|widget| matches!(
        widget,
        PanelWidget::Metric { label, value, .. } if label == "active_players" && (*value - 1.0).abs() < f64::EPSILON
    )));
    assert!(panel.widgets.iter().any(|widget| match widget {
        PanelWidget::Table { columns, rows } => {
            columns.iter().any(|column| column == "seed")
                && columns
                    .iter()
                    .any(|column| column == "next_reset_in_seconds")
                && columns.iter().any(|column| column == "players")
                && rows
                    .iter()
                    .any(|row| row[0] == "mining_overworld" && row[3] == "1001" && row[5] == "1")
        }
        _ => false,
    }));
    assert!(panel.widgets.iter().any(|widget| match widget {
        PanelWidget::Text { text } => {
            let text = text.to_plain_text();
            text.contains("worlds=2") && text.contains("fallback=overworld")
        }
        _ => false,
    }));
    manager.disable_plugin(PLUGIN_NAME, &mut host)?;
    Ok(())
}
