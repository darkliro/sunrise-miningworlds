# Changelog

## v0.1.0

- Initial release of `sunrise-miningworlds` for Sunrise SDK 8.2.0 (API 0.2).
- Wired `WorldLifecycleHost`, `ChunkWorldHost` and `AuditSink` host seams for resource-world
  provisioning, resets and structured audit logging.
- Configurable `mining_overworld`, `mining_nether` and `mining_end` resource worlds with per-world
  environment, generator, seed, seed rotation step and reset interval.
- Safe reset protocol: broadcast countdown warnings, evacuate players in the target world to the
  configured fallback/spawn world, request a pre-reset snapshot, then call
  `WorldLifecycleHost::reset`; reserved default worlds are always refused.
- Deterministic seed rotation and manual seed overrides through
  `/mining reset <world:word> [seed:int]`.
- Added `/mining tp [world:word]`, `/mining status`, `/mining reset <world:word> [seed:int]` and
  `/mining list` with strict argument usage.
- Added `PanelDescriptor` builder exposing mining worlds, current seeds, next scheduled reset,
  active player counts and reset totals.
- Added unit and integration coverage for provisioning, default-world refusal, evacuation before
  reset, seed rotation, audit logging and the admin panel descriptor.
