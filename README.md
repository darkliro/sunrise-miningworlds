# sunrise-miningworlds

Scheduled resource-world provisioning and reset automation for
[Sunrise](https://playsunrise.net/docs/modding) servers, built on the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation written against the Sunrise plugin SDK 8.2 contracts.
It contains zero upstream Java code; nothing is copied, translated, linked, or vendored from any
upstream Java plugin.

## What it does

- **Resource-world provisioning** through `WorldLifecycleHost::provision` (with a `ChunkWorldHost`
  creation fallback) for configurable mining worlds such as `mining_overworld`, `mining_nether`
  and `mining_end`, each with its own environment, generator, seed, seed rotation step and reset
  interval.
- **Deterministic seed rotation**: scheduled resets advance each world's seed by `seed_step`;
  `/mining reset <world> [seed]` can pin an explicit seed.
- **Safe reset protocol**: broadcasts countdown warnings, evacuates every online player inside
  the target world to the configured fallback/spawn world, requests a pre-reset snapshot when
  `WorldSnapshotHost` is available, then calls `WorldLifecycleHost::reset`. Reserved default and
  vanilla worlds are always refused.
- **Audit logging** through `AuditSink`: every reset and provisioning attempt records a structured
  `AuditRecord` (successful resets include the new seed, evacuation count and pre-reset backup job).
- **Admin console panel**: `MiningWorldsService::panel_descriptor()` returns an SDK 8.2
  `PanelDescriptor` showing configured mining worlds, current seeds, next scheduled reset, active
  player counts and reset totals.
- **Configuration** persisted through `ConfigStore` at `miningworlds.toml`; defaults are written on
  first enable and saved again on disable.

## Commands

Root command `/mining`, permission `miningworlds.admin` (console always allowed).

| Command | Description |
| --- | --- |
| `/mining tp [world:word]` | Teleport yourself to a configured mining world (defaults to the first configured world). |
| `/mining status` | Show schedules, seeds, active player counts and any pending reset countdown. |
| `/mining reset <world:word> [seed:int]` | Start a safe reset of a mining world, optionally with an explicit seed. |
| `/mining list` | List configured mining worlds with environment, generator, seed, schedule, players and provisioned state. |

## Configuration

`miningworlds.toml` is created with defaults on first enable:

```toml
enabled = true
reset_warning_seconds = 10
fallback_world = "minecraft:overworld"
fallback_x = 0.0
fallback_y = 64.0
fallback_z = 0.0

[[worlds]]
name = "mining_overworld"
environment = "normal"
generator = "normal"
seed = 1001
seed_step = 1000
reset_interval_seconds = 3600

[[worlds]]
name = "mining_nether"
environment = "nether"
generator = "nether"
seed = 2002
seed_step = 1000
reset_interval_seconds = 3600

[[worlds]]
name = "mining_end"
environment = "end"
generator = "end"
seed = 3003
seed_step = 1000
reset_interval_seconds = 3600
```

Reserved default world names (`overworld`, `minecraft:overworld`, `world`, nether/end variants)
are rejected during configuration normalization and refused by reset commands.

## Development

```sh
cargo fmt --check
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
sunrise-plugin check .
sunrise-plugin pack . sunrise-miningworlds-v0.1.0.smod --release --locked
```
