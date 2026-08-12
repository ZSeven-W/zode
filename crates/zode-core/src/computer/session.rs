//! Shared state for native computer-use tools. The backend talks directly to
//! OS APIs in-process; the session additionally owns generation-bound app
//! identity, the live application policy, and the "allow always" flag
//! registry used by `computer_gated`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};

use super::backend::ComputerBackend;
use crate::config::ComputerConfig;

/// Live application policy shared by every computer-use session built from
/// one engine template. Settings updates replace this state in place, so
/// loaded tabs observe the next call without an engine rebuild.
#[derive(Debug)]
pub struct ComputerAppPolicy {
    state: RwLock<ComputerAppPolicyState>,
    version: AtomicU64,
    config_dir: RwLock<Option<PathBuf>>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ComputerAppPolicyState {
    allowed_apps: HashSet<String>,
    any_app: bool,
    persisted_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppDecision {
    Allowed,
    Denied,
    Ask,
}

impl ComputerAppPolicy {
    pub fn from_config(config: &ComputerConfig) -> Arc<Self> {
        Arc::new(Self {
            state: RwLock::new(ComputerAppPolicyState {
                allowed_apps: config.allowed_apps.iter().cloned().collect(),
                any_app: config.any_app(),
                persisted_revision: config.policy_revision,
            }),
            version: AtomicU64::new(1),
            config_dir: RwLock::new(None),
        })
    }

    pub fn replace(&self, config: &ComputerConfig) {
        let next = ComputerAppPolicyState {
            allowed_apps: config.allowed_apps.iter().cloned().collect(),
            any_app: config.any_app(),
            persisted_revision: config.policy_revision,
        };
        let mut state = self.state.write().unwrap();
        if *state == next {
            return;
        }

        // Only a strictly newer persisted snapshot may replace live policy.
        // Equal revisions with different contents indicate a writer that did
        // not bump the revision; older revisions can be delayed disk reads.
        // Reject both so either case cannot roll authorization policy back.
        if next.persisted_revision <= state.persisted_revision {
            return;
        }

        *state = next;
        self.version.fetch_add(1, Ordering::AcqRel);
    }

    pub fn set_config_dir(&self, config_dir: impl AsRef<Path>) {
        *self.config_dir.write().unwrap() = Some(config_dir.as_ref().to_path_buf());
    }

    /// Refresh from the global config before an authorization decision.
    /// Desktop runtimes set the directory once at composition; other hosts
    /// keep an in-memory policy and return immediately.
    pub fn refresh_from_config(&self) -> Result<(), crate::CoreError> {
        let config_dir = self.config_dir.read().unwrap().clone();
        if let Some(config_dir) = config_dir {
            let config = crate::config::ConfigManager::load_global_in(&config_dir)?;
            self.replace(&config.computer);
        }
        Ok(())
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    pub fn decision(&self, app: &str) -> AppDecision {
        self.decision_snapshot(app).0
    }

    pub fn decision_snapshot(&self, app: &str) -> (AppDecision, u64) {
        let state = self.state.read().unwrap();
        let decision = if state.allowed_apps.contains(app) {
            AppDecision::Allowed
        } else if state.any_app {
            AppDecision::Ask
        } else {
            AppDecision::Denied
        };
        (decision, self.version.load(Ordering::Acquire))
    }
}

impl Default for ComputerAppPolicy {
    fn default() -> Self {
        Self {
            state: RwLock::new(ComputerAppPolicyState {
                allowed_apps: HashSet::new(),
                any_app: true,
                persisted_revision: 0,
            }),
            version: AtomicU64::new(1),
            config_dir: RwLock::new(None),
        }
    }
}

#[derive(Debug)]
pub struct ComputerSession {
    backend: Arc<dyn ComputerBackend>,
    policy: RwLock<Arc<ComputerAppPolicy>>,
    observed_app: StdMutex<Option<(u64, String)>>,
    perm_flags: StdMutex<Vec<(String, Arc<AtomicBool>)>>,
}

impl ComputerSession {
    pub fn new(backend: Arc<dyn ComputerBackend>) -> Arc<Self> {
        Self::with_policy(
            backend,
            ComputerAppPolicy::from_config(&ComputerConfig::default()),
        )
    }

    pub fn with_policy(
        backend: Arc<dyn ComputerBackend>,
        policy: Arc<ComputerAppPolicy>,
    ) -> Arc<Self> {
        Arc::new(Self {
            backend,
            policy: RwLock::new(policy),
            observed_app: StdMutex::new(None),
            perm_flags: StdMutex::new(Vec::new()),
        })
    }

    pub fn backend(&self) -> Arc<dyn ComputerBackend> {
        self.backend.clone()
    }

    pub fn policy(&self) -> Arc<ComputerAppPolicy> {
        self.policy.read().unwrap().clone()
    }

    pub fn set_policy(&self, policy: Arc<ComputerAppPolicy>) {
        *self.policy.write().unwrap() = policy;
    }

    pub fn record_app(&self, generation: u64, app: &str) {
        let mut observed = self.observed_app.lock().unwrap();
        if observed
            .as_ref()
            .is_none_or(|(current, _)| generation > *current)
        {
            *observed = Some((generation, app.to_owned()));
        }
    }

    pub fn app_for_generation(&self, generation: u64) -> Option<String> {
        self.observed_app
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(observed, _)| *observed == generation)
            .map(|(_, app)| app.clone())
    }

    pub fn register_perm_flag(&self, tool: &str, flag: Arc<AtomicBool>) {
        self.perm_flags
            .lock()
            .unwrap()
            .push((tool.to_string(), flag));
    }

    pub fn perm_flags(&self) -> Vec<(String, Arc<AtomicBool>)> {
        self.perm_flags.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::backend::mock::MockBackend;
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn backend_is_reachable_through_the_session() {
        let session = ComputerSession::new(Arc::new(MockBackend::default()));
        let state = session.backend().app_state(None).await.unwrap();
        assert_eq!(state.generation, 1);
    }

    #[test]
    fn perm_flags_round_trip() {
        let session = ComputerSession::new(Arc::new(MockBackend::default()));
        let flag = Arc::new(AtomicBool::new(true));
        session.register_perm_flag("computer_act", flag.clone());
        let flags = session.perm_flags();
        assert_eq!(flags[0].0, "computer_act");
        assert!(flags[0].1.load(Ordering::Relaxed));
    }

    #[test]
    fn live_policy_replaces_the_allowlist_without_rebuilding_the_session() {
        let policy = ComputerAppPolicy::from_config(&ComputerConfig::default());
        let session =
            ComputerSession::with_policy(Arc::new(MockBackend::default()), policy.clone());
        assert_eq!(policy.decision("Notes"), AppDecision::Ask);

        policy.replace(&ComputerConfig {
            allowed_apps: vec!["Notes".into()],
            any_app: Some(false),
            policy_revision: 1,
            ..Default::default()
        });
        assert_eq!(session.policy().decision("Notes"), AppDecision::Allowed);
        assert_eq!(session.policy().decision("Finder"), AppDecision::Denied);

        policy.replace(&ComputerConfig {
            any_app: Some(true),
            policy_revision: 2,
            ..Default::default()
        });
        assert_eq!(session.policy().decision("Notes"), AppDecision::Ask);
    }

    #[test]
    fn only_the_latest_observed_generation_resolves_to_an_app() {
        let session = ComputerSession::new(Arc::new(MockBackend::default()));
        session.record_app(7, "Notes");
        assert_eq!(session.app_for_generation(7).as_deref(), Some("Notes"));
        session.record_app(8, "Finder");
        session.record_app(7, "Notes");
        assert_eq!(session.app_for_generation(7), None);
        assert_eq!(session.app_for_generation(8).as_deref(), Some("Finder"));
    }

    #[test]
    fn policy_refreshes_from_another_process_config_write() {
        let config_dir = tempfile::tempdir().unwrap();
        let policy = ComputerAppPolicy::from_config(&ComputerConfig::default());
        policy.set_config_dir(config_dir.path());
        crate::config::ConfigManager::update_global_in(config_dir.path(), |config| {
            config.computer.allowed_apps = vec!["Notes".into()];
            config.computer.any_app = Some(false);
            config.computer.bump_policy_revision();
        })
        .unwrap();

        policy.refresh_from_config().unwrap();
        assert_eq!(policy.decision("Notes"), AppDecision::Allowed);
        assert_eq!(policy.decision("Finder"), AppDecision::Denied);
    }

    #[test]
    fn persisted_revision_invalidates_an_aba_policy_cycle() {
        let config_dir = tempfile::tempdir().unwrap();
        let policy = ComputerAppPolicy::from_config(&ComputerConfig::default());
        policy.set_config_dir(config_dir.path());
        let before = policy.version();

        crate::config::ConfigManager::update_global_in(config_dir.path(), |config| {
            config.computer.any_app = Some(false);
            config.computer.bump_policy_revision();
        })
        .unwrap();
        crate::config::ConfigManager::update_global_in(config_dir.path(), |config| {
            config.computer.any_app = Some(true);
            config.computer.bump_policy_revision();
        })
        .unwrap();

        policy.refresh_from_config().unwrap();
        assert_eq!(policy.decision("Notes"), AppDecision::Ask);
        assert!(policy.version() > before);
    }

    #[test]
    fn delayed_or_conflicting_policy_snapshots_cannot_roll_back_live_policy() {
        let config_dir = tempfile::tempdir().unwrap();
        let policy = ComputerAppPolicy::from_config(&ComputerConfig::default());
        policy.set_config_dir(config_dir.path());

        crate::config::ConfigManager::update_global_in(config_dir.path(), |config| {
            config.computer = ComputerConfig {
                allowed_apps: vec!["Notes".into()],
                any_app: Some(false),
                policy_revision: 2,
                ..Default::default()
            };
        })
        .unwrap();
        policy.refresh_from_config().unwrap();
        let current_version = policy.version();
        assert_eq!(policy.decision("Notes"), AppDecision::Allowed);
        assert_eq!(policy.decision("Finder"), AppDecision::Denied);

        // Simulate a delayed revision-1 disk snapshot arriving after revision 2.
        crate::config::ConfigManager::update_global_in(config_dir.path(), |config| {
            config.computer = ComputerConfig {
                allowed_apps: vec!["Finder".into()],
                any_app: Some(true),
                policy_revision: 1,
                ..Default::default()
            };
        })
        .unwrap();
        policy.refresh_from_config().unwrap();
        assert_eq!(policy.version(), current_version);
        assert_eq!(policy.decision("Notes"), AppDecision::Allowed);
        assert_eq!(policy.decision("Finder"), AppDecision::Denied);

        // A conflicting snapshot at the same revision is also rejected. This
        // keeps writers that forgot to bump the revision from widening access.
        crate::config::ConfigManager::update_global_in(config_dir.path(), |config| {
            config.computer = ComputerConfig {
                allowed_apps: vec!["Finder".into()],
                any_app: Some(false),
                policy_revision: 2,
                ..Default::default()
            };
        })
        .unwrap();
        policy.refresh_from_config().unwrap();
        assert_eq!(policy.version(), current_version);
        assert_eq!(policy.decision("Notes"), AppDecision::Allowed);
        assert_eq!(policy.decision("Finder"), AppDecision::Denied);
    }
}
