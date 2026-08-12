use std::collections::BTreeSet;

use serde_json::json;
use tempfile::tempdir;
use zode_app_server_protocol::rpc::INVALID_PARAMS;
use zode_core::config::{ConfigManager, ZodeConfig};

use crate::config_write::{merge_patch, persist_patch, CONFIG_KEYS};

#[test]
fn whitelist_matches_every_serialized_zode_config_key() {
    let serialized = serde_json::to_value(ZodeConfig::default()).unwrap();
    let actual = serialized
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>();
    let declared = [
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
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<BTreeSet<_>>();
    let expected = CONFIG_KEYS
        .iter()
        .map(|key| (*key).to_string())
        .collect::<BTreeSet<_>>();
    assert!(actual.is_subset(&expected));
    assert_eq!(expected, declared);
}

#[test]
fn unknown_patch_key_is_rejected_by_name() {
    let error = merge_patch(&ZodeConfig::default(), json!({"notAConfigKey": true})).unwrap_err();
    assert_eq!(error.code, INVALID_PARAMS);
    assert!(error.message.contains("notAConfigKey"));
}

#[test]
fn invalid_patch_value_reports_serde_error() {
    let error = merge_patch(&ZodeConfig::default(), json!({"maxIterations": "many"})).unwrap_err();
    assert_eq!(error.code, INVALID_PARAMS);
    assert!(error.message.contains("invalid type"));
}

#[test]
fn shallow_patch_replaces_a_top_level_value() {
    let config = merge_patch(&ZodeConfig::default(), json!({"theme": "dark"})).unwrap();
    assert_eq!(config.theme.as_deref(), Some("dark"));
}

#[test]
fn subagent_iteration_budget_patch_accepts_bounded_and_unbounded_values() {
    let bounded =
        merge_patch(&ZodeConfig::default(), json!({"subagentMaxIterations": 64})).unwrap();
    assert_eq!(bounded.subagent_max_iterations, Some(64));

    let unbounded = merge_patch(&bounded, json!({"subagentMaxIterations": 0})).unwrap();
    assert_eq!(unbounded.subagent_max_iterations, Some(0));
}

#[test]
fn background_watchdog_patch_preserves_false_and_zero() {
    let config = merge_patch(
        &ZodeConfig::default(),
        json!({
            "backgroundWatchdog": {
                "enabled": false,
                "maxRetries": 0,
                "inactivityTimeoutSecs": 45
            }
        }),
    )
    .unwrap();
    assert_eq!(config.background_watchdog.enabled, Some(false));
    assert_eq!(config.background_watchdog.max_retries, Some(0));
    assert_eq!(
        config.background_watchdog.inactivity_timeout().as_secs(),
        45
    );
}

#[test]
fn persist_patch_preserves_unknown_file_keys() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("config.json");
    std::fs::write(&path, r#"{"futureKey":{"keep":true},"theme":"light"}"#).unwrap();

    persist_patch(dir.path(), &json!({"theme": "dark"})).unwrap();

    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(saved["futureKey"], json!({"keep": true}));
    assert_eq!(saved["theme"], "dark");
}

#[test]
fn persist_patch_and_typed_update_preserve_each_others_fields() {
    let dir = tempdir().unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));

    let patch_dir = dir.path().to_path_buf();
    let patch_barrier = barrier.clone();
    let patcher = std::thread::spawn(move || {
        patch_barrier.wait();
        persist_patch(&patch_dir, &json!({"theme": "dark"})).unwrap();
    });

    let typed_dir = dir.path().to_path_buf();
    let typed_barrier = barrier.clone();
    let typed = std::thread::spawn(move || {
        typed_barrier.wait();
        ConfigManager::update_global_in(&typed_dir, |config| {
            config.currency = Some("EUR".into());
        })
        .unwrap();
    });

    barrier.wait();
    patcher.join().unwrap();
    typed.join().unwrap();

    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(ConfigManager::global_path_in(dir.path())).unwrap())
            .unwrap();
    assert_eq!(saved["theme"], "dark");
    assert_eq!(saved["currency"], "EUR");
}
