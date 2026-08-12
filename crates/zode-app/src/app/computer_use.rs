//! Desktop-side effect handling for the Computer Use settings page
//! (`SettingsCategory::ComputerUse`): live TCC permission status, opening
//! System Settings, and reading/writing the config-backed tool-group toggle
//! and allowed-apps list.
//!
//! `consume_computer_use_command` mirrors `external_preview.rs`'s
//! `consume_*_command` shape - these commands never reach
//! `reduce_settings_command` because they need real OS/file I/O, which
//! `zode-app-model` deliberately cannot perform.
//!
//! `allowedApps`/`anyApp` are enforced by the live `computer_act` policy.
//! Successful policy writes replace that shared policy in place, so loaded
//! sessions observe the next authorization without an engine rebuild. The
//! tool-group enable switch only changes config and requires a desktop restart.

use std::path::Path;
use zode_app_model::{
    AppCommand, ComputerPermissionState, ComputerUseSnapshot, LoadState, ZodeAppState,
};
use zode_core::config::{ConfigManager, ZodeConfig};

use crate::services::ExternalOpenService;

pub(super) fn consume_computer_use_command(
    state: &mut ZodeAppState,
    external_open: &dyn ExternalOpenService,
    policy: Option<&zode_core::computer::ComputerAppPolicy>,
    command: &AppCommand,
) -> bool {
    match command {
        AppCommand::OpenComputerUsePermissionSettings(pane) => {
            if let Err(error) = external_open.open_system_settings_pane(*pane) {
                eprintln!("zode-app: opening system settings failed: {error}");
            }
            true
        }
        AppCommand::SetComputerToolEnabled(enabled) => {
            let enabled = *enabled;
            update_config(state, policy, move |config| {
                config.computer.enabled = Some(enabled);
            });
            true
        }
        AppCommand::SetComputerAnyApp(any_app) => {
            let any_app = *any_app;
            update_config(state, policy, move |config| {
                config.computer.any_app = Some(any_app);
            });
            true
        }
        AppCommand::AddComputerAllowedApp(app) => {
            let app = app.trim().to_owned();
            if app.is_empty() {
                return true;
            }
            update_config(state, policy, |config| {
                if !config
                    .computer
                    .allowed_apps
                    .iter()
                    .any(|existing| existing == &app)
                {
                    config.computer.allowed_apps.push(app);
                }
            });
            state.computer_use.allowed_app_input.clear();
            true
        }
        AppCommand::RemoveComputerAllowedApp(app) => {
            let app = app.clone();
            update_config(state, policy, move |config| {
                config
                    .computer
                    .allowed_apps
                    .retain(|existing| existing != &app);
            });
            true
        }
        AppCommand::SetComputerAllowedAppInput(value) => {
            state.computer_use.allowed_app_input = value.clone();
            true
        }
        _ => false,
    }
}

/// Loads the global config, applies `mutate`, persists it, then refreshes
/// `state.local_settings.computer` from the saved result - a failed
/// read/write surfaces as `LoadState::Failed` instead of silently drifting
/// from disk.
fn update_config(
    state: &mut ZodeAppState,
    policy: Option<&zode_core::computer::ComputerAppPolicy>,
    mutate: impl FnOnce(&mut ZodeConfig),
) {
    let config_dir = match ConfigManager::config_dir() {
        Ok(config_dir) => config_dir,
        Err(error) => {
            state.local_settings.computer = LoadState::Failed(error.to_string());
            return;
        }
    };
    update_config_in(state, policy, &config_dir, mutate);
}

fn update_config_in(
    state: &mut ZodeAppState,
    policy: Option<&zode_core::computer::ComputerAppPolicy>,
    config_dir: &Path,
    mutate: impl FnOnce(&mut ZodeConfig),
) {
    let config = match ConfigManager::update_global_in(config_dir, |config| {
        let before = config.computer.clone();
        mutate(config);
        if config.computer != before {
            config.computer.bump_policy_revision();
        }
    }) {
        Ok(config) => config,
        Err(error) => {
            state.local_settings.computer = LoadState::Failed(error.to_string());
            return;
        }
    };
    if let Some(policy) = policy {
        policy.replace(&config.computer);
    }
    state.local_settings.computer = LoadState::Ready(snapshot_from_config(&config));
}

/// Global config + live permission status, as `SettingsCategory::ComputerUse`
/// shows it. `computer.*` is desktop-wide (unlike per-project config), so -
/// symmetrically with `update_config`'s writes - this always reads the
/// global config file, not a project-merged view.
pub(super) fn load_computer_use_snapshot() -> LoadState<ComputerUseSnapshot> {
    match ConfigManager::load_global() {
        Ok(config) => LoadState::Ready(snapshot_from_config(&config)),
        Err(error) => LoadState::Failed(error.to_string()),
    }
}

fn snapshot_from_config(config: &ZodeConfig) -> ComputerUseSnapshot {
    let status = zode_app_runtime::computer_permission_status();
    ComputerUseSnapshot {
        accessibility: map_permission(status.accessibility),
        screen_recording: map_permission(status.screen_recording),
        tool_group_enabled: config.computer.enabled(),
        allowed_apps: config.computer.allowed_apps.clone(),
        any_app: config.computer.any_app(),
    }
}

fn map_permission(state: zode_app_runtime::ComputerPermissionState) -> ComputerPermissionState {
    match state {
        zode_app_runtime::ComputerPermissionState::Granted => ComputerPermissionState::Granted,
        zode_app_runtime::ComputerPermissionState::NotGranted => {
            ComputerPermissionState::NotGranted
        }
        zode_app_runtime::ComputerPermissionState::Unsupported => {
            ComputerPermissionState::Unsupported
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zode_core::computer::{AppDecision, ComputerAppPolicy};

    #[test]
    fn a_saved_allowlist_update_reaches_the_live_policy() {
        let config_dir =
            std::env::temp_dir().join(format!("zode-computer-policy-{}", uuid::Uuid::new_v4()));
        let mut state = zode_app_model::demo_state();
        let policy = ComputerAppPolicy::default();

        update_config_in(&mut state, Some(&policy), &config_dir, |config| {
            config.computer.allowed_apps = vec!["Notes".into()];
            config.computer.any_app = Some(false);
        });

        assert_eq!(policy.decision("Notes"), AppDecision::Allowed);
        assert_eq!(policy.decision("Finder"), AppDecision::Denied);
        let saved = ConfigManager::load_global_in(&config_dir).unwrap();
        assert_eq!(saved.computer.allowed_apps, vec!["Notes"]);
        assert_eq!(saved.computer.any_app, Some(false));
        std::fs::remove_dir_all(config_dir).unwrap();
    }
}
