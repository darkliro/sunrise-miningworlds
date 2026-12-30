//! Sunrise SDK binding: lifecycle, scheduler, commands and admin panel.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use sunrise_plugin_sdk::admin_panel::PanelDescriptor;
use sunrise_plugin_sdk::brigadier::ArgumentType;
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{MessageSink, Plugin, PluginContext, SdkResult, ServerContext};

use crate::MiningWorldsPlugin;
use crate::PLUGIN_NAME;
use crate::config::{CONFIG_PATH, MiningWorldsConfig, load_config, save_config};
use crate::engine::MINING_PREFIX;
use crate::service::MiningWorldsService;

pub const COMMAND_NAME: &str = "mining";
pub const PERMISSION_NODE: &str = "miningworlds.admin";

const TICKS_PER_SECOND: u64 = 20;

#[must_use]
pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub(crate) fn current_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

impl Plugin for MiningWorldsPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let load_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            let config = match &loaded {
                Ok(config) => config.clone(),
                Err(_) => MiningWorldsConfig::default().normalized(),
            };
            if !store.exists(CONFIG_PATH)
                && let Err(err) = save_config(&store, &config)
            {
                Err(err)
            } else {
                loaded
            }
        };
        let config = match load_result {
            Ok(config) => config,
            Err(err) => {
                ctx.logger().warn(
                    PLUGIN_NAME,
                    &format!("failed to load config, using defaults: {err}"),
                );
                MiningWorldsConfig::default().normalized()
            }
        };
        self.service.replace_config(config.clone());
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger().warn(
                PLUGIN_NAME,
                &format!("failed to load persisted state: {err}"),
            );
        }
        self.service
            .set_host_bindings(ctx.chunk_ticket_owner(), ctx.snapshot_owner());
        ctx.register_service(Arc::clone(&self.service))?;
        register_commands(ctx, &self.service)?;
        if config.enabled {
            let now = current_millis();
            for line in self.service.provision_worlds(ctx.server(), now) {
                ctx.logger().info(PLUGIN_NAME, &line);
            }
            let service = Arc::clone(&self.service);
            let owner = ctx.folia_owner();
            let task_id = ctx.server().global_scheduler_mut().run_at_fixed_rate(
                &owner,
                TICKS_PER_SECOND,
                TICKS_PER_SECOND,
                Box::new(move |server, _handle| {
                    let now = current_millis();
                    let _ = service.tick(server, now);
                }),
            )?;
            self.tick_task = Some(task_id);
        }
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        if let Some(id) = self.tick_task.take() {
            let owner = ctx.folia_owner();
            let _ = ctx.server().global_scheduler_mut().cancel(&owner, id);
        }
        let persist_result = {
            let store = ctx.config();
            self.service.persist(&store)
        };
        if let Err(err) = persist_result {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to persist config: {err}"));
        }
        if let Err(err) = self.service.persist_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to persist state: {err}"));
        }
        ctx.logger().info(PLUGIN_NAME, "disabled");
        Ok(())
    }
}

fn command_specs(service: &Arc<MiningWorldsService>) -> CommandSpec {
    let suggestions: Vec<String> = service.worlds().into_iter().map(|w| w.name).collect();
    CommandSpec::new(COMMAND_NAME)
        .permission(PERMISSION_NODE)
        .description("Manage scheduled mining worlds: status, list, teleport and reset")
        .usage("/mining <subcommand:choice>")
        .subcommand(
            CommandSpec::new("tp")
                .description("Teleport to a configured mining world")
                .usage("/mining tp [world:word]")
                .arg(
                    ArgSpec::optional("world")
                        .with_type(ArgumentType::Word)
                        .with_suggestions(suggestions.clone()),
                ),
        )
        .subcommand(
            CommandSpec::new("status")
                .description("Show mining world schedules, seeds and active players")
                .usage("/mining status"),
        )
        .subcommand(
            CommandSpec::new("reset")
                .description("Start a safe reset of a mining world with optional seed")
                .usage("/mining reset <world:word> [seed:int]")
                .arg(
                    ArgSpec::required("world")
                        .with_type(ArgumentType::Word)
                        .with_suggestions(suggestions),
                )
                .arg(ArgSpec::optional("seed").with_type(ArgumentType::Integer {
                    min: i32::MIN,
                    max: i32::MAX,
                })),
        )
        .subcommand(
            CommandSpec::new("list")
                .description("List configured mining worlds")
                .usage("/mining list"),
        )
        .subcommand(
            CommandSpec::new("reload")
                .description("Reload mining world configuration from ConfigStore")
                .usage("/mining reload"),
        )
}

pub fn register_commands(
    ctx: &mut PluginContext<'_>,
    service: &Arc<MiningWorldsService>,
) -> SdkResult<()> {
    let spec = command_specs(service);
    let handler_service = Arc::clone(service);
    ctx.register_command(
        spec,
        Box::new(move |command_ctx: &CommandContext<'_>, server, sink| {
            handle_command(&handler_service, command_ctx, server, sink)
        }),
    )
}

fn handle_command(
    service: &Arc<MiningWorldsService>,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn MessageSink,
) -> CommandResult {
    let now = current_millis();
    service.refresh_player_counts(server);
    service.mark_now(now);
    let subcommand = ctx
        .args
        .first()
        .map(|arg| arg.to_ascii_lowercase())
        .unwrap_or_default();
    match subcommand.as_str() {
        "" | "status" => {
            let mut lines = vec![service.status_line()];
            lines.extend(service.world_lines(MINING_PREFIX));
            for line in &lines {
                sink.send_message(line);
            }
            CommandResult::Ok(lines.first().cloned())
        }
        "list" => {
            let mut lines = vec![format!(
                "{MINING_PREFIX} configured worlds={}",
                service.worlds().len()
            )];
            lines.extend(service.world_lines(MINING_PREFIX));
            for line in &lines {
                sink.send_message(line);
            }
            CommandResult::Ok(lines.first().cloned())
        }
        "tp" => {
            let target = ctx.args.get(1).map(String::as_str);
            match service.teleport_player(server, ctx.actor, target) {
                Ok(message) => {
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(message) => {
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "reload" => {
            let store =
                sunrise_plugin_sdk::config::ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.load(&store) {
                Ok(config) => {
                    service.persist_state_async();
                    let message = format!(
                        "{MINING_PREFIX} Reloaded configuration ({} mining world(s))",
                        config.worlds.len()
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{MINING_PREFIX} Failed to reload configuration: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "reset" => {
            let Some(world) = ctx.args.get(1) else {
                let usage = "Usage: /mining reset <world:word> [seed:int]";
                sink.send_message(usage);
                return CommandResult::Usage(usage.to_owned());
            };
            let seed = match ctx.args.get(2) {
                None => None,
                Some(raw) => match raw.parse::<i64>() {
                    Ok(seed) => Some(seed),
                    Err(_) => {
                        let usage = "Usage: /mining reset <world:word> [seed:int]";
                        sink.send_message(usage);
                        return CommandResult::Usage(usage.to_owned());
                    }
                },
            };
            match service.start_reset(server, world, seed, ctx.actor.name(), now) {
                Ok(message) => {
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(message) => {
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        other => {
            let message = format!(
                "{MINING_PREFIX} Unknown subcommand '{other}'. Usage: /mining <subcommand:choice>"
            );
            sink.send_message(&message);
            CommandResult::Usage("/mining <subcommand:choice>".to_owned())
        }
    }
}

#[must_use]
pub fn panel_descriptor(service: &MiningWorldsService) -> PanelDescriptor {
    service.panel_descriptor()
}
