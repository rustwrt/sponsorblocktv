// SPDX-License-Identifier: GPL-3.0-or-later
//! Build identity is compiled into both executables. It is not a signature or
//! proof of qualification; production must verify the external signed manifest.
use serde_json::{json, Value};
pub const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");
// Release compatibility API, distinct from local IPC envelope v1.
pub const PROTOCOL_API: u32 = 2;
pub const ENGINE_METHODS: &[&str] = &[
    "health", "status", "device.list", "device.show", "policy.get", "policy.preview",
    "policy.set", "debug.events.start", "debug.events.read",
    "debug.events.stop", "playback.control", "command.status", "snooze.set", "channel.source", "observability.get", "settings.get", "settings.mutate",
    "profiles.list", "profiles.get", "profiles.create", "profiles.update", "profiles.delete", "profiles.assign",
    "runtime.config.status", "runtime.config.apply",
    #[cfg(feature = "handoff-runtime")]
    "handoff.apply",
];
/// Auto Mute policy values accepted by policy.set / legacy config.
/// `mute_ads` stays as the legacy boolean: 1 = normal, 0 = off;
/// aggressive is only reachable through the explicit enum.
pub const AUTO_MUTE_MODES: &[&str] = &["off", "normal", "aggressive"];
pub fn info(binary: &str, capabilities: &[&str]) -> Value {
    let engine_side = binary != "sponsorblocktv-cast-bridge";
    json!({
        "schema":1,
        "binary":binary,
        "core_version":CORE_VERSION,
        "build_revision":option_env!("SBTV_BUILD_REVISION").and_then(|s| s.parse::<u32>().ok()),
        "source_sha":option_env!("SBTV_BUILD_SOURCE_SHA"),
        "build_id":option_env!("SBTV_BUILD_ID"),
        "build_arch":option_env!("SBTV_BUILD_ARCH"),
        "handoff_api":Value::Null,
        "protocol_api":PROTOCOL_API,
        "profiles_offline_schema":Value::Null,
        "profiles_marker_schema":Value::Null,
        "profiles_migration_inspector_schema":if binary=="sponsorblocktv-engine"{json!(1)}else{Value::Null},
        "runtime_snapshot_schema":if engine_side{json!(2)}else{Value::Null},
        "runtime_owner_schema":if engine_side{json!(1)}else{Value::Null},
        "supported_protocols":[0,1], // shared core contract baseline
        "ipc_protocols":if binary=="sponsorblocktv-cast-bridge"{json!([])}else if binary=="sponsorblocktvctl"{json!([1])}else{json!([0,1])},
        "capabilities":capabilities.iter().copied().filter(|m|!m.starts_with("profiles.")&&!matches!(*m,"policy.set"|"settings.mutate"|"handoff.apply")).collect::<Vec<_>>(),
        "auto_mute_modes":if engine_side{json!(AUTO_MUTE_MODES)}else{json!([])},
        "early_audio_restore":engine_side,
        "prefetch_video_metadata":engine_side,
        "automation_schedule_removed":engine_side,
        "snooze_current_video_removed":engine_side,
        "dry_run_removed":engine_side,
        "undo_segment":engine_side,
        "debug_events":if engine_side{json!({
            "methods":["debug.events.start","debug.events.read","debug.events.stop"],
            "transport":"unix-same-uid",
            "token_required":false,
            "window_seconds":60,
            "max_events":256,
            "retained_events":32,
            "raw_values":false,
            "normalized_values":true,
            "elapsed_ms":true,
            "offline_capture":true,
            "device_info_shape":true,
            "connection_phases":true,
            "premium_dismiss":false,
        })}else{Value::Null},
        // Strict two-state contract, legacy RPC and API v1 alike:
        // "connected" only on validated receiver evidence, every
        // other situation is "disconnected". Why/how long until the
        // next attempt lives in the separate fields below, never in
        // a third connection value.
        "connection_states":if engine_side{json!(["connected","disconnected"])}else{json!([])},
        "connection_reasons":if engine_side{json!([Value::Null,"offline","auth_error","network_error"])}else{json!([])},
        "connection_retry_fields":if engine_side{json!(["connection_reason","retry_count","retry_in_ms"])}else{json!([])},
    })
}
pub fn engine_info() -> Value {
    info("sponsorblocktv-engine", ENGINE_METHODS)
}
pub fn bridge_info() -> Value {
    info("sponsorblocktv-cast-bridge", &["self-test","interfaces","discover","query","query-lan","probe-lan"])
}

#[cfg(test)]
mod prefetch_capability_tests{
    #[test]
    fn prefetch_video_metadata_capability_is_engine_and_ctl_only(){
        let engine=super::engine_info();let bridge=super::bridge_info();
        let ctl=super::info("sponsorblocktvctl",&[]);
        assert_eq!(engine["prefetch_video_metadata"],true);assert_eq!(ctl["prefetch_video_metadata"],true);
        assert_eq!(bridge["prefetch_video_metadata"],false);
        assert_eq!(engine["automation_schedule_removed"],true);assert_eq!(ctl["automation_schedule_removed"],true);assert_eq!(bridge["automation_schedule_removed"],false);
        assert_eq!(engine["snooze_current_video_removed"],true);assert_eq!(ctl["snooze_current_video_removed"],true);assert_eq!(bridge["snooze_current_video_removed"],false);
        assert_eq!(engine["dry_run_removed"],true);assert_eq!(ctl["dry_run_removed"],true);assert_eq!(bridge["dry_run_removed"],false);
        assert_eq!(engine["runtime_snapshot_schema"],2);assert_eq!(engine["protocol_api"],2);
    }
}
