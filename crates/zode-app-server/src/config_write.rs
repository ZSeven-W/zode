use std::io;
use std::path::Path;

use serde_json::Value;
use zode_app_server_protocol::rpc::{ErrorObject, INVALID_PARAMS};
use zode_core::config::{ConfigManager, ZodeConfig};

use crate::error::error;

pub const CONFIG_KEYS: &[&str] = &[
    "provider",
    "providers",
    "images",
    "theme",
    "currency",
    "language",
    "goal",
    "autoLoopMaxTurns",
    "effort",
    "showThinking",
    "showToolDetails",
    "mouseCapture",
    "autonomousOrchestration",
    "skillDiscipline",
    "openspecAwareness",
    "permissions",
    "sandbox",
    "maxOutputTokens",
    "maxIterations",
    "subagentMaxIterations",
    "maxApiRetries",
    "autoUpdate",
    "contextWindow",
    "temperature",
    "promptCache",
    "plugins",
    "tools",
    "lsp",
    "openpencil",
    "browser",
    "noema",
    "compact",
    "backgroundWatchdog",
];

pub fn merge_patch(current: &ZodeConfig, patch: Value) -> Result<ZodeConfig, ErrorObject> {
    let patch = patch
        .as_object()
        .ok_or_else(|| error(INVALID_PARAMS, "config patch must be an object"))?;
    for key in patch.keys() {
        if !CONFIG_KEYS.contains(&key.as_str()) {
            return Err(error(INVALID_PARAMS, format!("unknown config key: {key}")));
        }
    }

    let mut merged = serde_json::to_value(current)
        .map_err(|err| error(INVALID_PARAMS, format!("could not serialize config: {err}")))?;
    let object = merged
        .as_object_mut()
        .expect("ZodeConfig always serializes as an object");
    for (key, value) in patch {
        object.insert(key.clone(), value.clone());
    }
    serde_json::from_value(merged)
        .map_err(|err| error(INVALID_PARAMS, format!("invalid config: {err}")))
}

pub fn persist_patch(config_dir: &Path, patch: &Value) -> io::Result<()> {
    let patch = patch.as_object().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "config patch must be an object",
        )
    })?;
    ConfigManager::update_global_document_in(config_dir, |document| {
        for (key, value) in patch {
            document.insert(key.clone(), value.clone());
        }
        Ok(())
    })
    .map_err(io::Error::other)
}
