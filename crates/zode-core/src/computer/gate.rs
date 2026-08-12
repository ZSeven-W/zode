//! Computer-use-aware authorization for `computer_act`. The configured app
//! policy is evaluated before the per-call approval flag, so switching to an
//! exclusive allowlist cannot be bypassed by an older "allow always" grant.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use agent::error::AgentError;
use agent::tool::Tool;
use async_trait::async_trait;

use crate::approval::{Approval, ApprovalGate};
use crate::gated_tool::GateView;

use super::session::{AppDecision, ComputerSession};
use super::tools::{parse_generation, parse_target_opt};

#[derive(Debug)]
pub struct ComputerGateView {
    session: Arc<ComputerSession>,
}

#[async_trait]
impl GateView for ComputerGateView {
    async fn view(&self, input: &serde_json::Value) -> serde_json::Value {
        let mut shown = input.clone();
        if let Some(obj) = shown.as_object_mut() {
            let backend = self.session.backend();
            let generation = parse_generation(input).ok();
            if let Some(app) = generation.and_then(|value| self.session.app_for_generation(value)) {
                obj.insert("_app".into(), serde_json::json!(app));
            }
            if let Some(generation) = generation {
                // click/set_value use the bare prefix; drag uses "from_" —
                // show whichever resolves so the human sees what's about to
                // be acted on, preferring the primary target.
                let target =
                    parse_target_opt(input, "").or_else(|| parse_target_opt(input, "from_"));
                if let Some(target) = target {
                    if let Some(desc) = backend.describe_target(generation, &target).await {
                        obj.insert("_element".into(), serde_json::json!(desc));
                    }
                }
            }
        }
        shown
    }
}

/// Policy-aware wrapper for `computer_act`.
///
/// Configured apps execute without a per-call prompt. Unlisted apps use the
/// historical approval flow while `anyApp` is enabled, and fail closed when
/// it is disabled. Policy is checked again after an approval wait so a live
/// settings change takes effect before the backend action starts.
#[derive(Debug)]
pub struct ComputerPolicyGatedTool {
    inner: Arc<dyn Tool>,
    gate: Arc<dyn ApprovalGate>,
    session: Arc<ComputerSession>,
    view: Arc<ComputerGateView>,
    always: Arc<AtomicBool>,
    always_policy_version: AtomicU64,
    approve_lock: tokio::sync::Mutex<()>,
}

impl ComputerPolicyGatedTool {
    fn target_app(&self, input: &serde_json::Value) -> Result<String, AgentError> {
        let generation = parse_generation(input)?;
        self.session.app_for_generation(generation).ok_or_else(|| {
            AgentError::other(
                "computer_act requires the generation from the latest computer_read app_state",
            )
        })
    }

    fn denied(app: &str) -> AgentError {
        AgentError::other(format!(
            "computer_act denied: app {app:?} is not in the allowed-apps list"
        ))
    }

    pub fn always_flag(&self) -> Arc<AtomicBool> {
        self.always.clone()
    }

    fn policy_decision(&self, app: &str) -> Result<(AppDecision, u64), AgentError> {
        let policy = self.session.policy();
        policy.refresh_from_config().map_err(|error| {
            AgentError::other(format!(
                "computer_act denied: cannot refresh the application policy: {error}"
            ))
        })?;
        Ok(policy.decision_snapshot(app))
    }
}

#[async_trait]
impl Tool for ComputerPolicyGatedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn input_schema(&self) -> serde_json::Value {
        self.inner.input_schema()
    }

    fn safety_class(&self) -> agent::tool::SafetyClass {
        self.inner.safety_class()
    }

    async fn call(
        &self,
        ctx: &agent::tool::ToolUseContext,
        input: serde_json::Value,
    ) -> Result<serde_json::Value, AgentError> {
        let app = self.target_app(&input)?;
        match self.policy_decision(&app)?.0 {
            AppDecision::Allowed => return self.inner.call(ctx, input).await,
            AppDecision::Denied => return Err(Self::denied(&app)),
            AppDecision::Ask => {}
        }

        let _guard = self.approve_lock.lock().await;
        let (decision, policy_version) = self.policy_decision(&app)?;
        match decision {
            AppDecision::Allowed => return self.inner.call(ctx, input).await,
            AppDecision::Denied => return Err(Self::denied(&app)),
            AppDecision::Ask => {}
        }
        let reuse_always = self.always.load(Ordering::Acquire)
            && self.always_policy_version.load(Ordering::Acquire) == policy_version;
        if !reuse_always {
            self.always.store(false, Ordering::Release);
            let shown = self.view.view(&input).await;
            match self.gate.approve(self.inner.name(), &shown).await {
                Approval::AllowOnce => {}
                Approval::AllowAlways => {
                    self.always_policy_version
                        .store(policy_version, Ordering::Release);
                    self.always.store(true, Ordering::Release);
                }
                Approval::Deny => {
                    return Err(AgentError::other(format!(
                        "Tool '{}' denied by user",
                        self.inner.name()
                    )))
                }
            }
        }

        let (final_decision, final_version) = self.policy_decision(&app)?;
        match final_decision {
            AppDecision::Denied => Err(Self::denied(&app)),
            AppDecision::Allowed => self.inner.call(ctx, input).await,
            AppDecision::Ask if final_version == policy_version => self.inner.call(ctx, input).await,
            AppDecision::Ask => Err(AgentError::other(
                "computer_act denied: application policy changed while approval was pending; retry the action",
            )),
        }
    }
}

/// Wrap `inner` in a policy-aware gate whose prompt is enriched with the
/// generation-bound app/element, then register the session-wide grant flag.
pub fn computer_gated(
    inner: Arc<dyn Tool>,
    gate: Arc<dyn ApprovalGate>,
    session: Arc<ComputerSession>,
) -> Arc<ComputerPolicyGatedTool> {
    let name = inner.name().to_string();
    let view = Arc::new(ComputerGateView {
        session: session.clone(),
    });
    let gated = Arc::new(ComputerPolicyGatedTool {
        inner,
        gate,
        session: session.clone(),
        view,
        always: Arc::new(AtomicBool::new(false)),
        always_policy_version: AtomicU64::new(0),
        approve_lock: tokio::sync::Mutex::new(()),
    });
    session.register_perm_flag(&name, gated.always_flag());
    gated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::{Approval, ApprovalGate};
    use crate::computer::backend::mock::MockBackend;
    use crate::computer::backend::ComputerBackend;
    use crate::config::ComputerConfig;
    use serde_json::json;

    #[derive(Debug)]
    struct CapturingGate {
        seen: std::sync::Mutex<Vec<serde_json::Value>>,
        answer: Approval,
    }
    #[async_trait::async_trait]
    impl ApprovalGate for CapturingGate {
        async fn approve(&self, _tool: &str, input: &serde_json::Value) -> Approval {
            self.seen.lock().unwrap().push(input.clone());
            self.answer
        }
    }

    #[derive(Debug)]
    struct EchoInput;
    #[async_trait::async_trait]
    impl agent::tool::Tool for EchoInput {
        fn name(&self) -> &str {
            "computer_act"
        }
        fn description(&self) -> &str {
            "t"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({"type": "object"})
        }
        fn safety_class(&self) -> agent::tool::SafetyClass {
            agent::tool::SafetyClass::Mutating
        }
        async fn call(
            &self,
            _ctx: &agent::tool::ToolUseContext,
            input: serde_json::Value,
        ) -> Result<serde_json::Value, agent::error::AgentError> {
            Ok(input)
        }
    }

    async fn session(config: ComputerConfig) -> Arc<ComputerSession> {
        let backend = Arc::new(MockBackend::default());
        let session = ComputerSession::with_policy(
            backend.clone(),
            super::super::session::ComputerAppPolicy::from_config(&config),
        );
        let state = backend.app_state(None).await.unwrap();
        session.record_app(state.generation, &state.app);
        session
    }

    fn call_input() -> serde_json::Value {
        json!({"action": "click", "element": 1, "generation": 1})
    }

    #[tokio::test]
    async fn gate_sees_app_and_element_inner_does_not() {
        let gate = Arc::new(CapturingGate {
            seen: Default::default(),
            answer: Approval::AllowOnce,
        });
        let s = session(ComputerConfig::default()).await;
        let t = computer_gated(Arc::new(EchoInput), gate.clone(), s);
        let ctx = agent::tool::ToolUseContext::new(std::env::temp_dir());
        let input = call_input();
        let out = t.call(&ctx, input.clone()).await.unwrap();
        assert_eq!(out, input); // untouched
        let seen = gate.seen.lock().unwrap();
        assert_eq!(seen[0]["_app"], "TestApp");
        assert_eq!(seen[0]["_element"], "role=AXButton label=\"OK\"");
    }

    #[tokio::test]
    async fn always_allow_skips_second_prompt_and_registers_flag() {
        let gate = Arc::new(CapturingGate {
            seen: Default::default(),
            answer: Approval::AllowAlways,
        });
        let s = session(ComputerConfig::default()).await;
        let t = computer_gated(Arc::new(EchoInput), gate.clone(), s.clone());
        let ctx = agent::tool::ToolUseContext::new(std::env::temp_dir());
        t.call(&ctx, call_input()).await.unwrap();
        t.call(&ctx, call_input()).await.unwrap();
        assert_eq!(gate.seen.lock().unwrap().len(), 1);
        let flags = s.perm_flags();
        assert_eq!(flags[0].0, "computer_act");
        assert!(flags[0].1.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn deny_is_an_error() {
        let gate = Arc::new(CapturingGate {
            seen: Default::default(),
            answer: Approval::Deny,
        });
        let t = computer_gated(
            Arc::new(EchoInput),
            gate,
            session(ComputerConfig::default()).await,
        );
        let ctx = agent::tool::ToolUseContext::new(std::env::temp_dir());
        let err = t.call(&ctx, call_input()).await.unwrap_err();
        assert!(err.to_string().contains("denied"));
    }

    #[tokio::test]
    async fn configured_app_bypasses_the_per_call_prompt() {
        let gate = Arc::new(CapturingGate {
            seen: Default::default(),
            answer: Approval::Deny,
        });
        let config = ComputerConfig {
            allowed_apps: vec!["TestApp".into()],
            ..Default::default()
        };
        let t = computer_gated(Arc::new(EchoInput), gate.clone(), session(config).await);
        let ctx = agent::tool::ToolUseContext::new(std::env::temp_dir());

        assert_eq!(t.call(&ctx, call_input()).await.unwrap(), call_input());
        assert!(gate.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn exclusive_policy_denies_before_the_prompt() {
        let gate = Arc::new(CapturingGate {
            seen: Default::default(),
            answer: Approval::AllowAlways,
        });
        let config = ComputerConfig {
            any_app: Some(false),
            ..Default::default()
        };
        let t = computer_gated(Arc::new(EchoInput), gate.clone(), session(config).await);
        let ctx = agent::tool::ToolUseContext::new(std::env::temp_dir());

        let error = t.call(&ctx, call_input()).await.unwrap_err();
        assert!(error.to_string().contains("allowed-apps"));
        assert!(gate.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn live_exclusive_policy_overrides_an_older_allow_always() {
        let gate = Arc::new(CapturingGate {
            seen: Default::default(),
            answer: Approval::AllowAlways,
        });
        let session = session(ComputerConfig::default()).await;
        let t = computer_gated(Arc::new(EchoInput), gate.clone(), session.clone());
        let ctx = agent::tool::ToolUseContext::new(std::env::temp_dir());
        t.call(&ctx, call_input()).await.unwrap();

        session.policy().replace(&ComputerConfig {
            any_app: Some(false),
            policy_revision: 1,
            ..Default::default()
        });

        let error = t.call(&ctx, call_input()).await.unwrap_err();
        assert!(error.to_string().contains("allowed-apps"));
        assert_eq!(gate.seen.lock().unwrap().len(), 1);

        session.policy().replace(&ComputerConfig {
            any_app: Some(true),
            policy_revision: 2,
            ..Default::default()
        });
        t.call(&ctx, call_input()).await.unwrap();
        assert_eq!(gate.seen.lock().unwrap().len(), 2);
    }

    #[derive(Debug, Default)]
    struct BlockingGate {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl ApprovalGate for BlockingGate {
        async fn approve(&self, _tool: &str, _input: &serde_json::Value) -> Approval {
            self.entered.notify_one();
            self.release.notified().await;
            Approval::AllowOnce
        }
    }

    #[tokio::test]
    async fn policy_change_while_approval_waits_is_rechecked_before_action() {
        let gate = Arc::new(BlockingGate::default());
        let session = session(ComputerConfig::default()).await;
        let tool = computer_gated(Arc::new(EchoInput), gate.clone(), session.clone());
        let ctx = agent::tool::ToolUseContext::new(std::env::temp_dir());
        let pending = tokio::spawn(async move { tool.call(&ctx, call_input()).await });

        tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("approval gate should be reached");
        session.policy().replace(&ComputerConfig {
            any_app: Some(false),
            policy_revision: 1,
            ..Default::default()
        });
        gate.release.notify_one();

        let error = pending.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("allowed-apps"));
    }
}
