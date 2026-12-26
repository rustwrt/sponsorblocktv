// SPDX-License-Identifier: GPL-3.0-or-later
//! Build identity is compiled into both executables. It is not a signature or
//! proof of qualification; production must verify the external signed manifest.
use serde_json::{json, Value};
pub const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_API: u32 = 1;
pub const ENGINE_METHODS: &[&str] = &[
    "health", "status", "device.list", "device.show", "policy.get",
    "policy.set", "playback.control", "command.status",
];
pub fn info(binary: &str, capabilities: &[&str]) -> Value {
    json!({
        "schema":1,
        "binary":binary,
        "core_version":CORE_VERSION,
        "build_revision":option_env!("SBTV_BUILD_REVISION").and_then(|s| s.parse::<u32>().ok()),
        "source_sha":option_env!("SBTV_BUILD_SOURCE_SHA"),
        "build_id":option_env!("SBTV_BUILD_ID"),
        "protocol_api":PROTOCOL_API,
        "supported_protocols":[0,1], // shared core contract baseline
        "ipc_protocols":if binary=="sponsorblocktv-cast-bridge"{json!([])}else if binary=="sponsorblocktvctl"{json!([1])}else{json!([0,1])},
        "capabilities":capabilities,
    })
}
pub fn engine_info() -> Value {
    info("sponsorblocktv-engine", ENGINE_METHODS)
}
pub fn bridge_info() -> Value {
    info("sponsorblocktv-cast-bridge", &["self-test","interfaces","discover","query","query-lan","probe-lan"])
}
