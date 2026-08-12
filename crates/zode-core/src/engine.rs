//! ZodeEngine — assembles the agent QueryLoop's shared state and drives
//! one turn at a time. `QueryLoop::run` consumes `self`, so each turn
//! rebuilds a loop from these Arcs (cheap — all fields are Arc).

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use agent::abort::AbortController;
use agent::compact::AutoCompactState;
use agent::file_cache::FileStateCache;
use agent::hook::HookRunner;
use agent::message::{ContentBlock, MessageStore};
use agent::permission::{PermissionManager, PermissionMode};
use agent::provider::Provider;
use agent::query::QueryLoop;
use agent::skills::SkillRegistry;
use agent::stream::EventStream;
use agent::tool::{SafetyClass, Tool, ToolRegistry, ToolUseContext};
use agent_tools_code::{
    register_default_with_todo, BashOutputTool, BashRunTool, BashSessionRegistry, BashTool,
    KillShellTool, TaskTool, TodoState, ToolSearchTool, WorkspacePolicy,
};
// QueryLoop's builder takes std::sync::Mutex (not tokio's). We never hold
// these guards across an await — callers snapshot (MessageStore: Clone)
// before async work.
use std::sync::Mutex;

use crate::approval::{
    gate_for_policy, ApprovalGate, ApprovalPolicy, ApprovalQueue, BypassGate, QueueGate,
};
use crate::bg_shells::{BackgroundShellTracker, BgShellHook};
use crate::browser::{
    BrowserActTool, BrowserEvalTool, BrowserReadTool, BrowserSession, BrowserTabsTool,
    BrowserTarget, BrowserToolDeps, BrowserUploadTool, ManagedFactory,
};
use crate::computer::{ComputerActTool, ComputerReadTool, ComputerSession, ComputerToolDeps};
use crate::config::ZodeConfig;
use crate::cost::CostState;
use crate::error::CoreError;
use crate::gated_tool::PermissionGatedTool;
use crate::history::{EditHistory, EditHistoryHook};
use crate::hooks_config::load_hook_handlers;
use crate::instructions::{
    build_system_prompt, discover_instructions, gather_env, gather_env_with_branch,
    openspec_detected, PromptFlags,
};
use crate::noema::ZodeNoema;
use crate::plugin::PluginManager;
use crate::provider::build_provider;
use crate::skills::{skills_dirs, skills_index, SkillTool};
use crate::task_factory::{
    resolve_subagent_max_iterations, ModelRuntimeState, ParentToolsCell, SubagentMode,
    ZodeTaskFactory, ZodeTaskModeFactory,
};
use crate::task_mode::{TaskModeRouter, TaskPreflightTool};

const EDIT_HISTORY_CAPACITY: usize = 50;

/// Appended to the system prompt in plan mode (read-only tools only).
const PLAN_MODE_PROMPT: &str = "\n\n# Plan mode\n\
You are in PLAN MODE. Only read-only tools are available — you cannot edit \
files, run shell commands, commit, or spawn sub-agents. Research the codebase \
thoroughly, then present a concise, concrete, step-by-step plan for the work. \
Do NOT attempt to make changes; there are no tools to do so. When the plan is \
ready, present it and tell the user to review it and run /plan to leave plan \
mode and execute.";

// A coding agent routinely emits large tool inputs (whole-file writes, big
// diffs). At ~4 chars/token, the old 8192 cap truncated a single FileWrite
// mid-JSON and failed the turn ("tool_use input JSON parse error … EOF").
// 16384 roughly doubles the headroom while staying within the output cap of
// current models (it is exactly GPT-4o's max; Claude 4.x / deepseek-v4 allow
// more). Models with a LOWER output cap (legacy Claude 3/3.5 at 4k–8k) will
// 400 on this — pin a smaller `max_output_tokens` in config for those; a turn
// that still hits the cap mid-tool-call now reports an actionable message.
const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 16_384;
const DEFAULT_MODEL_MAX_TOKENS: u32 = 200_000;
const FILE_CACHE_ENTRIES: usize = 1024;
/// Default occupancy percent (prompt alone vs the window — the badge value)
/// at which the between-turn auto-compaction fires. Overridable via
/// `compact.autoCompactPercent`. 85 tracks the runtime's own ~83.5%
/// threshold on a 200k window; the old combined `prompt + completion ≥ 98%`
/// formula let small-completion models coast to 95%+ before compacting.
const PRE_TURN_COMPACT_PERCENT: u64 = 85;
/// Fixed validation-safety percent: the provider validates
/// `prompt + max_tokens`, so a huge completion budget (384k on a ~1M window)
/// can 400 the request long before the prompt itself is full. This guard is
/// not user-tunable — it exists to keep requests valid, not to shape UX.
const PRE_TURN_SAFETY_PERCENT: u64 = 98;

/// Process-cached models.dev catalog (parsed once) used to look up a model's
/// published context window when the config doesn't pin one.
fn cached_catalog() -> &'static crate::Catalog {
    static CATALOG: std::sync::OnceLock<crate::Catalog> = std::sync::OnceLock::new();
    CATALOG.get_or_init(crate::Catalog::load_blocking)
}

/// Resolve the effective context window: an explicit per-provider field wins,
/// then the top-level config value, then the model's published window from the
/// models.dev `catalog` (so different models get their real, differing max
/// context), and finally the conservative default. `provider_id` scopes the
/// catalog lookup to the active provider so a model id shared across providers
/// (different windows) resolves the right one.
fn resolve_context_window(
    p: &crate::config::ProviderConfig,
    top: Option<u32>,
    provider_id: Option<&str>,
    catalog: &crate::Catalog,
) -> u32 {
    p.context_window
        .or(top)
        .or_else(|| {
            p.model
                .as_deref()
                .and_then(|m| catalog.context_for_model_scoped(provider_id, m))
        })
        .unwrap_or(DEFAULT_MODEL_MAX_TOKENS)
}

/// Resolve the effective max output tokens, AUTOMATICALLY where possible so the
/// user rarely needs to pin it. Order: an explicit per-provider / top-level
/// value wins, then the model's published cap from the models.dev `catalog`,
/// then a conservative default — and the result is clamped to strictly below
/// the context window.
///
/// The explicit value is honored ONLY if it is physically sane: output tokens
/// are part of the context window, so a value `>= context_window` (almost always
/// a copy of `contextWindow`) is a mistake and is ignored, falling through to
/// auto-resolution. That turns the common "maxOutputTokens == contextWindow"
/// misconfig from a hard API error (e.g. xfyun 10163) into a working default.
fn resolve_max_output(
    p: &crate::config::ProviderConfig,
    top: Option<u32>,
    provider_id: Option<&str>,
    catalog: &crate::Catalog,
    context_window: u32,
) -> u32 {
    let sane = |n: u32| n > 0 && (context_window == 0 || n < context_window);
    let explicit = p.max_output_tokens.or(top);
    // Surface why a deliberately-set value is being ignored (vs silently
    // overriding it) — the usual cause is copying `contextWindow`.
    if let Some(n) = explicit {
        if !sane(n) {
            // Fires for both `n == 0` and `n >= context_window` (output tokens
            // are part of the window — the usual cause is copying contextWindow).
            tracing::warn!(
                "ignoring invalid maxOutputTokens={n} (context window {context_window}); \
                 it must be a positive value below the context window — \
                 auto-resolving the cap instead"
            );
        }
    }
    let resolved = explicit
        .filter(|&n| sane(n))
        .or_else(|| {
            p.model
                .as_deref()
                .and_then(|m| catalog.max_output_for_model_scoped(provider_id, m))
                .filter(|&n| sane(n))
        })
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    // Never request output >= the context window. A window of 0/1 is degenerate
    // (no real model has one) — skip the clamp so we don't return 0, which every
    // provider rejects as `max_tokens=0`.
    if context_window <= 1 {
        resolved
    } else {
        resolved.min(context_window - 1)
    }
}

/// Fill provider capabilities that the user did not explicitly configure from
/// models.dev metadata for the active model. Explicit `supportsImages` always
/// wins; catalog inference is only the safe default for otherwise-unannotated
/// OpenAI-compatible providers, whose runtime default is intentionally false.
fn resolve_provider_capabilities(
    provider: &crate::config::ProviderConfig,
    provider_id: Option<&str>,
    catalog: &crate::Catalog,
) -> crate::config::ProviderConfig {
    let mut resolved = provider.clone();
    if resolved.supports_images.is_none() {
        resolved.supports_images = resolved
            .model
            .as_deref()
            .and_then(|model| catalog.supports_images_for_model_scoped(provider_id, model));
    }
    resolved
}

fn effective_provider_supports_images(
    provider: &crate::config::ProviderConfig,
    provider_id: Option<&str>,
    catalog: &crate::Catalog,
) -> bool {
    let resolved = resolve_provider_capabilities(provider, provider_id, catalog);
    build_provider(&resolved)
        .map(|provider| provider.capabilities().supports_images)
        .unwrap_or(false)
}

/// Map the `/effort` setting onto real provider reasoning knobs. Prose in the
/// system prompt stays as fallback for providers with no knob.
pub(crate) fn map_effort(
    effort: Option<&str>,
    supports_thinking: bool,
    reasoning_opt_in: bool,
) -> (Option<agent::provider::ThinkingConfig>, Option<String>) {
    let norm = effort.map(str::trim).map(str::to_ascii_lowercase);
    // Precedence: a native thinking budget (Anthropic) wins for "high" and
    // "medium" — the effort string rides along too, so the vendor
    // adaptive-thinking path can emit output_config.effort for models that
    // require adaptive thinking. An explicit "medium" used to map to NO
    // thinking at all on Anthropic (only "high" got a budget), leaving a
    // whole tier of the ladder dead; it now gets a half budget. "low" stays
    // thinking-free on purpose — that tier is the fast path. Otherwise the
    // opt-in OpenAI-style effort string is forwarded verbatim.
    match norm.as_deref() {
        Some("high") if supports_thinking => (
            Some(agent::provider::ThinkingConfig::new(8192)),
            Some("high".to_string()),
        ),
        Some("medium") if supports_thinking => (
            Some(agent::provider::ThinkingConfig::new(4096)),
            Some("medium".to_string()),
        ),
        Some(e @ ("low" | "medium" | "high")) if reasoning_opt_in => (None, Some(e.to_string())),
        _ => (None, None),
    }
}

/// Whether the next turn must be preceded by a compaction. Two triggers:
///
/// - **Occupancy** (`percent`, the `compact.autoCompactPercent` knob): the
///   prompt alone has filled that share of the window. This is the trigger
///   users experience, so it keys off the badge value directly.
/// - **Validation safety** (fixed [`PRE_TURN_SAFETY_PERCENT`]): the prompt
///   plus the FULL configured completion budget is nearly at the window, so
///   the next request risks failing provider `prompt + max_tokens`
///   validation even though the prompt alone still looks roomy.
fn pre_turn_compact_needed(
    input_tokens: u32,
    context_window: u32,
    max_output_tokens: u32,
    percent: u64,
) -> bool {
    if context_window == 0 {
        return false;
    }
    let occupancy_threshold = ((context_window as u64) * percent / 100) as u32;
    if input_tokens >= occupancy_threshold {
        return true;
    }
    let safety_threshold = ((context_window as u64) * PRE_TURN_SAFETY_PERCENT / 100) as u32;
    let output_budget = if context_window <= 1 {
        max_output_tokens
    } else {
        max_output_tokens.min(context_window - 1)
    };
    input_tokens.saturating_add(output_budget) >= safety_threshold
}

/// Resolve the agent loop's runaway backstop. The loop already stops the moment
/// the model returns a turn with no tool calls, so this only guards against a
/// model that never converges. Absent or `0` → effectively unbounded
/// (`usize::MAX`); a positive value imposes that finite cap.
fn resolve_max_iterations(top: Option<u32>) -> usize {
    match top {
        Some(n) if n > 0 => n as usize,
        _ => usize::MAX,
    }
}

/// Transient-API-error retry count. Absent → 10; `0` disables retries.
fn resolve_max_api_retries(cfg: Option<u32>) -> u32 {
    cfg.unwrap_or(10)
}
const FILE_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// Lite-profile accommodations (see `crate::config::ModelProfile`). Weak
/// models' instruction-following and tool selection decay with context
/// length far faster than frontier models' — the bundle keeps their working
/// context short and their choice surface small.
///
/// Effective context cap: degradation is length-driven, so capability is
/// worth more than window. Compaction thresholds all derive from this.
const LITE_CONTEXT_CAP: u32 = 96_000;
/// Output cap: less room for runaway thinking / degenerate repetition.
const LITE_MAX_OUTPUT: u32 = 8_192;
/// Occupancy percent for the pre-turn compact check (standard: 85).
const LITE_PRE_TURN_COMPACT_PERCENT: u64 = 70;
/// Re-anchor cadence: every N turns the per-turn reminder replays the todo
/// list so the model doesn't lose the plot mid-task.
const LITE_REANCHOR_EVERY: u32 = 5;
/// The tool surface that stays VISIBLE under lite; everything else is
/// reachable through ToolSearch. Names absent from a given assembly (plan
/// mode, disabled groups) simply don't match.
const LITE_VISIBLE_TOOLS: &[&str] = &[
    "FileRead",
    "FileWrite",
    "FileEdit",
    "Grep",
    "Glob",
    "Bash",
    "BashOutput",
    "KillShell",
    "TodoWrite",
    "Task",
    "Skill",
    "AskUserQuestion",
    "RunCheck",
    "GoalComplete",
    "MemoryImport",
];

/// The tool surface that stays VISIBLE under the OPT-IN standard-profile
/// narrowing (`tools.deferNonCore`): the lite core plus the everyday tools a
/// capable model reaches for constantly. Dozens of schemas per request
/// degrade tool selection for strong models too — this keeps ~20 visible and
/// the long tail (browser/desktop/op/team/LSP/…) reachable via ToolSearch.
const STANDARD_VISIBLE_TOOLS: &[&str] = &[
    "FileRead",
    "FileWrite",
    "FileEdit",
    "MultiEdit",
    "ListDir",
    "Grep",
    "Glob",
    "Bash",
    "BashRun",
    "BashOutput",
    "KillShell",
    "TodoWrite",
    "Task",
    "Skill",
    "AskUserQuestion",
    "RunCheck",
    "GoalComplete",
    "MemoryImport",
    "WebFetch",
    "WebSearch",
    "NotebookEdit",
];

/// Test-only re-export so `fs_escalate`'s end-to-end test can build the very
/// same confined / unconfined policies the engine assembles.
#[cfg(test)]
pub(crate) fn build_workspace_policy_for_test(
    cwd: &std::path::Path,
    sandbox: &Option<crate::sandbox::SandboxConfig>,
) -> Result<WorkspacePolicy, CoreError> {
    build_workspace_policy(cwd, sandbox)
}

/// Build the file-tool [`WorkspacePolicy`] from the active sandbox so file
/// writes obey the SAME policy as shell commands (Codex-style — the sandbox
/// governs all writes):
/// - **off** (no sandbox) → writes allowed anywhere (still gated by approval);
/// - **read-only** → every file write denied (reads stay allowed);
/// - **workspace-write** → writes confined to cwd + the extra writable roots.
fn build_workspace_policy(
    cwd: &std::path::Path,
    sandbox: &Option<crate::sandbox::SandboxConfig>,
) -> Result<WorkspacePolicy, CoreError> {
    let err = |e| CoreError::Other(format!("workspace policy: {e}"));
    let mut p = WorkspacePolicy::new(cwd).map_err(err)?;
    match sandbox {
        // Sandbox off: every absolute path is under "/", so writes are
        // unconfined (relative paths still resolve against cwd).
        None => p = p.with_allowed_root("/").map_err(err)?,
        // Read-only: no writable root → every write fails the inside-check.
        Some(sb) if sb.mode() == crate::sandbox::SandboxMode::ReadOnly => {
            p.allowed_roots.clear();
        }
        // Workspace-write: cwd (already a root) plus the configured roots, with
        // `.git` / `.zode` carved back out read-only — the policy-layer twin of
        // the shell sandbox's protected paths, so file tools can't rewrite git
        // history or edit `.zode/state.json` to self-escalate either.
        Some(sb) => {
            for root in sb.writable_roots() {
                p = p.with_allowed_root(root).map_err(err)?;
            }
            for denied in sb.protected_paths() {
                p = p.with_denied_subpath(denied);
            }
        }
    }
    // When an OS sandbox is active, route the file tools' mutating syscalls
    // through it too (Codex parity): the kernel — not just this in-process
    // policy check — enforces the write boundary. Off → keep the direct sink.
    if let Some(sb) = sandbox {
        // Strict-read: also hide credential dirs from the in-process FILE-READ
        // tools (the OS sandbox only covers shell commands, so without this the
        // agent could `Read` ~/.ssh directly). resolve_read rejects these.
        if sb.restrict_reads() {
            for dir in crate::sandbox::read_denied_dirs() {
                p = p.with_read_denied_subpath(dir);
            }
        }
        p = p.with_fs_sink(std::sync::Arc::new(crate::sandbox::SandboxedFsSink::new(
            sb.clone(),
        )));
    }
    Ok(p)
}

/// System-prompt section declaring the current sandbox / write policy, so the
/// agent knows what it may do and retries when the policy is relaxed.
fn sandbox_prompt_note(sandbox: &Option<crate::sandbox::SandboxConfig>) -> String {
    use crate::sandbox::SandboxMode;
    match sandbox {
        None => "\n\n# Sandbox\nThe OS sandbox is OFF. Shell commands and file \
            writes are UNCONFINED — you may read, write, and execute ANYWHERE on \
            the filesystem (e.g. /tmp) and use the network, subject only to \
            per-tool approval. If an earlier action failed because of the \
            sandbox, RETRY it now — it will succeed."
            .to_string(),
        Some(sb) => {
            let mode = match sb.mode() {
                SandboxMode::ReadOnly => {
                    "READ-ONLY — file writes are denied everywhere (reads are fine)".to_string()
                }
                SandboxMode::WorkspaceWrite => format!(
                    "workspace-write — file writes are confined to {}",
                    sb.write_scope_summary()
                ),
            };
            let net = if sb.is_windows_tier_one() {
                if sb.is_windows_tier_two() {
                    "Network is DENIED by AppContainer capability omission (Tier 2), including loopback."
                } else {
                    "network unenforced (Windows Tier 1)"
                }
            } else if sb.allow_network() {
                "Network is allowed."
            } else {
                "Outbound network is DENIED."
            };
            let reads = if sb.restrict_reads() {
                " Strict-read is ON: credential dirs (~/.ssh, ~/.aws, the zode config, …) are hidden from reads (both shell commands and the file tools)."
            } else {
                ""
            };
            format!(
                "\n\n# Sandbox\nShell commands and file writes run in an OS sandbox: {mode}. {net}{reads} \
                 When the sandbox blocks a file write, zode asks the user whether to perform it outside \
                 the workspace and completes it on consent — so do NOT retry the same write, and do NOT \
                 route around it with a shell command. For a shell command that genuinely needs the \
                 network or an outside write, set `sandbox_permissions: \"require_escalated\"` with a \
                 short `justification`; the user is asked to authorize that escape before it runs. \
                 A refusal means the user declined: report it, do not look for another way around. \
                 The user can also relax the sandbox with `/sandbox` (off / workspace-write / network on)."
            )
        }
    }
}

/// Long-lived, session-scoped shared state carried across an engine
/// reassembly so a model/provider/plugin/sandbox hot-swap doesn't reset it.
/// Every field is `None` on a fresh build (assemble makes new instances);
/// reassembly fills them from the outgoing engine. See
/// [`ZodeEngine::assemble_with_carry`].
#[derive(Clone, Default)]
pub struct CarryState {
    pub cost: Option<Arc<CostState>>,
    pub history: Option<Arc<tokio::sync::Mutex<crate::history::EditHistory>>>,
    pub bash_sessions: Option<BashSessionRegistry>,
    pub todo_state: Option<TodoState>,
    pub compact_state: Option<Arc<Mutex<AutoCompactState>>>,
    /// Display-only originals of compaction-tombstoned messages — carried so
    /// a mid-session rebuild doesn't blank the restored history view.
    pub compacted_overlay: Option<Arc<Mutex<MessageStore>>>,
    /// Unconsumed prefix-rewrite latch — carried so a compaction right
    /// before a hot-swap still forces the next save to a full rewrite.
    pub prefix_dirty: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Unconsumed post-compact restore latch — carried so a compaction
    /// followed by `/model`/`/yolo`/… before the next turn still injects
    /// the ledger/recall/files restoration that compaction triggered.
    pub restore_pending: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Undisplayed restore note (same rebuild-survival rationale).
    pub last_restore_note: Option<Arc<std::sync::Mutex<Option<String>>>>,
    pub subagents: Option<crate::subagents::SubAgentRegistry>,
    /// External-agent trust grants (fingerprints). Session-scoped by design:
    /// carried across engine rebuilds, never persisted to disk.
    pub external_grants: Option<Arc<crate::external_agents::GrantStore>>,
    /// Per-tab agent team. Carried so hired teammates survive a hot rebuild.
    pub team: Option<Arc<crate::team::TeamManager>>,
    pub file_cache: Option<Arc<FileStateCache>>,
    pub bg_shells_meta: Option<BackgroundShellTracker>,
    pub recent_files: Option<crate::compact_memory::RecentFiles>,
    pub verification: Option<crate::verification::VerificationState>,
    pub tool_trace: Option<crate::tool_trace::ToolTrace>,
    pub reminders: Option<crate::reminders::ReminderTracker>,
    /// Session working-state ledger — survives rebuilds so the post-compact
    /// restore keeps its full-session view.
    pub ledger: Option<crate::session_ledger::SessionLedger>,
    pub checkpoints: Option<crate::sessions::checkpoint::CheckpointTracker>,
    /// The git branch baked into the session's system prompt at its start
    /// (inner `None` = not a repo). Reused verbatim by a reassembly so the
    /// prompt prefix stays byte-stable; `None` (not carried) = detect fresh.
    pub session_git_branch: Option<Option<String>>,
    /// Computer-use session, carried across reassembly (see `ZodeEngine::computer`).
    pub computer: Option<Arc<ComputerSession>>,
}

impl ZodeEngine {
    /// Snapshot this engine's long-lived shared state for carry-over into a
    /// reassembled engine (see [`CarryState`]).
    pub fn carry_state(&self) -> CarryState {
        CarryState {
            cost: Some(self.cost.clone()),
            history: Some(self.history.clone()),
            bash_sessions: Some(self.bash_sessions.clone()),
            todo_state: Some(self.todo_state.clone()),
            compact_state: Some(self.compact_state.clone()),
            compacted_overlay: Some(self.compacted_overlay.clone()),
            prefix_dirty: Some(self.prefix_dirty.clone()),
            restore_pending: Some(self.restore_pending.clone()),
            last_restore_note: Some(self.last_restore_note.clone()),
            subagents: Some(self.subagents.clone()),
            external_grants: Some(self.external_grants.clone()),
            team: self.team.clone(),
            file_cache: Some(self.file_cache.clone()),
            bg_shells_meta: Some(self.bg_shells_meta.clone()),
            recent_files: Some(self.recent_files.clone()),
            verification: Some(self.verification.clone()),
            tool_trace: Some(self.tool_trace.clone()),
            reminders: Some(self.reminders.clone()),
            ledger: Some(self.ledger.clone()),
            checkpoints: Some(self.checkpoints.clone()),
            session_git_branch: self.session_git_branch.clone(),
            computer: Some(self.computer.clone()),
        }
    }
}

fn cost_state_for_model(cfg: &ZodeConfig, model: String) -> Arc<CostState> {
    let mut catalog = agent::cost::ModelPriceCatalog::with_defaults();
    if let Some(prices) = cfg.provider.price_overrides() {
        catalog.insert(model.clone(), prices);
    }
    let currency_code = cfg.currency.as_deref().unwrap_or("USD");
    Arc::new(CostState::new_with(model, catalog, currency_code))
}

#[allow(clippy::too_many_arguments)]
fn render_runtime_system_prompt(
    cfg: &ZodeConfig,
    cwd: &std::path::Path,
    date: &str,
    sandbox: &Option<crate::sandbox::SandboxConfig>,
    plan_mode: bool,
    has_question_tool: bool,
    has_todo_tool: bool,
    has_run_check_tool: bool,
    has_skill_tool: bool,
    model: &str,
    skills: &SkillRegistry,
    agent_type_list: &[(String, String)],
    workflow_defs: &[crate::workflows::WorkflowDef],
    // Enabled LSP languages — advertised so the agent actually reaches for the
    // `lsp_*` tools instead of grepping.
    lsp_langs: &[String],
    // `Some(branch)` when the caller precomputed it off-thread; `None` →
    // detect inline (the synchronous hot-swap path).
    git_branch: Option<Option<String>>,
) -> String {
    let skills_idx = if has_skill_tool {
        skills_index(skills)
    } else {
        String::new()
    };
    let mut env = match git_branch {
        Some(b) => gather_env_with_branch(cwd, date, b),
        None => gather_env(cwd, date),
    };
    // Tell the agent which model it's running on (so "what model are you?"
    // is answerable). Stable across a session, so it doesn't hurt caching.
    env.model = model.to_string();
    let instructions = discover_instructions(cwd);
    let flags = PromptFlags {
        skill_discipline: cfg.skill_discipline(),
        openspec: cfg.openspec_awareness() && openspec_detected(cwd),
        // Nudge toward the AskUserQuestion tool only when it's actually present.
        ask_user_question: has_question_tool,
        todo: has_todo_tool,
        // Reflect actual tool availability, exactly like `has_todo_tool`.
        // `RunCheck` is Mutating and is filtered both by plan mode and by
        // read-only mode (`filter_read_only`) — deriving this from the final
        // gated registry keeps the prompt in sync in both cases instead of
        // hardcoding only the plan-mode gate.
        verify_tool: has_run_check_tool,
    };
    let mut system = build_system_prompt(&instructions, &skills_idx, &env, &flags);
    // Repository map: directory-level file counts so the model targets reads
    // and searches instead of cold-start grepping the whole tree (and
    // re-exploring after every compaction — the system prompt survives
    // compaction by construction).
    if cfg.repo_map() {
        if let Some(map) = crate::instructions::repo_map(cwd) {
            system.push_str(&map);
        }
    }
    // Declare the live sandbox / write policy so the agent knows whether it may
    // write outside cwd or reach the network.
    system.push_str(&sandbox_prompt_note(sandbox));
    system.push_str(&crate::instructions::lsp_prompt_note(lsp_langs));
    if plan_mode {
        system.push_str(PLAN_MODE_PROMPT);
    }
    // A persistent goal (`/goal`) keeps the agent focused on one objective AND
    // drives an autonomous multi-turn loop.
    if let Some(goal) = cfg.goal.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
        // `RunCheck` is Mutating and can be filtered out of the gated
        // registry (plan mode / read-only mode) — only tell the model to
        // rely on it when it's actually available, same signal as
        // `flags.verify_tool` above.
        let verify_clause = if has_run_check_tool {
            "Before claiming completion, \
             run the `RunCheck` tool with the exact verification command or \
             invariant that proves the work is done. When — and only when — the \
             goal is FULLY achieved and `RunCheck` has fresh passing evidence, \
             call the `GoalComplete` tool with a short summary to end the loop."
        } else {
            "Before claiming completion, verify the goal is achieved by the \
             means available to you. When — and only when — the goal is FULLY \
             achieved, call the `GoalComplete` tool with a short summary to \
             end the loop."
        };
        system.push_str(&format!(
            "\n\n# Current goal\nKeep this objective in focus for every turn; \
             if a request is ambiguous, resolve it toward the goal:\n{goal}\n\n\
             You are working AUTONOMOUSLY toward this goal across multiple turns. \
             Each turn, take the next concrete step (research, edit, run, verify) — \
             do not just describe what you would do; actually do it. The loop \
             continues automatically after every turn. {verify_clause} \
             Do not call `GoalComplete` prematurely, and do not stop early \
             otherwise; if work remains, keep going on the next turn."
        ));
    }
    // Effort level (`/effort`) tunes thoroughness vs. speed.
    match cfg
        .effort
        .as_deref()
        .map(|e| e.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("high") => system.push_str(
            "\n\n# Effort: high\nBe thorough — cover every part of the request, \
             verify carefully, and prefer completeness over brevity. Thoroughness \
             means covering what MATTERS, not re-reading what you already know or \
             running checks nobody asked for.",
        ),
        Some("low") => system.push_str(
            "\n\n# Effort: low\nBe fast and concise — minimal exploration, direct \
             answers, and skip non-essential detail.",
        ),
        _ => {} // medium / unset → balanced default, no directive.
    }
    // Autonomous orchestration directive: encourage task decomposition via
    // sub-agents and advertise the available types + the define_agent tool.
    if cfg.autonomous_orchestration.unwrap_or(true) {
        let types = agent_type_list
            .iter()
            .map(|(n, d)| format!("  - {n}: {d}"))
            .collect::<Vec<_>>()
            .join("\n");
        system.push_str(&format!(
            "\n\n# Autonomous orchestration\nDelegate to sub-agents (Task tool) only when \
             the work genuinely exceeds one context — several independent sub-tasks that \
             can run in parallel, or a sweep too large to hold in this conversation. A \
             task you can finish directly in a few steps is ALWAYS cheaper done here: \
             every sub-agent starts cold and re-reads what you already know. Available \
             sub-agent types:\n{types}\n\
             Only create a new type with define_agent when no existing type fits AND the \
             need will recur. Keep the main thread focused on planning and integrating \
             the results.",
        ));
        system.push_str(
            "\nIf the user asks to make a multi-step process repeatable (or you have \
             already run the same process more than once), capture it as a reusable JS \
             workflow with the define_workflow tool (an orchestration script using \
             agent()/parallel()/pipeline()), then execute it with the run_workflow \
             tool — zode runs the script deterministically; do not re-follow its \
             steps by hand. Do not create workflows for one-off tasks.",
        );
        if !workflow_defs.is_empty() {
            let wfs = workflow_defs
                .iter()
                .map(|w| format!("  - {}: {}", w.name, w.description))
                .collect::<Vec<_>>()
                .join("\n");
            system.push_str(&format!(
                "\nSaved workflows (execute via run_workflow):\n{wfs}"
            ));
        }
    }
    system
}

pub struct ZodeEngine {
    pub provider: Arc<dyn Provider>,
    pub tools: Arc<ToolRegistry>,
    pub permissions: Arc<PermissionManager>,
    pub hooks: Arc<HookRunner>,
    /// Durable per-turn file checkpoint coordinator. Surfaces activate it with
    /// their session/turn ids; the shared hook captures mutating tool inputs.
    pub checkpoints: crate::sessions::checkpoint::CheckpointTracker,
    pub store: Arc<Mutex<MessageStore>>,
    /// Display-only copies of messages a compaction tombstoned in `store`,
    /// keyed by their original uuids. Populated by [`Self::compact_sized`]
    /// and seeded from the on-disk compacted archive on resume; the UI merges
    /// it over tombstones (`sessions::overlay_compacted_originals`) so
    /// history stays readable. Never sent to the model.
    pub compacted_overlay: Arc<Mutex<MessageStore>>,
    pub file_cache: Arc<FileStateCache>,
    pub compact_state: Arc<Mutex<AutoCompactState>>,
    /// Mid-turn steering: the host sends user messages here while a turn is
    /// running; the QueryLoop drains them between round-trips and injects
    /// them as user turns. `sender` for the host, `receiver` (shared) handed
    /// to each turn's loop.
    steer_tx: futures::channel::mpsc::UnboundedSender<Vec<ContentBlock>>,
    steer_rx: Arc<std::sync::Mutex<futures::channel::mpsc::UnboundedReceiver<Vec<ContentBlock>>>>,
    pub model: String,
    pub system: Option<String>,
    /// The git branch baked into this engine's system prompt (inner `None` =
    /// not a repo). Carried across mid-session reassembles so a branch switch
    /// can't silently rewrite the provider-cached prompt prefix — drift is
    /// reported through the per-turn reminders instead.
    pub session_git_branch: Option<Option<String>>,
    pub cwd: PathBuf,
    pub max_output_tokens: u32,
    /// The model's context window in tokens, driving auto-compaction / context
    /// thresholds. Configurable so 1M-context models use their full window
    /// instead of compacting at the conservative 200K default. Lite-profile
    /// models are capped at [`LITE_CONTEXT_CAP`] — their capability decays
    /// with length faster than the window fills.
    pub model_max_tokens: u32,
    /// Occupancy percent for the pre-turn compact check (85 standard —
    /// overridable via `compact.autoCompactPercent` — 70 lite; see
    /// [`ModelProfile`](crate::config::ModelProfile)).
    pub pre_turn_compact_percent: u64,
    /// Lite: replay the todo list into the per-turn reminder every N turns.
    pub reanchor_every: Option<u32>,
    /// Lite: tighter tool-loop-guard thresholds in the QueryLoop.
    pub strict_loop_guard: bool,
    /// Whether this engine was assembled under the lite profile — lets the
    /// host detect "the model has since been LEARNED lite" and reassemble.
    pub lite_profile: bool,
    /// Runaway backstop on agent-loop iterations. The loop's real stop condition
    /// is "the model returned a turn with no tool calls" — this only guards
    /// against a model that never converges. Default is effectively unbounded;
    /// set `maxIterations` in config to impose a finite cap (useful for headless
    /// `-p` runs that can't be interrupted).
    pub max_iterations: usize,
    /// Transient-API-error retries (rate limit / 5xx / network) with exponential
    /// backoff before a turn fails. Default 10.
    pub max_api_retries: u32,
    /// Sampling temperature (None = provider default).
    pub temperature: Option<f32>,
    /// Anthropic-style extended-thinking budget, derived from `/effort` when
    /// the active provider declares `supports_thinking`. See [`map_effort`].
    pub thinking: Option<agent::provider::ThinkingConfig>,
    /// OpenAI-style `reasoning_effort` string ("low" | "high"), derived from
    /// `/effort` when the provider config opts in via `reasoning: true`. See
    /// [`map_effort`].
    pub reasoning_effort: Option<String>,
    /// Whether to request provider prompt caching (default on).
    pub prompt_cache: bool,
    /// Native Noema long-term memory adapter. Disabled adapters are cheap no-ops.
    pub noema: ZodeNoema,
    /// Resolved knobs for the post-turn LLM extraction pass (on by default;
    /// disable via `noema.autoExtract`).
    pub extract_config: crate::noema_extract::ExtractConfig,
    /// Resolved compaction-ladder / restoration knobs (`compact` config key).
    pub compact_settings: crate::config::CompactSettings,
    /// Durable sink for compaction analysis bullets. `None` when the sink
    /// or noema itself is disabled.
    pub session_store: Option<Arc<crate::compact_memory::NoemaSessionStore>>,
    /// Most-recently-touched files, fed by the compact-tracker hook.
    pub recent_files: crate::compact_memory::RecentFiles,
    /// Latched by the tracker hook when a compaction replaced messages;
    /// consumed (swap-false) at the start of the next turn.
    restore_pending: Arc<std::sync::atomic::AtomicBool>,
    /// Latched (by the same tracker hook, plus [`Self::compact_sized`]) when
    /// a compaction rewrote the store's PREFIX. Consumed by the durable-save
    /// layer ([`Self::take_prefix_dirty`]) to force a full transcript rewrite
    /// — an event-loss-proof twin of the TUI's `store_dirty` flag, so an
    /// interrupt that drops the compact notice can't lead persistence into
    /// appending onto a rewritten prefix (index-shifted duplicates would
    /// brick the transcript on load).
    prefix_dirty: Arc<std::sync::atomic::AtomicBool>,
    /// UI note produced by the last restoration, consumed by the front-end
    /// via [`Self::take_restore_note`].
    last_restore_note: Arc<std::sync::Mutex<Option<String>>>,
    /// Shared provider/model snapshot used by tools that call an LLM internally.
    model_runtime: ModelRuntimeState,
    /// Background shell registry (Phase 03/07 inspect this).
    pub bash_sessions: BashSessionRegistry,
    /// Shared TodoWrite state handle (Phase 07 reads the list for the UI).
    pub todo_state: TodoState,
    /// Live registry of Task-spawned sub-agents, read by the TUI overlay.
    pub subagents: crate::subagents::SubAgentRegistry,
    /// External-agent trust grants (see [`CarryState::external_grants`]).
    pub external_grants: Arc<crate::external_agents::GrantStore>,
    /// Per-tab agent team manager (None when the team tool group is disabled).
    pub team: Option<Arc<crate::team::TeamManager>>,
    /// File-edit undo/redo history, fed by an EditHistoryHook on `hooks`.
    pub history: Arc<tokio::sync::Mutex<EditHistory>>,
    /// Host-side metadata for background shells (Phase 07 task panel).
    pub bg_shells_meta: BackgroundShellTracker,
    /// Loaded skills (the `/skills` command lists these).
    pub skills: Arc<SkillRegistry>,
    /// MCP lifecycle, if any servers were configured (`/mcp` reports state).
    pub mcp: Option<Arc<agent::mcp::Lifecycle>>,
    /// LSP manager, if any language server is enabled (`lsp_*` tools).
    pub lsp: Option<Arc<crate::lsp::LspManager>>,
    /// Token/cost tracking (fed Usage events by the consumer; `/cost`).
    pub cost: Arc<CostState>,
    /// Plugin enable/disable state (`/plugin`).
    pub plugins: PluginManager,
    /// All MCP server names discovered (incl. disabled), for the picker.
    pub all_mcp_servers: Vec<String>,
    /// All skills discovered (name, description; incl. disabled), for the picker.
    pub all_skill_meta: Vec<(String, String)>,
    /// Configured LSP language keys (for the picker).
    pub lsp_langs: Vec<String>,
    /// Spawnable sub-agent types (name, summary): user defs + built-ins.
    /// Surfaced by `/agents`.
    pub agent_types: Vec<(String, String)>,
    /// Agent types whose definition pins a `model:` in its frontmatter, and
    /// the model it pins. Every other type inherits [`Self::model`] — the
    /// same resolution `ZodeTaskFactory::build` performs when it spawns the
    /// child loop. Kept here so a host can disclose "which model is this
    /// sub-agent using" without re-reading the definition files.
    pub agent_model_overrides: std::collections::HashMap<String, String>,
    /// Saved workflows (name, description). Surfaced by `/workflows`.
    pub workflows: Vec<(String, String)>,
    /// User/plugin slash commands (`commands/<name>.md`) — dynamic commands
    /// whose body is submitted as a turn.
    pub user_commands: Vec<crate::user_commands::UserCommand>,
    /// OpenPencil control-surface config (for the `/op` TUI command).
    pub openpencil: crate::config::OpenPencilConfig,
    /// Built-in browser control session (shared by all `browser_*` tools and
    /// the `/browser` TUI panel). All tabs from the same `EngineTemplate`
    /// share one `Arc` — one browser process per zode run.
    pub browser: Arc<BrowserSession>,
    /// Desktop control session (`/desktop` command; `desktop_*` tools). Built
    /// per engine; carries the permission ladder, actor handle, and CDP slot.
    pub desktop: Arc<crate::desktop::session::DesktopSession>,
    /// Per-engine browser target pin baked into this engine's `browser_*`
    /// tools at assembly (extension task engines pin `Bridge`). `None` means
    /// the tools follow the session-wide `/browser target` selection.
    pub browser_target_override: Option<BrowserTarget>,
    /// Built-in computer-use control session (shared by both `computer_*`
    /// tools). Unlike `browser`, there is no cross-tab process to share —
    /// each engine gets its own backend handle, carried across reassembly
    /// via `CarryState` like `cost`/`history` (see `CarryState::computer`).
    pub computer: Arc<ComputerSession>,
    /// Shared completion signal for the autonomous goal loop. The registered
    /// `GoalComplete` tool flips this; the TUI polls it after each turn to
    /// decide whether to stop looping. Created fresh in `assemble` so a rebuilt
    /// engine and its tool always share the same `Arc`.
    goal_completed: Arc<AtomicBool>,
    /// Verification evidence produced by `RunCheck`; mutating tools make it
    /// stale and `GoalComplete` requires it to be fresh.
    pub verification: crate::verification::VerificationState,
    /// Durable JSONL trace file for full tool inputs/outputs, referenced by export.
    pub tool_trace: crate::tool_trace::ToolTrace,
    /// Session working-state ledger (L2 memory): user requests, command
    /// outcomes, and compaction analysis bullets, re-injected after every
    /// compaction so the summary's omissions don't erase working state.
    pub ledger: crate::session_ledger::SessionLedger,
    /// Per-turn system reminders: external file drift, todo staleness, and
    /// (via `check_branch_drift`) git branch drift.
    pub reminders: crate::reminders::ReminderTracker,
    /// Optional cap on autonomous goal-loop turns (`autoLoopMaxTurns`). `None`
    /// means unbounded — the loop runs until `GoalComplete` or user interrupt.
    auto_loop_max_turns: Option<u32>,
}

/// What a manual `/compact` run accomplished, for the UI to report.
#[derive(Debug, Clone, Copy)]
pub struct CompactOutcome {
    /// Estimated token total of the transcript BEFORE compaction.
    pub pre_tokens: u32,
    /// Estimated token total of (boundary + summary) AFTER compaction.
    pub post_tokens: u32,
    /// How many messages were folded into the summary.
    pub replaced: usize,
}

/// Context occupancy (percent of the model window) above which a
/// full-transcript summarize request is unsafe: the request carries the whole
/// transcript plus prompt and reserved output, so near/over the window it
/// gets a 400 context-overflow from the provider — the very condition
/// compaction is meant to fix, a deadlock. Above the line, compact the
/// EARLIEST HALF instead: the request carries roughly half the transcript and
/// the recent half survives verbatim (run compact again to halve further).
const FULL_COMPACT_SAFE_PERCENT: u64 = 60;

/// Tool NAMES whose tool-result payloads microcompaction must never clear.
/// `AskUserQuestion` returns the user's ACTUAL input as its payload —
/// clearing it makes the model believe it was never answered and re-ask
/// the same question forever (observed live in long sessions). The
/// exemption flows into the vendor `MicrocompactConfig` through the
/// QueryLoop builder.
pub(crate) const PROTECTED_MICROCOMPACT_TOOLS: &[&str] = &["AskUserQuestion"];

/// Pick the compaction direction for a transcript of `context_tokens` against
/// a `window`-token model. `window == 0` means "unknown" → Full (no basis to
/// restrict).
fn compact_direction(context_tokens: u32, window: u32) -> agent::compact::PartialCompactDirection {
    use agent::compact::PartialCompactDirection;
    if window != 0 && (context_tokens as u64 * 100 / window as u64) >= FULL_COMPACT_SAFE_PERCENT {
        PartialCompactDirection::EarliestHalf
    } else {
        PartialCompactDirection::Full
    }
}

impl ZodeEngine {
    /// Build all shared state. `gate` is `BypassGate` for `--yolo`,
    /// `StdinGate` for headless, `QueueGate` for the TUI — that is the ONLY
    /// place interactive approval is decided.
    ///
    /// The internal PermissionManager always runs in `Bypass` so that
    /// unresolved tools resolve to Allow and actually reach the gated-tool
    /// decorator. (Under `Default`, agent-rs's QueryLoop turns an unresolved
    /// `Ask` into a failed synthetic ToolResult *before* dispatch, so the
    /// gate would never run — master plan §4.6①.) Explicit cfg deny rules
    /// are still honored: agent evaluates deny rules before the Bypass-mode
    /// short-circuit.
    // Cohesive constructor: every arg is shared engine state assembled at
    // startup; splitting into a params struct would only obscure the wiring.
    #[allow(clippy::too_many_arguments)]
    pub async fn assemble(
        cfg: &ZodeConfig,
        cwd: PathBuf,
        gate: Arc<dyn ApprovalGate>,
        sandbox: Option<crate::sandbox::SandboxConfig>,
        date: &str,
        question_tool: Option<Arc<dyn Tool>>,
        op_consent: Option<Arc<dyn crate::openpencil::Consent>>,
        plan_mode: bool,
        browser: Option<Arc<BrowserSession>>,
    ) -> Result<Self, CoreError> {
        Self::assemble_with_carry(
            cfg,
            cwd,
            gate,
            sandbox,
            date,
            question_tool,
            op_consent,
            plan_mode,
            browser,
            CarryState::default(),
        )
        .await
    }

    /// Assemble an engine with a task-local tool allow/deny filter. This is
    /// applied before approval wrapping and before the Task factory receives
    /// its final registry, so sub-agents cannot recover tools denied to their
    /// parent.
    /// Assemble for a protocol host that supplies ephemeral MCP transports.
    /// These are merged in memory over local discovery and are never persisted.
    #[allow(clippy::too_many_arguments)]
    pub async fn assemble_with_tool_filter_and_mcp(
        cfg: &ZodeConfig,
        cwd: PathBuf,
        gate: Arc<dyn ApprovalGate>,
        sandbox: Option<crate::sandbox::SandboxConfig>,
        date: &str,
        question_tool: Option<Arc<dyn Tool>>,
        op_consent: Option<Arc<dyn crate::openpencil::Consent>>,
        plan_mode: bool,
        browser: Option<Arc<BrowserSession>>,
        tool_filter: Option<&crate::tool_filter::ToolFilter>,
        mcp_config: Option<agent::mcp::McpConfig>,
    ) -> Result<Self, CoreError> {
        Self::assemble_with_carry_and_access(
            cfg,
            cfg.active_provider_key(),
            cwd,
            gate,
            sandbox,
            date,
            question_tool,
            op_consent,
            plan_mode,
            false,
            browser,
            None,
            crate::computer::ComputerAppPolicy::from_config(&cfg.computer),
            CarryState::default(),
            tool_filter,
            mcp_config,
        )
        .await
    }

    /// Like [`assemble`] but reusing the caller-supplied long-lived session
    /// state (`carry`) instead of building fresh instances. Used by
    /// reassembly (model/provider/plugin/sandbox hot-swap) so the accumulated
    /// cost, undo history, background-shell registry, todo list, sub-agent
    /// overlay, compaction latches, and file-read cache SURVIVE the rebuild —
    /// and crucially so the new engine's internal wiring (edit-history hook,
    /// bg-shell hook, Task factory, cost observer) targets the SAME carried
    /// instances the UI reads, avoiding a split-brain where new work writes
    /// one copy while the UI shows another.
    #[allow(clippy::too_many_arguments)]
    pub async fn assemble_with_carry(
        cfg: &ZodeConfig,
        cwd: PathBuf,
        gate: Arc<dyn ApprovalGate>,
        sandbox: Option<crate::sandbox::SandboxConfig>,
        date: &str,
        question_tool: Option<Arc<dyn Tool>>,
        op_consent: Option<Arc<dyn crate::openpencil::Consent>>,
        plan_mode: bool,
        browser: Option<Arc<BrowserSession>>,
        carry: CarryState,
    ) -> Result<Self, CoreError> {
        Self::assemble_with_carry_and_access(
            cfg,
            cfg.active_provider_key(),
            cwd,
            gate,
            sandbox,
            date,
            question_tool,
            op_consent,
            plan_mode,
            false,
            browser,
            None,
            crate::computer::ComputerAppPolicy::from_config(&cfg.computer),
            carry,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn assemble_with_carry_and_access(
        cfg: &ZodeConfig,
        selected_provider_key: Option<&str>,
        cwd: PathBuf,
        gate: Arc<dyn ApprovalGate>,
        sandbox: Option<crate::sandbox::SandboxConfig>,
        date: &str,
        question_tool: Option<Arc<dyn Tool>>,
        op_consent: Option<Arc<dyn crate::openpencil::Consent>>,
        plan_mode: bool,
        read_only_tools: bool,
        browser: Option<Arc<BrowserSession>>,
        browser_target_override: Option<BrowserTarget>,
        computer_app_policy: Arc<crate::computer::ComputerAppPolicy>,
        carry: CarryState,
        tool_filter: Option<&crate::tool_filter::ToolFilter>,
        explicit_mcp: Option<agent::mcp::McpConfig>,
    ) -> Result<Self, CoreError> {
        let permission_rules = crate::permission_rules::config_rules(&cfg.permissions)?;
        let rule_gate = Arc::new(crate::permission_rules::RuleApprovalGate::new(
            gate,
            permission_rules.clone(),
        ));
        let gate: Arc<dyn ApprovalGate> = rule_gate.clone();
        // Reuse the caller's session (all tabs share ONE browser process) or
        // build a fresh one — cheap: the managed backend only launches
        // chromium lazily, on the first `lease()`.
        // Install the config-driven bridge-extension accept list before any
        // listener can take a connection (dev build ID by default; a Chrome
        // Web Store install adds its store-minted ID via
        // `browser.extensionIds`).
        crate::browser::bridge::server::set_allowed_extension_ids(cfg.browser.extension_ids());
        let browser_session = browser
            .unwrap_or_else(|| BrowserSession::new(cfg.browser.clone(), Arc::new(ManagedFactory)));
        // Computer-use has no cross-tab process to share (the backend talks
        // directly to OS APIs in-process), so it rides `CarryState` like
        // `cost`/`history` rather than a template-level parameter like
        // `browser`.
        let computer_session = carry.computer.clone().unwrap_or_else(|| {
            ComputerSession::with_policy(
                crate::computer::default_backend(),
                computer_app_policy.clone(),
            )
        });
        computer_session.set_policy(computer_app_policy);
        let active_provider_key = selected_provider_key.or_else(|| cfg.active_provider_key());
        let provider_cfg =
            resolve_provider_capabilities(&cfg.provider, active_provider_key, cached_catalog());
        let provider = build_provider(&provider_cfg)?;
        let model = cfg
            .provider
            .model
            .clone()
            .ok_or_else(|| CoreError::Other("no model set in config".into()))?;
        let model_runtime = ModelRuntimeState::new(provider.clone(), model.clone());

        // File-tool write confinement (WorkspacePolicy) follows the SAME sandbox
        // policy as shell commands, so `/sandbox off` actually lets file writes
        // escape cwd (matching Codex, where the sandbox governs ALL writes).
        let policy = build_workspace_policy(&cwd, &sandbox)?.into_arc();

        // Plugin manager: which tool groups / MCP servers / skills / LSP
        // servers are enabled (the `/plugin` picker toggles these).
        let plugins = PluginManager::from_config(cfg);
        // LSP servers: those auto-detected on PATH ∪ the user's config. All of
        // them are listed by the /plugin picker (each toggleable as lsp:<lang>);
        // only the enabled ones get a running server + registered tools below.
        let lsp_servers = crate::lsp::effective_servers(&cfg.lsp.servers);
        let mut lsp_langs: Vec<String> = lsp_servers.keys().cloned().collect();
        lsp_langs.sort();

        // 1. Default tools (fs/search/shell/web/notebook/todo) + the
        //    background-shell trio (not part of register_default). We pass
        //    a TodoState so we keep the handle (Phase 07) and avoid the
        //    "no caller-provided TodoState" startup warning.
        let mut base = ToolRegistry::new();
        let todo_state = carry.todo_state.clone().unwrap_or_default();
        let verification = carry.verification.clone().unwrap_or_default();
        let tool_trace = carry
            .tool_trace
            .clone()
            .unwrap_or_else(|| crate::tool_trace::ToolTrace::new(&cwd));
        let reminders = carry.reminders.clone().unwrap_or_default();
        let ledger = carry.ledger.clone().unwrap_or_default();
        register_default_with_todo(&mut base, policy.clone(), todo_state.clone());
        // MultiEdit rides the same policy as the default fs tools and must be
        // registered BEFORE the escalation pass so a sandbox denial gets the
        // same escalate-with-consent path as FileEdit.
        base.register(Arc::new(crate::tools::multi_edit::MultiEditTool::new(
            policy.clone(),
        )));
        // One-sentence UI replacement: the agent registers JS frontends,
        // swaps the active UI, or installs skins through the process-wide
        // host (no-op errors when launched outside the harness).
        base.register(Arc::new(crate::tools::ui_control::UiRegisterTool));
        base.register(Arc::new(crate::tools::ui_control::UiSwapTool));
        base.register(Arc::new(crate::tools::ui_control::SkinInstallTool));
        // A sandbox-blocked file write must ask the user to escalate rather than
        // dead-end: otherwise the model retries the same write and finally works
        // around it with a `Bash` heredoc + `require_escalated`, which is both
        // noisy and a worse audit trail than a single, explicit prompt. Wrap the
        // mutating file tools with an unconfined twin they can replay onto once
        // the user consents. Only meaningful when a sandbox is actually active.
        if sandbox.is_some() {
            let mut unconfined = ToolRegistry::new();
            let unconfined_policy = build_workspace_policy(&cwd, &None)?.into_arc();
            register_default_with_todo(
                &mut unconfined,
                unconfined_policy.clone(),
                todo_state.clone(),
            );
            unconfined.register(Arc::new(crate::tools::multi_edit::MultiEditTool::new(
                unconfined_policy,
            )));
            base = crate::fs_escalate::apply_fs_escalation(base, &unconfined, &gate);
        }
        base.register(Arc::new(BashTool::with_compress_output(
            policy.clone(),
            cfg.compress_output(),
        )));
        let bash_sessions = carry.bash_sessions.clone().unwrap_or_default();
        base.register(Arc::new(BashRunTool::new(
            policy.clone(),
            bash_sessions.clone(),
        )));
        base.register(Arc::new(BashOutputTool::with_compress_output(
            bash_sessions.clone(),
            cfg.compress_output(),
        )));
        base.register(Arc::new(KillShellTool::new(bash_sessions.clone())));
        // WebSearch: registered only when a backend key exists (config
        // `webSearch.tavilyApiKey` or `$TAVILY_API_KEY`). The `web` tool
        // group has always LISTED the name; registering it conditionally
        // keeps the model from ever seeing a tool it cannot call.
        if let Some(key) = cfg.web_search.resolved_tavily_key() {
            base.register(Arc::new(agent_tools_code::WebSearchTool::new(Arc::new(
                agent_tools_code::TavilyBackend::new(key),
            ))));
        }

        // Goal auto-loop completion signal. Created BEFORE tool registration so
        // the `GoalComplete` tool and the engine struct share the SAME `Arc`:
        // the tool flips it, the host polls it after each turn to stop looping.
        // Always registered (cheap, read-only) so a goal can be set mid-session.
        let goal_completed = Arc::new(AtomicBool::new(false));
        // `RunCheck` is Mutating (see below), so plan-mode / read-only
        // sessions never register it — requiring fresh evidence from it would
        // make `GoalComplete` permanently unreachable there. Only demand
        // evidence when the session can actually produce it.
        base.register(Arc::new(crate::goal::GoalCompleteTool::new(
            goal_completed.clone(),
            verification.clone(),
            !(plan_mode || read_only_tools),
        )));
        base.register(Arc::new(crate::verification::RunCheckTool::new(
            verification.clone(),
        )));

        // Git tools (Zode product tools, not in agent-tools-code).
        for tool in crate::tools::git::all_git_tools() {
            base.register(tool);
        }

        // Memory import (migration from other tools' memory files). Memory
        // itself stays BUILT-IN and automatic — recall is injected per turn,
        // facts auto-remembered — so this is the only model-facing memory
        // surface. Registered even when noema is disabled: a clean "memory is
        // disabled" beats an undiscoverable capability (observed: 49
        // ToolSearch calls hunting for a memory tool).
        let noema = ZodeNoema::from_settings(&cfg.noema);
        base.register(Arc::new(crate::tools::memory::MemoryImportTool::new(
            noema.clone(),
        )));

        // AskUserQuestion, only when a UI question channel is wired. Read-only
        // (never permission-gated) and not in any plugin group (always-on).
        // Capture availability before the move so the system prompt can nudge
        // toward the tool only when it's actually registered.
        let has_question_tool = question_tool.is_some();
        if let Some(tool) = question_tool {
            base.register(tool);
        }

        // OpenPencil control surface (op-bridge). Disable via `tools:op`.
        //
        // Fallback consent: denies every lifecycle action when no UI question
        // channel is wired (so the bridge never installs or launches without an
        // interactive confirmation). Hoisted above the resolved-consent binding
        // so the consent can be shared with the later `OpDesign` registration
        // (which happens after the skills registry is built).
        #[derive(Debug)]
        struct DenyConsent;
        #[async_trait::async_trait]
        impl crate::openpencil::Consent for DenyConsent {
            async fn confirm(&self, _prompt: &str) -> bool {
                false
            }
        }
        // Resolve consent once; reused by op_read/op_write here and op_design
        // after skills are loaded.
        let op_consent_resolved: Arc<dyn crate::openpencil::Consent> =
            op_consent.unwrap_or_else(|| Arc::new(DenyConsent));
        if cfg.openpencil.enabled() {
            use crate::openpencil::tools::{OpReadTool, OpToolDeps, OpWriteTool};
            let deps = OpToolDeps {
                cfg: cfg.openpencil.clone(),
                consent: op_consent_resolved.clone(),
                tag: cfg.openpencil.release_tag().to_string(),
            };
            base.register(Arc::new(OpReadTool::new(deps.clone())));
            base.register(Arc::new(OpWriteTool::new(deps)));
        }

        // MCP discovery + connect kicked off HERE (network) so it overlaps the
        // skills-tree walk and LSP detection (disk) below — startup latency
        // becomes max(disk, connect) instead of their sum. The lifecycle is
        // awaited just before tools are wrapped, where its tools register.
        let explicit_mcp_names = explicit_mcp
            .as_ref()
            .map(|config| config.servers.keys().cloned().collect::<HashSet<_>>())
            .unwrap_or_default();
        let merged_mcp =
            crate::mcp::merge_config(crate::mcp::discover_mcp_config(&cwd), explicit_mcp);
        let mut all_mcp_servers: Vec<String> = Vec::new();
        let mcp_connect: Option<tokio::task::JoinHandle<Arc<agent::mcp::Lifecycle>>> =
            match merged_mcp {
                Some(mut config) => {
                    all_mcp_servers = config.servers.keys().cloned().collect();
                    all_mcp_servers.sort();
                    config.servers.retain(|name, _| {
                        explicit_mcp_names.contains(name) || plugins.mcp_enabled(name)
                    });
                    // Plan/read-only modes filter today's Unknown-classified MCP
                    // tools out anyway, so do not start their process/network
                    // connections merely to discard them later.
                    if plan_mode || read_only_tools || config.servers.is_empty() {
                        None
                    } else {
                        Some(tokio::spawn(
                            async move { crate::mcp::connect(config).await },
                        ))
                    }
                }
                None => None,
            };

        // Pre-wrapped (context-aware) permission gates registered below —
        // collected so a `permissions.ask` hit pins the INNER gate to
        // prompt-every-call instead of stacking a second, context-blind
        // `PermissionGatedTool` outside it (double prompt, no `_target`).
        let mut pre_gated_tools: Vec<Arc<crate::gated_tool::PermissionGatedTool>> = Vec::new();
        // Built-in browser control (browser_*). Disable via `tools:browser`.
        // browser_read is ReadOnly and registered un-gated, like op_read.
        // The mutating trio (act/eval/tabs) is wrapped in `browser_gated`
        // HERE, before `wrap_mutating_tools` runs below, so their approval
        // prompts carry the live target/URL (session state the model's
        // input cannot be trusted to report) instead of the generic view.
        if cfg.browser.enabled() {
            // Same fallback convention as `resolve_profile_dir` (managed.rs):
            // `$ZODE_CONFIG_DIR`/`~/.zode`, or a relative `.zode` if the home
            // directory can't be resolved.
            let shots_dir = crate::config::ConfigManager::config_dir()
                .unwrap_or_else(|_| PathBuf::from(".zode"))
                .join("screenshots");
            let deps = BrowserToolDeps {
                session: browser_session.clone(),
                shots_dir,
                target_override: browser_target_override.clone(),
            };
            base.register(Arc::new(BrowserReadTool::new(deps.clone())));
            base.register(Arc::new(
                BrowserUploadTool::new(browser_session.clone(), gate.clone())
                    .with_target_override(browser_target_override.clone()),
            ));
            for tool in [
                Arc::new(BrowserActTool::new(deps.clone())) as Arc<dyn Tool>,
                Arc::new(BrowserEvalTool::new(deps.clone())),
                Arc::new(BrowserTabsTool::new(deps)),
            ] {
                let gated = crate::browser::gate::browser_gated_as(
                    tool,
                    gate.clone(),
                    browser_session.clone(),
                    browser_target_override.clone(),
                );
                pre_gated_tools.push(gated.clone());
                base.register(gated);
            }
        }

        // Built-in desktop control (desktop_*). Disable via `tools:desktop`.
        // desktop_read is permission-laddered but registered un-gated (its own
        // consent/allowlist checks run inside the tool). The mutating tools
        // (act/screenshot) are pre-wrapped in `desktop_gated` HERE, and their
        // names are collected into `desktop_mutating_names` so the derived
        // allow set below never double-gates them.
        // Per-engine desktop session (built unconditionally so `/desktop` can
        // report status / attach even when the tool group is disabled). Uses
        // the platform factory: AX on macOS, UIA on Windows, AT-SPI2 on Linux,
        // else a graceful Unsupported fallback.
        let desktop_session = crate::desktop::session::DesktopSession::new(
            cfg.desktop.clone(),
            crate::desktop::platform_factory(&cfg.desktop),
        );
        let mut desktop_mutating_names: Vec<String> = Vec::new();
        if cfg.desktop.enabled() {
            let shots_dir = crate::config::ConfigManager::config_dir()
                .unwrap_or_else(|_| PathBuf::from(".zode"))
                .join("screenshots");
            let deps = crate::desktop::tools::DesktopToolDeps {
                session: desktop_session.clone(),
                shots_dir,
                gate: gate.clone(),
            };
            base.register(Arc::new(crate::desktop::tools::DesktopReadTool::new(
                deps.clone(),
            )));
            for tool in [
                Arc::new(crate::desktop::tools::DesktopActTool::new(deps.clone())) as Arc<dyn Tool>,
                Arc::new(crate::desktop::tools::DesktopScreenshotTool::new(
                    deps.clone(),
                )),
                // desktop_eval gets its own gate instance (independent always-
                // allow flag) — higher risk than act; never share act's grant.
                Arc::new(crate::desktop::tools::DesktopEvalTool::new(deps)),
            ] {
                let gated = crate::desktop::gate::desktop_gated(
                    tool,
                    gate.clone(),
                    desktop_session.clone(),
                );
                desktop_mutating_names.push(gated.name().to_string());
                pre_gated_tools.push(gated.clone());
                base.register(gated);
            }
        }

        // Built-in computer-use control (computer_*). Disable via
        // `tools:computer`. computer_read is ReadOnly and registered
        // un-gated, like browser_read/op_read. computer_act is wrapped in
        // `computer_gated` HERE, before `wrap_mutating_tools` runs below, so
        // its approval prompts carry the resolved app/element (state the
        // model's input cannot be trusted to report) — mirrors the browser
        // block above.
        if cfg.computer.enabled() {
            let shots_dir = crate::config::ConfigManager::config_dir()
                .unwrap_or_else(|_| PathBuf::from(".zode"))
                .join("screenshots");
            let manuals_dir = crate::config::ConfigManager::config_dir()
                .unwrap_or_else(|_| PathBuf::from(".zode"))
                .join(crate::computer::manuals::MANUALS_DIR_NAME);
            let deps = ComputerToolDeps {
                session: computer_session.clone(),
                shots_dir,
                manuals_dir,
            };
            base.register(Arc::new(ComputerReadTool::new(deps.clone())));
            base.register(crate::computer::computer_gated(
                Arc::new(ComputerActTool::new(deps)),
                gate.clone(),
                computer_session.clone(),
            ));
        }

        // Skills: load the three-level SKILL.md tree. Disabled skills are
        // dropped from the registry + index, but the full list is kept for the
        // /plugin picker.
        // Scan the skills tree ONCE: derive the full picker list and the
        // enabled registry from a single walk (was two full walks + parses).
        let skill_dirs = skills_dirs(&cwd);
        let (all_skill_meta, skills_registry) =
            crate::skills::load_skills_meta_and_registry(&skill_dirs, |n| plugins.skill_enabled(n));
        let skills = Arc::new(skills_registry);
        base.register(Arc::new(SkillTool::new(skills.clone())));

        // OpenPencil design pipeline (op-bridge T6). Registered HERE — after the
        // skills registry exists — because it loads design guidance from skills.
        // It reuses the consent resolved above and is Mutating (auto-gated by
        // `wrap_mutating_tools`). Disable via `tools:op`.
        if cfg.openpencil.enabled() {
            use crate::openpencil::tools::{OpDesignDeps, OpDesignTool};
            let design_deps = OpDesignDeps {
                cfg: cfg.openpencil.clone(),
                consent: op_consent_resolved.clone(),
                tag: cfg.openpencil.release_tag().to_string(),
                model_runtime: model_runtime.clone(),
                skills: skills.clone(),
            };
            base.register(Arc::new(OpDesignTool::new(design_deps)));
        }

        // MCP: await the connect started above (overlapped the disk work) and
        // register a ZodeMcpTool per discovered tool — they go through the
        // approval gate.
        let mcp = match mcp_connect {
            Some(handle) => match handle.await {
                Ok(lifecycle) => {
                    for tool in crate::mcp::mcp_tools(&lifecycle, cfg.mcp_tool_timeout()) {
                        base.register(tool);
                    }
                    Some(lifecycle)
                }
                Err(e) => {
                    tracing::warn!("mcp connect task failed: {e}");
                    None
                }
            },
            None => None,
        };

        // LSP: register the lsp_* tools when at least one language server is
        // enabled. Servers spawn lazily (on first tool use), so this is cheap
        // even with rust-analyzer configured. Disabled languages are still
        // listed by /plugin (via `lsp_langs`) so they can be re-enabled.
        let lsp = {
            let enabled: std::collections::HashMap<String, crate::config::LspServerConfig> =
                lsp_servers
                    .iter()
                    .filter(|(lang, _)| plugins.lsp_enabled(lang))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
            if enabled.is_empty() {
                None
            } else {
                let mgr = Arc::new(crate::lsp::LspManager::new(
                    crate::config::LspConfig { servers: enabled },
                    cwd.clone(),
                ));
                for tool in crate::lsp::lsp_tools(&mgr) {
                    base.register(tool);
                }
                Some(mgr)
            }
        };

        // File cache + edit-history + background-shell tracker + hook runner.
        // Built BEFORE the Task factory so the child sub-agent can share them:
        // the same file_cache (read-before-write tracking) and the same hook
        // runner (edit history, bg-shell tracking, external hook blockers all
        // apply to the child too — no bypass).
        let file_cache = carry.file_cache.clone().unwrap_or_else(|| {
            Arc::new(FileStateCache::new(
                NonZeroUsize::new(FILE_CACHE_ENTRIES).expect("nonzero"),
                FILE_CACHE_BYTES,
            ))
        });
        let history = carry.history.clone().unwrap_or_else(|| {
            Arc::new(tokio::sync::Mutex::new(EditHistory::new(
                EDIT_HISTORY_CAPACITY,
            )))
        });
        let bg_shells_meta = carry.bg_shells_meta.clone().unwrap_or_default();
        let checkpoints = carry.checkpoints.clone().unwrap_or_default();
        let mut hook_runner = HookRunner::new();
        // EditHistoryHook resolves paths via the same policy the fs tools use.
        hook_runner.register(Arc::new(EditHistoryHook::new(
            history.clone(),
            policy.clone(),
        )));
        hook_runner.register(Arc::new(BgShellHook::new(bg_shells_meta.clone())));
        hook_runner.register(Arc::new(checkpoints.clone()));
        let recent_files = carry.recent_files.clone().unwrap_or_default();
        // Carried: a compaction can latch a restore right before a rebuild
        // (`/model` etc.); a fresh latch here would silently drop it.
        let restore_pending = carry
            .restore_pending
            .clone()
            .unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
        // Carried across rebuilds: a compaction latched right before a
        // hot-swap must still force the next save to a full rewrite.
        let prefix_dirty = carry
            .prefix_dirty
            .clone()
            .unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
        hook_runner.register(Arc::new(crate::compact_memory::compact_tracker_hook(
            recent_files.clone(),
            restore_pending.clone(),
            prefix_dirty.clone(),
        )));
        hook_runner.register(Arc::new(crate::verification::verification_hook(
            verification.clone(),
        )));
        hook_runner.register(Arc::new(tool_trace.hook()));
        hook_runner.register(Arc::new(reminders.hook()));
        hook_runner.register(Arc::new(ledger.hook()));
        if let Some(evolution) = crate::evolution::EvolutionHarness::global() {
            hook_runner.register(Arc::new(evolution.hook()));
        }
        // External hooks.json scripts (global ⊕ project).
        for h in load_hook_handlers(&cwd) {
            hook_runner.register(h);
        }
        let hooks = Arc::new(hook_runner);

        // Permissions: Bypass mode (so non-denied tools reach the gate) plus
        // hard-deny rules (still enforced ahead of the bypass). Interactive
        // `ask` is handled entirely by the gate (master §4.6①). Built here so
        // the Task sub-agent factory can share it.
        let mut pm = PermissionManager::new().with_mode(PermissionMode::Bypass);
        for rule in permission_rules
            .iter()
            .filter(|rule| rule.behavior == agent::permission::PermissionBehavior::Deny)
        {
            pm = pm.add_rule(rule.clone());
        }
        let permissions = Arc::new(pm);

        // Task sub-agent tool. The child inherits the parent's FINAL gated +
        // sandboxed registry, including Task for depth-bounded nested
        // delegation, plus the same permissions/hooks/cwd/file_cache. The
        // gated registry only exists after wrapping, so it is late-bound
        // through a OnceLock the engine populates below. Registered LAST among
        // base tools.
        let task_tools: ParentToolsCell = Arc::new(OnceLock::new());
        // Per-engine sub-agent registry; shared between engine and factory so
        // the Task observer writes here and the TUI reads a snapshot.
        let subagents = carry.subagents.clone().unwrap_or_default();
        // User-defined sub-agents (~/.zode/agents etc.), available alongside the
        // built-in types for the Task tool and listed by `/agents`.
        let agent_defs = crate::agents::load_agent_defs(&cwd);
        // Snapshot for the team layer's AgentDef lookup (name → model?, system),
        // taken before `agent_defs` is moved into the Task factory.
        let team_agent_def_map: Arc<std::collections::HashMap<String, (Option<String>, String)>> =
            Arc::new(
                agent_defs
                    .iter()
                    .map(|d| (d.name.clone(), (d.model.clone(), d.system.clone())))
                    .collect(),
            );
        let agent_model_overrides = agent_defs
            .iter()
            .filter_map(|def| Some((def.name.clone(), def.model.clone()?)))
            .collect();
        let task_factory = Arc::new(ZodeTaskFactory::new(
            model_runtime.clone(),
            permissions.clone(),
            cwd.clone(),
            file_cache.clone(),
            hooks.clone(),
            task_tools.clone(),
            agent_defs,
            crate::skills::skills_prompt(&skills, cfg.skill_discipline()),
            subagents.clone(),
            resolve_subagent_max_iterations(cfg.subagent_max_iterations),
        ));
        let mut agent_type_list = task_factory.agent_types();
        // Manually registered external agent CLIs as Task agent_types.
        // Executable resolution is stat-only and skipped entirely in plan /
        // read-only mode (Task itself is absent there — red-line behavior).
        // Grants are session-scoped fingerprints carried across rebuilds.
        let external_grants = carry
            .external_grants
            .clone()
            .unwrap_or_else(|| Arc::new(crate::external_agents::GrantStore::default()));
        let external_registry = if plan_mode || read_only_tools || !cfg.external_agents.enabled() {
            Arc::new(crate::external_agents::ExternalAgentRegistry::default())
        } else {
            let conflicts: Vec<String> = agent_type_list.iter().map(|(n, _)| n.clone()).collect();
            Arc::new(crate::external_agents::discover(
                &cfg.external_agents,
                &conflicts,
            ))
        };
        let external_agent_types = external_registry.agent_types();
        task_factory.set_additional_agent_types(external_agent_types.clone());
        agent_type_list.extend(external_agent_types);
        // One provider-facing Task tool routes to immutable child-loop modes.
        // `agent_type` still selects the persona/model; `mode` independently
        // selects a capability policy. The plan factory starts from the same
        // final parent registry and only narrows it to read-only tools.
        let inherit_task: Arc<dyn Tool> = Arc::new(TaskTool::new(task_factory.clone()));
        let plan_factory = Arc::new(ZodeTaskModeFactory::new(
            task_factory.clone(),
            SubagentMode::Plan,
        ));
        let plan_task: Arc<dyn Tool> = Arc::new(TaskTool::new(plan_factory));
        let read_only_factory = Arc::new(ZodeTaskModeFactory::new(
            task_factory,
            SubagentMode::ReadOnly,
        ));
        let read_only_task: Arc<dyn Tool> = Arc::new(TaskTool::new(read_only_factory));
        let raw_task: Arc<dyn Tool> = Arc::new(
            TaskModeRouter::new(inherit_task)
                .with_mode(SubagentMode::Plan.as_str(), plan_task)
                .with_mode(SubagentMode::ReadOnly.as_str(), read_only_task),
        );
        if external_registry.is_empty() {
            // No external agents: register the upstream tool exactly as
            // before — it flows through wrap_mutating_tools unchanged.
            base.register(raw_task);
        } else {
            // Self-gated router (spec ADR-4). The INTERNAL route reproduces
            // today's gate semantics bit-for-bit by pre-wrapping the inner
            // TaskTool with the same PermissionGatedTool that
            // wrap_mutating_tools would have applied (ask > allow > gate);
            // the EXTERNAL route runs its own trust approval. "Task" then
            // joins the self-gated skip set so the outer pass never adds a
            // second, context-blind gate on top.
            let force_ask = permission_rules.iter().any(|rule| {
                rule.tool_name == "Task"
                    && rule.behavior == agent::permission::PermissionBehavior::Ask
            });
            let auto_allowed = !force_ask && cfg.permissions.allow.iter().any(|a| a == "Task");
            let inner: Arc<dyn Tool> = if auto_allowed {
                raw_task
            } else {
                Arc::new(PermissionGatedTool::new(raw_task, gate.clone()))
            };
            base.register(Arc::new(crate::task_tool::ZodeTaskTool::new(
                inner,
                external_registry.clone(),
                external_grants.clone(),
                gate.clone(),
                subagents.observer(),
                file_cache.clone(),
                crate::task_tool::ExternalRuntimeCfg {
                    timeout: cfg.external_agents.timeout(),
                    max_concurrent: cfg.external_agents.max_concurrent(),
                },
            )));
        }
        let task_is_self_gated = !external_registry.is_empty();

        // Agent team (Phase B). Per-tab TeamManager, carried across rebuilds.
        // Read-only modes keep only team_list / team_board_read; the mutating
        // team tools are self-gated (hire runs its own trust approval; the
        // rest carry no per-call prompt) so they skip the outer wrapper.
        let team_enabled = plugins.tool_enabled("TeamHire");
        let team_manager: Option<Arc<crate::team::TeamManager>> = if team_enabled {
            Some(
                carry
                    .team
                    .clone()
                    .unwrap_or_else(|| crate::team::TeamManager::new(cwd.clone())),
            )
        } else {
            None
        };
        if let Some(mgr) = &team_manager {
            let ext_reg = external_registry.clone();
            let ext_grants = external_grants.clone();
            let obs = subagents.observer();
            let fc = file_cache.clone();
            let cfg_arc = Arc::new(cfg.clone());
            let parent_provider = provider_cfg.clone();
            let task_tools_for_team = task_tools.clone();
            let mgr_for_deps = mgr.clone();
            let parent_hooks = hooks.clone();
            let parent_permissions = permissions.clone();
            let agent_def_map = team_agent_def_map.clone();
            let timeout = cfg.external_agents.timeout();
            let deps_fn: Arc<dyn Fn() -> crate::team::TeamDeps + Send + Sync> =
                Arc::new(move || {
                    let ttc = task_tools_for_team.clone();
                    let mgr = mgr_for_deps.clone();
                    let adm = agent_def_map.clone();
                    crate::team::TeamDeps {
                        config: cfg_arc.clone(),
                        parent_provider: parent_provider.clone(),
                        external_registry: ext_reg.clone(),
                        grants: ext_grants.clone(),
                        observer: obs.clone(),
                        file_cache: fc.clone(),
                        runtime_spec: crate::team::internal::AgentRuntimeSpec::default(),
                        build_internal_tools: Arc::new(
                            move |name: &str, role: &str, allowed: Option<&[String]>| {
                                // Parent tools minus orchestration, plus this
                                // teammate's identity-bound collaboration tools,
                                // then filtered by role / narrowing list.
                                let mut reg = crate::task_factory::shared_child_tools(
                                    &ttc,
                                    &crate::task_factory::TEAM_TOOL_NAMES_WITH_TASK,
                                );
                                let base = Arc::make_mut(&mut reg);
                                for t in crate::team::tools::teammate_collab_tools(&mgr, name) {
                                    base.register(t);
                                }
                                crate::team::tools::filter_teammate_tools(base, role, allowed)
                            },
                        ),
                        build_provider: Arc::new(|pc| {
                            crate::provider::build_provider(pc).map_err(|e| e.to_string())
                        }),
                        agent_def_names: adm.keys().cloned().collect(),
                        agent_def: Arc::new(move |name: &str| adm.get(name).cloned()),
                        permissions: parent_permissions.clone(),
                        hooks: parent_hooks.clone(),
                        timeout,
                    }
                });
            let ctx = crate::team::tools::LeaderCtx {
                mgr: mgr.clone(),
                deps: deps_fn,
                gate: gate.clone(),
            };
            if plan_mode || read_only_tools {
                // Only the read-only team tools survive plan / read-only mode.
                base.register(Arc::new(crate::team::tools::TeamListTool::new(ctx)));
                base.register(Arc::new(crate::team::tools::TeamBoardReadTool::new(
                    mgr.team_dir(),
                )));
            } else {
                for tool in crate::team::tools::leader_tools(ctx) {
                    base.register(tool);
                }
                // NOTE: do NOT set task_is_self_gated here — Task's self-gating
                // is solely about the external ZodeTaskTool router. Team leader
                // tools carry their own entries in `self_gated_names` below.
            }
        }

        // Autonomous orchestration: let the agent define new sub-agent types
        // and workflows. Default ON (unset → enabled); toggle off via Settings.
        let orchestration = cfg.autonomous_orchestration.unwrap_or(true);
        if orchestration {
            base.register(Arc::new(crate::agents::DefineAgentTool));
            base.register(Arc::new(crate::workflows::DefineWorkflowTool));
            // run_workflow drives saved JS workflows; its agent() bridge calls
            // the final gated Task through the same late-bound cell.
            base.register(Arc::new(crate::workflows::RunWorkflowTool::new(
                task_tools.clone(),
            )));
        }
        // Saved workflows (~/.zode/workflows etc.), for `/workflows` + the
        // orchestration directive. Loaded regardless of the toggle so listing
        // works; only advertised in the prompt when orchestration is on.
        let workflow_defs = crate::workflows::load_workflow_defs(&cwd);

        // Drop tools whose plugin group is disabled (Skill / ToolSearch / MCP
        // tools are always-on and pass through).
        let base = filter_enabled_tools(base, &plugins);

        // Task-local Headless/ACP filtering. This runs after dynamic MCP/LSP
        // discovery so exact patterns are validated against the real registry,
        // and before the Task tool's late-bound parent registry is populated.
        // ToolSearch is registered later, so it validates as a virtual name
        // and its registration below honors the filter.
        let base = match tool_filter {
            Some(filter) => filter.apply_with_virtual(base, &["ToolSearch"])?,
            None => base,
        };

        // Plan mode: keep only read-only tools so the agent can research but
        // not change anything until the user approves the plan and exits.
        let base = if plan_mode || read_only_tools {
            filter_read_only(base)
        } else {
            base
        };

        // --sandbox: wrap Bash/BashRun so writes are confined to cwd. Done
        // before gate-wrapping so the final shape is
        // PermissionGatedTool(SandboxedBashTool(Bash)).
        let base = match &sandbox {
            Some(sb) => crate::sandbox::apply_sandbox(base, sb, &gate),
            None => base,
        };

        // 2. Wrap mutating/destructive tools with the approval gate. `ask`
        //    force-gates its tools even when read-only / allowed.
        // browser_* mutating tools are pre-wrapped via browser_gated() above
        // (context-aware view); list them in the allow set so wrap_mutating_tools
        // does not double-gate them behind a second, plain PermissionGatedTool.
        let mut mutating_allow = cfg.permissions.allow.clone();
        if cfg.browser.enabled() {
            for name in ["BrowserAct", "BrowserEval", "BrowserTabs", "BrowserUpload"] {
                mutating_allow.push(name.to_string());
            }
        }
        // computer_act is pre-wrapped via computer_gated() above; allow-list it
        // so `wrap_mutating_tools` does not gate it a second time.
        if cfg.computer.enabled() {
            mutating_allow.push("computer_act".to_string());
        }
        // desktop_* mutating tools are pre-wrapped via desktop_gated() above.
        // Derive the allow set from the ACTUAL registered wrapper names so it
        // can never drift from what was registered (spec §注册不变量).
        for name in &desktop_mutating_names {
            mutating_allow.push(name.clone());
        }
        let mut force_ask = cfg.permissions.ask.clone();
        for rule in permission_rules
            .iter()
            .filter(|rule| rule.behavior == agent::permission::PermissionBehavior::Ask)
        {
            if !force_ask.contains(&rule.tool_name) {
                force_ask.push(rule.tool_name.clone());
            }
        }
        // `ask` on a pre-wrapped (context-aware) gate is honored INSIDE that
        // gate: pin it to prompt-every-call (AllowAlways never cached). The
        // alternative — letting `wrap_mutating_tools` stack a second gate —
        // yields two prompts per call, the outer one blind to `_target` /
        // `_page_url`. The names are also exempted below via `self_gated`.
        let mut pre_gated_names: Vec<String> = Vec::new();
        for gated in &pre_gated_tools {
            pre_gated_names.push(gated.name().to_string());
            if force_ask.iter().any(|a| a == gated.name()) {
                gated.set_always_persist(false);
            }
        }
        // A tool force-gated ONLY by scoped ask rules keeps its base
        // disposition for non-matching inputs: if it would run ungated
        // (read-only or user-allow-listed), unmatched calls auto-allow instead
        // of falling through to the interactive prompt / dont-ask DenyGate.
        // Use the USER allow list, not `mutating_allow` — the latter is padded
        // with the browser tools purely to avoid double-gating, but those tools
        // are still force-gated via `browser_gated`, so they must keep prompting.
        let scoped_ask = crate::permission_rules::scoped_ask_tools(&permission_rules);
        let pass_unmatched = compute_pass_unmatched(&base, &scoped_ask, &cfg.permissions.allow);
        rule_gate.set_pass_unmatched(pass_unmatched);
        // Self-gated tools skip the outer permission wrapper (they run their
        // own route-aware approval / carry no per-call prompt): Task (when
        // external agents exist) and the mutating team leader tools.
        let mut self_gated_names: Vec<&str> = Vec::new();
        if task_is_self_gated {
            self_gated_names.push("Task");
        }
        if team_manager.is_some() && !(plan_mode || read_only_tools) {
            self_gated_names.extend_from_slice(&[
                "TeamHire",
                "TeamSend",
                "TeamDismiss",
                "TeamBoardUpdate",
                "TeamBoardAppend",
            ]);
        }
        // Pre-wrapped context-aware gates count as self-gated: their `ask`
        // handling is the always-persist pin above, never a second wrapper.
        self_gated_names.extend(pre_gated_names.iter().map(String::as_str));
        let self_gated: &[&str] = &self_gated_names;
        let mut gated = wrap_mutating_tools(base, &gate, &mutating_allow, &force_ask, self_gated);

        // Depth/type validation must run outside Task's permission/trust gate:
        // an impossible nested call should fail without prompting the user.
        if let Some(task) = gated.get("Task") {
            gated.register(Arc::new(TaskPreflightTool::new(
                task,
                agent_tools_code::TASK_DEFAULT_MAX_DEPTH,
            )));
        }

        // Weak-model (lite) profile: flash/mini/haiku-class models get the
        // accommodations bundle — see `crate::config::model_profile`.
        let lite = matches!(
            crate::config::model_profile(&cfg.provider, &model),
            crate::config::ModelProfile::Lite
        );

        // 3. ToolSearch over the full set (candidates = snapshot of the
        //    gated registry, taken before ToolSearch itself is added).
        //    A tool filter that excludes ToolSearch skips it entirely.
        //
        //    Lite: only a hand-picked core stays VISIBLE — dozens of tool
        //    schemas measurably degrade a weak model's tool selection — while
        //    everything else stays reachable through ToolSearch. When the
        //    filter excludes ToolSearch (no recovery path), the full set is
        //    kept instead of silently losing tools.
        // Standard-profile narrowing is opt-in (`tools.deferNonCore`): a
        // full assembly ships dozens of schemas per request, which is a
        // known tool-selection degrader even for strong models.
        let visible_core: Option<&[&str]> = if lite {
            Some(LITE_VISIBLE_TOOLS)
        } else if cfg.tools.defer_non_core() {
            Some(STANDARD_VISIBLE_TOOLS)
        } else {
            None
        };
        let tools = if let Some(core) =
            visible_core.filter(|_| tool_filter.is_none_or(|filter| filter.allows("ToolSearch")))
        {
            let candidates = Arc::new(gated.clone());
            let mut visible = ToolRegistry::new();
            // MCP tools are ALWAYS visible: they are explicitly configured
            // capabilities (often few, always user-intent), and hiding them
            // behind ToolSearch made a lite-profile model discover one via
            // ToolSearch and then fail to call it ("tool not registered" —
            // the tool is in the candidate registry but not in the visible,
            // executable set). Skill is kept visible for the same reason.
            let keep: Vec<String> = candidates
                .names()
                .filter(|n| core.contains(n) || n.starts_with("mcp__"))
                .map(str::to_string)
                .collect();
            let mut searchable = ToolRegistry::new();
            for name in &keep {
                if let Some(tool) = candidates.get(name) {
                    visible.register(tool.clone());
                    searchable.register(tool);
                }
            }
            // ToolSearch searches the EXECUTABLE set (core + MCP), not the
            // full candidate registry: a narrowed profile's long tail
            // (browser/desktop/op/team/LSP/…) is deliberately not loaded,
            // and advertising tools the model cannot actually call made it
            // attempt them and fail with "tool not registered".
            visible.register(Arc::new(ToolSearchTool::new(Arc::new(searchable))));
            Arc::new(visible)
        } else {
            if tool_filter.is_none_or(|filter| filter.allows("ToolSearch")) {
                let candidates = Arc::new(gated.clone());
                gated.register(Arc::new(ToolSearchTool::new(candidates)));
            }
            Arc::new(gated)
        };
        // Late-bind the child sub-agent's tool set to the final gated+sandboxed
        // registry now that wrapping is complete.
        let _ = task_tools.set(tools.clone());

        // Detect the git branch off the runtime thread — `git rev-parse`
        // is a subprocess that shouldn't block a tokio worker during
        // startup (slow on a huge repo / network filesystem). A carried
        // session value (mid-session reassemble) is reused VERBATIM: baking
        // the current branch would rewrite the provider-cached prompt prefix
        // on every toggle after a branch switch; drift reaches the model via
        // the per-turn reminder instead.
        let git_branch = match carry.session_git_branch.clone() {
            Some(session_branch) => session_branch,
            None => {
                let cwd = cwd.clone();
                tokio::task::spawn_blocking(move || crate::instructions::detect_git_branch(&cwd))
                    .await
                    .ok()
                    .flatten()
            }
        };
        // Seed the drift-tracker baseline with the branch that's about to be
        // baked into the system prompt — but only when the tracker has no
        // baseline yet. A carried tracker may have advanced to a reported
        // drift; re-baselining it to the baked branch would re-fire the same
        // "branch changed" notice after every rebuild.
        reminders.seed_git_branch(git_branch.clone());
        // Same seed-only contract for the calendar date baked into the
        // prompt — `note_date` reports midnight crossings per turn.
        reminders.seed_date(date.to_string());
        let baked_git_branch = git_branch.clone();
        let has_todo_tool = tools.get("TodoWrite").is_some();
        let has_run_check_tool = tools.get("RunCheck").is_some();
        let system = Some(render_runtime_system_prompt(
            cfg,
            &cwd,
            date,
            &sandbox,
            plan_mode,
            has_question_tool,
            has_todo_tool,
            has_run_check_tool,
            tools.get("Skill").is_some(),
            &model,
            &skills,
            &agent_type_list,
            &workflow_defs,
            &lsp.as_ref().map(|m| m.langs()).unwrap_or_default(),
            Some(git_branch),
        ));
        // Team playbook: appended only when the team tool group is actually
        // registered (not plan / read-only). Does not depend on lease state.
        let system = if team_manager.is_some() && !(plan_mode || read_only_tools) {
            let ext = external_registry.agent_types();
            system.map(|s| format!("{s}{}", crate::team::playbook::render_playbook(&ext)))
        } else {
            system
        };
        // Carry the accumulated cost across a reassembly so `/cost` doesn't
        // reset to $0 on a plugin/sandbox/provider toggle.
        let cost = carry
            .cost
            .clone()
            .unwrap_or_else(|| cost_state_for_model(cfg, model.clone()));

        // Mid-turn steering channel: host → running loop.
        let (steer_tx, steer_rx) = futures::channel::mpsc::unbounded::<Vec<ContentBlock>>();
        let steer_rx = Arc::new(std::sync::Mutex::new(steer_rx));

        // Map /effort onto real provider reasoning knobs (system-prompt prose
        // stays as the fallback for providers with no such knob).
        let (thinking, reasoning_effort) = map_effort(
            cfg.effort.as_deref(),
            provider.capabilities().supports_thinking,
            cfg.provider.reasoning.unwrap_or(false),
        );

        let session_store = (cfg.compact.memory_sink() && noema.is_enabled()).then(|| {
            Arc::new(crate::compact_memory::NoemaSessionStore::new(
                noema.clone(),
                cwd.clone(),
                Some(ledger.clone()),
            ))
        });

        Ok(Self {
            provider,
            tools,
            permissions,
            hooks,
            checkpoints,
            store: Arc::new(Mutex::new(MessageStore::new())),
            file_cache,
            // Carry compaction latches (no-progress / failure breaker) so a
            // reassembly mid-conversation doesn't silently re-arm them.
            compact_state: carry
                .compact_state
                .clone()
                .unwrap_or_else(|| Arc::new(Mutex::new(AutoCompactState::default()))),
            compacted_overlay: carry
                .compacted_overlay
                .clone()
                .unwrap_or_else(|| Arc::new(Mutex::new(MessageStore::new()))),
            steer_tx,
            steer_rx,
            model,
            system,
            session_git_branch: Some(baked_git_branch),
            cwd: cwd.clone(),
            max_output_tokens: {
                let resolved = resolve_max_output(
                    &cfg.provider,
                    cfg.max_output_tokens,
                    active_provider_key,
                    cached_catalog(),
                    resolve_context_window(
                        &cfg.provider,
                        cfg.context_window,
                        active_provider_key,
                        cached_catalog(),
                    ),
                );
                if lite {
                    resolved.min(LITE_MAX_OUTPUT)
                } else {
                    resolved
                }
            },
            model_max_tokens: {
                let resolved = resolve_context_window(
                    &cfg.provider,
                    cfg.context_window,
                    active_provider_key,
                    cached_catalog(),
                );
                if lite {
                    resolved.min(LITE_CONTEXT_CAP)
                } else {
                    resolved
                }
            },
            pre_turn_compact_percent: {
                let pct = cfg
                    .compact
                    .auto_compact_percent()
                    .unwrap_or(PRE_TURN_COMPACT_PERCENT);
                if lite {
                    pct.min(LITE_PRE_TURN_COMPACT_PERCENT)
                } else {
                    pct
                }
            },
            reanchor_every: lite.then_some(LITE_REANCHOR_EVERY),
            strict_loop_guard: lite,
            lite_profile: lite,
            max_iterations: resolve_max_iterations(cfg.max_iterations),
            max_api_retries: resolve_max_api_retries(cfg.max_api_retries),
            temperature: cfg.temperature,
            thinking,
            reasoning_effort,
            prompt_cache: cfg.prompt_cache.unwrap_or(true),
            noema,
            extract_config: crate::noema_extract::ExtractConfig::from_settings(&cfg.noema),
            compact_settings: cfg.compact.clone(),
            session_store,
            recent_files,
            restore_pending,
            prefix_dirty,
            last_restore_note: carry
                .last_restore_note
                .clone()
                .unwrap_or_else(|| Arc::new(std::sync::Mutex::new(None))),
            ledger,
            model_runtime,
            bash_sessions,
            todo_state,
            subagents,
            external_grants,
            team: team_manager,
            history,
            bg_shells_meta,
            skills,
            mcp,
            lsp,
            cost,
            plugins,
            all_mcp_servers,
            all_skill_meta,
            lsp_langs,
            agent_types: agent_type_list,
            agent_model_overrides,
            workflows: workflow_defs
                .into_iter()
                .map(|w| (w.name, w.description))
                .collect(),
            user_commands: crate::user_commands::load_user_commands(&cwd),
            openpencil: cfg.openpencil.clone(),
            goal_completed,
            verification,
            tool_trace,
            reminders,
            auto_loop_max_turns: cfg.auto_loop_max_turns,
            browser: browser_session,
            desktop: desktop_session,
            browser_target_override,
            computer: computer_session,
        })
    }

    /// Undo the most recent tracked file edit. Returns the affected path.
    pub async fn undo(&self) -> Result<PathBuf, CoreError> {
        self.history.lock().await.undo()
    }

    /// Redo the most recently undone file edit. Returns the affected path.
    pub async fn redo(&self) -> Result<PathBuf, CoreError> {
        self.history.lock().await.redo()
    }

    /// Kill a background shell by id (the tasks panel's `k` action). Bypasses
    /// the approval gate on purpose — the user's keypress is the confirmation —
    /// by calling a fresh KillShell tool over the shared session registry, then
    /// reflects the kill in the host-side tracker (the hook path doesn't fire
    /// for direct calls).
    pub async fn kill_shell(&self, shell_id: &str) -> Result<(), CoreError> {
        let tool = KillShellTool::new(self.bash_sessions.clone());
        let ctx = ToolUseContext::new(self.cwd.clone());
        let result = tool
            .call(&ctx, serde_json::json!({ "shell_id": shell_id }))
            .await
            .map(|_| ())
            .map_err(|e| CoreError::Other(format!("kill_shell: {e}")));
        self.bg_shells_meta.mark_killed(shell_id).await;
        result
    }

    /// `(server, connected)` for every configured MCP server. Feeds both the
    /// plugin list and the sidebar MCP section (refreshed on the UI tick).
    /// `(language, client-running)` for the enabled LSP servers the project
    /// actually uses (workspace holds a matching file, or the client is
    /// running); empty otherwise — the sidebar hides the section.
    pub fn lsp_status(&self) -> Vec<(String, bool)> {
        self.lsp.as_ref().map(|m| m.status()).unwrap_or_default()
    }

    pub fn mcp_status(&self) -> Vec<(String, bool)> {
        self.all_mcp_servers
            .iter()
            .map(|s| {
                let connected = self
                    .mcp
                    .as_ref()
                    .map(|lc| {
                        lc.registry
                            .snapshot()
                            .iter()
                            .any(|sv| &sv.name == s && sv.state.is_connected())
                    })
                    .unwrap_or(false);
                (s.clone(), connected)
            })
            .collect()
    }

    /// Run a saved JS workflow by name (the `/workflows` dialog's Enter).
    /// `agent()` calls dispatch through this engine's final gated registry, so
    /// approvals and the sidebar sub-agent view behave like model-run tasks.
    pub async fn run_workflow_named(
        &self,
        name: &str,
        args: serde_json::Value,
        log: crate::workflows_js::LogSink,
        abort: agent::abort::AbortController,
    ) -> Result<serde_json::Value, String> {
        let def = crate::workflows::load_workflow_defs(&self.cwd)
            .into_iter()
            .find(|w| w.name == name)
            .ok_or_else(|| format!("no workflow named '{name}'"))?;
        let runner = Arc::new(crate::workflows_js::GatedTaskRunner::new(
            self.tools.clone(),
            self.cwd.clone(),
            self.file_cache.clone(),
            self.permissions.clone(),
            self.hooks.clone(),
            abort,
            0,
        ));
        crate::workflows_js::run_js_workflow(&def.script, args, runner, log).await
    }

    /// Full plugin list (incl. disabled) for `/plugin` and the picker — tool
    /// groups, MCP servers (with live connection state), skills, LSP servers.
    pub fn plugin_list(&self) -> Vec<crate::plugin::Plugin> {
        let mcp_servers = self.mcp_status();
        // Installed packages come straight off the install registry (a small
        // file read on picker open), not from assembly state: a package
        // enabled/disabled by the `zode plugin` CLI since startup must show
        // its real state.
        let packages = crate::plugin_package::installed_package_entries();
        self.plugins.list(
            &packages,
            &mcp_servers,
            &self.all_skill_meta,
            &self.lsp_langs,
        )
    }

    /// Inject a pre-loaded MessageStore (for `--continue` / `--resume`).
    pub fn with_store(mut self, store: MessageStore) -> Self {
        self.store = Arc::new(Mutex::new(store));
        self
    }

    /// Seed the display overlay with archived originals of compaction-
    /// tombstoned messages (resume paths load these from the session's
    /// compacted archive). Duplicates of already-captured uuids are ignored.
    pub fn seed_compacted_overlay(&self, archive: &MessageStore) {
        if archive.is_empty() {
            return;
        }
        if let Ok(mut overlay) = self.compacted_overlay.lock() {
            for msg in archive.iter() {
                let _ = overlay.push(msg.clone());
            }
        }
    }

    /// Snapshot of the display overlay (empty on lock poisoning).
    pub fn compacted_overlay_snapshot(&self) -> MessageStore {
        self.compacted_overlay
            .lock()
            .map(|overlay| overlay.clone())
            .unwrap_or_default()
    }

    /// Consume the prefix-rewrite latch. `true` means a compaction rewrote
    /// the store prefix since the last durable save — the caller must do a
    /// full transcript rewrite, never an append. Consuming is safe even when
    /// the caller was already going to rewrite: the rewrite makes the file
    /// current either way.
    pub fn take_prefix_dirty(&self) -> bool {
        self.prefix_dirty
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    /// Latch the prefix-rewrite flag (store prefix changed outside the
    /// hook-observed compaction paths, e.g. `/clear`).
    pub fn mark_prefix_dirty(&self) {
        self.prefix_dirty
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Drop the display overlay (`/clear`): a discarded conversation must
    /// not keep its compacted originals around in memory.
    pub fn clear_compacted_overlay(&self) {
        if let Ok(mut overlay) = self.compacted_overlay.lock() {
            *overlay = MessageStore::new();
        }
    }

    /// Reset every piece of conversation-scoped tracker state for `/clear`:
    /// the post-compact restore latch (+ its undisplayed note), the recent
    /// read set, the reminder tracker, and the compacted display overlay.
    /// Without this the FIRST turn of the fresh conversation inherits the
    /// discarded one's restore message, "already read N files" recap, and
    /// drift baselines. (The ledger and `compact_state` are cleared by the
    /// caller alongside the store swap, as before.)
    pub fn clear_conversation_state(&self) {
        self.restore_pending
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut note) = self.last_restore_note.lock() {
            *note = None;
        }
        self.recent_files.clear();
        self.reminders.clear();
        self.clear_compacted_overlay();
    }

    /// Pre-turn safety compaction for headless callers (`-p` on a large
    /// resumed context, long `--no-tui` sessions). The QueryLoop already
    /// auto-compacts on a byte estimate, but that under-counts CJK; when the
    /// caller has the provider-reported prompt size (`context_tokens`, the last
    /// turn's Usage), this checks the ACCURATE occupancy against the
    /// configurable percent (and the fixed `prompt + max_tokens` validation
    /// guard) and compacts before the next turn, so the conversation neither
    /// coasts to 95%+ occupancy nor hard-400s on provider validation. `None`
    /// falls back to a byte estimate of the store.
    /// Best-effort: a compaction failure is logged, not surfaced. Returns
    /// whether a compaction ran.
    pub async fn auto_compact_if_needed(&self, context_tokens: Option<u32>) -> bool {
        let window = self.model_max_tokens;
        if window == 0 {
            return false;
        }
        let tokens = context_tokens.unwrap_or_else(|| {
            self.store
                .lock()
                .map(|s| {
                    s.iter()
                        .map(agent::compact::estimate_tokens)
                        .fold(0u32, u32::saturating_add)
                })
                .unwrap_or(0)
        });
        if !pre_turn_compact_needed(
            tokens,
            window,
            self.max_output_tokens,
            self.pre_turn_compact_percent,
        ) {
            return false;
        }
        match self
            .compact_sized((tokens > 0).then_some(tokens), AbortController::new())
            .await
        {
            Ok(o) => {
                tracing::debug!(
                    "headless pre-turn auto-compact: {} → {} tokens",
                    o.pre_tokens,
                    o.post_tokens
                );
                true
            }
            Err(e) => {
                tracing::warn!("headless pre-turn auto-compact failed: {e}");
                false
            }
        }
    }

    /// The provider-reported prompt size of the most recent turn (input +
    /// cache-read + cache-create from the last `Usage`), or `None` if no turn
    /// has reported usage yet. Feeds [`auto_compact_if_needed`].
    pub async fn last_prompt_tokens(&self) -> Option<u32> {
        self.cost.last_prompt_tokens().await
    }

    /// Hashes of the request prefix this engine sends on every turn:
    /// `(system prompt, serialized tool definitions)`. A byte-identical
    /// prefix is the precondition for provider prompt-cache hits (DeepSeek
    /// matches the exact byte prefix; Anthropic needs stable bytes under its
    /// `cache_control` breakpoints), so the TUI compares shapes across turns
    /// and names what changed — making an otherwise silent cache reset
    /// diagnosable. Tool definitions are name-sorted upstream, and
    /// `serde_json` renders object keys deterministically, so equal inputs
    /// always hash equal.
    pub fn prefix_shape(&self) -> (u64, u64) {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.system.hash(&mut h);
        let system = h.finish();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for def in self.tools.definitions() {
            def.name.hash(&mut h);
            def.description.hash(&mut h);
            def.input_schema.to_string().hash(&mut h);
        }
        let tools = h.finish();
        (system, tools)
    }

    /// Whether `input_tokens` (accurate, provider-reported occupancy) crosses
    /// the pre-turn compaction threshold — either the configurable occupancy
    /// percent, or the fixed validation-safety guard on `prompt + completion
    /// budget` (see [`pre_turn_compact_needed`]). The TUI's between-turn
    /// guard uses this so it shares one definition of "too full" with the
    /// headless pre-turn check.
    pub fn needs_pre_turn_compact(&self, input_tokens: u32) -> bool {
        pre_turn_compact_needed(
            input_tokens,
            self.model_max_tokens,
            self.max_output_tokens,
            self.pre_turn_compact_percent,
        )
    }

    /// Read-and-clear the goal-loop completion signal. Returns `true` exactly
    /// once per `GoalComplete` call: the host polls this after each turn to
    /// decide whether the autonomous goal loop should stop.
    pub fn take_goal_completed(&self) -> bool {
        self.goal_completed.swap(false, Ordering::SeqCst)
    }

    /// Clear the completion signal before starting a fresh goal loop, so a stale
    /// flag from an earlier goal can't short-circuit the new one.
    pub fn reset_goal_completed(&self) {
        self.goal_completed.store(false, Ordering::SeqCst);
    }

    /// Optional cap on autonomous goal-loop turns (`autoLoopMaxTurns`). `None`
    /// OR `0` means unbounded — matching zode's `max_iterations` convention where
    /// 0 is "no cap" (a 0 cap that stopped after one turn would be surprising).
    pub fn auto_loop_max_turns(&self) -> Option<u32> {
        self.auto_loop_max_turns.filter(|&n| n > 0)
    }

    /// Render the conversation to a Markdown transcript (`/export`). Returns an
    /// empty header-only document if the store mutex is poisoned. Compaction
    /// tombstones are swapped back to their display originals — an export is
    /// a human-facing transcript, not the model context.
    pub fn export_markdown(&self) -> String {
        // Overlay snapshot before the store lock (never nested).
        let overlay = self.compacted_overlay_snapshot();
        match self.store.lock() {
            Ok(store) => {
                let display = crate::sessions::overlay_compacted_originals(&store, &overlay);
                crate::export::store_to_markdown_with_trace(&display, Some(self.tool_trace.path()))
            }
            Err(_) => "# Conversation\n\n".to_string(),
        }
    }

    /// The text of the most recent assistant message (`/copy`), or `None` if
    /// there is no assistant turn yet.
    pub fn last_assistant_text(&self) -> Option<String> {
        use agent::message::{ContentBlock, Message};
        let store = self.store.lock().ok()?;
        // `store.iter()` is forward-only; keep the most recent non-empty hit.
        let mut last = None;
        for m in store.iter() {
            if let Message::Assistant { content, .. } = m {
                let text: String = content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.trim().is_empty() {
                    last = Some(text);
                }
            }
        }
        last
    }

    /// Manually compact the conversation (the `/compact` command).
    ///
    /// Summarizes the whole transcript into a single boundary + summary pair
    /// via the model, then splices it back into the shared store — tombstoning
    /// the replaced messages so later turns send the compact summary instead of
    /// the full history. This is the same machinery the QueryLoop runs
    /// automatically near the context limit, exposed on demand. Returns the
    /// before/after token estimate so the UI can report what was reclaimed.
    pub async fn compact(&self, abort: AbortController) -> Result<CompactOutcome, CoreError> {
        self.compact_sized(None, abort).await
    }

    /// Compact with a caller-supplied figure for the LIVE context size.
    /// `context_tokens` should be the provider-reported usage (the TUI's "%
    /// ctx" badge); `None` falls back to a byte estimate of the store (which
    /// under-counts CJK). The figure picks the compaction direction — see
    /// [`compact_direction`]: a transcript already near/over the input window
    /// must NOT be sent whole, or the summarize request itself gets a 400
    /// context-overflow and compaction can never succeed.
    pub async fn compact_sized(
        &self,
        context_tokens: Option<u32>,
        abort: AbortController,
    ) -> Result<CompactOutcome, CoreError> {
        use agent::compact::{
            apply_compaction_to_store, compact_with_hooks, promote_to_store, CompactTrigger,
            CompactWithHooksRequest,
        };
        // Snapshot the transcript so the store lock is never held across the
        // provider await below.
        let messages: Vec<agent::message::Message> = {
            let store = self
                .store
                .lock()
                .map_err(|_| CoreError::Other("compact: message store poisoned".into()))?;
            store.iter().cloned().collect()
        };
        let tokens = context_tokens.unwrap_or_else(|| {
            // Exact BPE count when tiktoken is available (agent `full`
            // feature), heuristic fallback otherwise — a CJK-heavy
            // transcript under-counted by the heuristic would pick the
            // wrong compaction direction near the window.
            messages
                .iter()
                .map(|m| agent::tokenizer::exact_message_tokens(&self.model, m))
                .fold(0u32, u32::saturating_add)
        });
        let mut request = CompactWithHooksRequest::new(&messages, self.model.clone())
            .with_trigger(CompactTrigger::Manual)
            .with_direction(compact_direction(tokens, self.model_max_tokens))
            .with_abort(abort);
        if self.session_store.is_some() {
            request = request
                .with_custom_instructions(crate::compact_memory::COMPACT_MEMORY_INSTRUCTIONS);
        }
        let result = compact_with_hooks(self.hooks.as_ref(), self.provider.as_ref(), request)
            .await
            .map_err(|e| CoreError::Other(e.to_string()))?;
        // Keep display copies of the messages this compaction is about to
        // tombstone: the UI merges them back over the tombstones so the
        // transcript stays readable (live redraws and resumed sessions).
        if let Ok(mut overlay) = self.compacted_overlay.lock() {
            for msg in &messages {
                if result.replaced_uuids.contains(&msg.uuid())
                    && !matches!(msg, agent::message::Message::Tombstone { .. })
                {
                    // DuplicateUuid = already captured by an earlier pass.
                    let _ = overlay.push(msg.clone());
                }
            }
        }
        {
            let mut store = self
                .store
                .lock()
                .map_err(|_| CoreError::Other("compact: message store poisoned".into()))?;
            apply_compaction_to_store(&mut store, &result)?;
        }
        // Belt to the PostCompact-hook latch: whatever path applied this
        // compaction, the next durable save must be a full rewrite.
        self.mark_prefix_dirty();
        // This compaction rewrote the store, so a previously latched
        // runtime "no progress" verdict is stale — clear it and let the
        // QueryLoop re-evaluate on the next turn (it re-latches if the
        // transcript really can't shrink).
        if let Ok(mut s) = self.compact_state.lock() {
            s.reset_no_progress();
        }
        if let Some(sm) = &self.session_store {
            if let Err(err) = promote_to_store(sm.as_ref(), &result).await {
                tracing::debug!(error = %err, "manual compact: memory sink failed");
            }
        }
        Ok(CompactOutcome {
            pre_tokens: result.pre_compact_tokens,
            post_tokens: result.post_compact_tokens,
            replaced: result.replaced_uuids.len(),
        })
    }

    /// Inject a user message into the CURRENTLY RUNNING multi-step turn
    /// (mid-turn steering). The QueryLoop drains this between round-trips and
    /// appends it as a user turn, so the model sees the new instruction on
    /// its next call without the user having to interrupt and restart. A
    /// no-op if no turn is running (the message is buffered and drained by
    /// the next turn that starts). Returns whether the send succeeded.
    pub fn steer(&self, content: Vec<ContentBlock>) -> bool {
        self.steer_tx.unbounded_send(content).is_ok()
    }

    /// Run one turn. Rebuilds a QueryLoop from the shared Arcs.
    pub async fn turn(
        &self,
        user_msg: &str,
        abort: AbortController,
    ) -> Result<Box<dyn EventStream>, agent::error::AgentError> {
        self.turn_blocks(
            vec![ContentBlock::Text {
                text: user_msg.to_string(),
            }],
            abort,
        )
        .await
    }

    /// Run one turn with rich user content blocks such as text plus images.
    pub async fn turn_blocks(
        &self,
        content: Vec<ContentBlock>,
        abort: AbortController,
    ) -> Result<Box<dyn EventStream>, agent::error::AgentError> {
        let query = text_query(&content);
        // Restore BEFORE recording: the injected ledger should reflect the
        // session up to (not including) this prompt — the prompt itself
        // lands in the transcript right after the restore message.
        let restore_carried_recall = self.restore_after_compact(&query);
        self.ledger.note_user_request(&query);
        self.auto_remember_noema(&query);
        let mut notices = self
            .reminders
            .pre_turn_with_anchor(&self.todo_state, self.reanchor_every)
            .await;
        if let Some(n) = self.check_branch_drift().await {
            notices.push(n);
        }
        // Midnight crossing: the prompt's date is frozen at session start
        // (prompt-cache stability); tell the model once per day change.
        if let Some(n) = self
            .reminders
            .note_date(chrono::Utc::now().format("%Y-%m-%d").to_string())
        {
            notices.push(n);
        }
        let content = if notices.is_empty() {
            content
        } else {
            crate::reminders::prepend_reminder(content, &notices)
        };
        // The post-compact restore message already carries a recall pack for
        // this query — injecting the per-turn recall too would send largely
        // the same memories twice in one request.
        let content = if restore_carried_recall {
            content
        } else {
            self.inject_noema_memory(content, &query)
        };
        self.turn_blocks_raw(content, abort).await
    }

    /// Detect a git-branch change since the prompt was rendered. Runs `git
    /// rev-parse` off-thread; the tracker baseline is seeded at assembly time.
    async fn check_branch_drift(&self) -> Option<String> {
        let cwd = self.cwd.clone();
        let current =
            tokio::task::spawn_blocking(move || crate::instructions::detect_git_branch(&cwd))
                .await
                .ok()?;
        self.reminders.note_git_branch(current)
    }

    /// Run one turn without dynamic memory injection. This is for internal
    /// helper turns such as vision-model image description, where user memory
    /// would pollute the auxiliary model task.
    pub async fn turn_blocks_raw(
        &self,
        content: Vec<ContentBlock>,
        abort: AbortController,
    ) -> Result<Box<dyn EventStream>, agent::error::AgentError> {
        let mut builder = QueryLoop::builder(self.provider.clone(), self.model.clone())
            .tools(self.tools.clone())
            .permissions(self.permissions.clone())
            .hooks(self.hooks.clone())
            .store(self.store.clone())
            .file_cache(self.file_cache.clone())
            .compact_state(self.compact_state.clone())
            .max_output_tokens(self.max_output_tokens)
            .model_max_tokens(self.model_max_tokens)
            .max_iterations(self.max_iterations)
            .max_api_retries(self.max_api_retries)
            .cwd(self.cwd.clone())
            .auto_compact(true)
            .strict_loop_guard(self.strict_loop_guard)
            .microcompact(self.compact_settings.microcompact())
            .microcompact_protected_tools(
                PROTECTED_MICROCOMPACT_TOOLS
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            )
            .use_prompt_cache(self.prompt_cache)
            .steer(self.steer_rx.clone());
        if let Some(t) = self.temperature {
            builder = builder.temperature(t);
        }
        if let Some(tc) = self.thinking {
            builder = builder.thinking(tc);
        }
        if let Some(e) = self.reasoning_effort.clone() {
            builder = builder.reasoning_effort(e);
        }
        if let Some(store) = &self.session_store {
            builder = builder
                .compact_instructions(crate::compact_memory::COMPACT_MEMORY_INSTRUCTIONS)
                .session_memory(store.clone() as Arc<dyn agent::compact::SessionMemoryStore>);
        }
        if let Some(sys) = &self.system {
            builder = builder.system(sys.clone());
        }
        builder.build().run_blocks(content, abort).await
    }

    /// One-shot post-compaction restoration: when the tracker hook latched a
    /// compaction, push a synthetic user message (recent files re-read from
    /// disk + noema recall pack) into the store BEFORE this turn's user
    /// prompt. Best-effort: any failure just skips that part. Returns `true`
    /// when the injected message carried a recall pack, so the caller can
    /// skip the per-turn recall injection — otherwise the same memories
    /// would land twice in one request.
    fn restore_after_compact(&self, query: &str) -> bool {
        use std::sync::atomic::Ordering;
        if !self.restore_pending.swap(false, Ordering::SeqCst) {
            return false;
        }
        let cfg = &self.compact_settings;
        let files = if cfg.restore_files() {
            let paths = self.recent_files.top(5);
            crate::compact_memory::read_attachments(&paths, 5)
        } else {
            Vec::new()
        };
        let recall = if cfg.recall_after_compact() {
            let goal = self
                .store
                .lock()
                .ok()
                .and_then(|s| crate::compact_memory::latest_summary_goal(&s));
            let recall_query = match goal {
                Some(g) => format!("{g}\n{query}"),
                None => query.to_string(),
            };
            self.noema
                .recall_for_turn(&recall_query, Some(self.cwd.as_path()))
                .ok()
                .flatten()
        } else {
            None
        };
        let pc_config = agent::compact::PostCompactConfig {
            token_budget: cfg.restore_files_budget(),
            ..Default::default()
        };
        let recall_included = recall.is_some();
        let Some((message, note)) = crate::compact_memory::build_restore_message(
            files,
            recall,
            self.ledger.render(),
            &pc_config,
        ) else {
            return false;
        };
        if let Ok(mut store) = self.store.lock() {
            if store.push(message).is_ok() {
                if let Ok(mut n) = self.last_restore_note.lock() {
                    *n = Some(note);
                }
                return recall_included;
            }
        }
        false
    }

    /// Take (and clear) the UI note produced by the last restoration.
    pub fn take_restore_note(&self) -> Option<String> {
        self.last_restore_note
            .lock()
            .ok()
            .and_then(|mut n| n.take())
    }

    fn auto_remember_noema(&self, query: &str) {
        if let Err(err) = self
            .noema
            .auto_remember_from_turn(query, Some(self.cwd.as_path()))
        {
            tracing::debug!(error = %err, "auto memory unavailable");
        }
    }

    fn inject_noema_memory(
        &self,
        mut content: Vec<ContentBlock>,
        query: &str,
    ) -> Vec<ContentBlock> {
        if query.trim().is_empty() {
            return content;
        }
        let Some(memory) = self
            .noema
            .recall_for_turn(query, Some(self.cwd.as_path()))
            .ok()
            .flatten()
        else {
            return content;
        };
        if let Some(ContentBlock::Text { text }) = content
            .iter_mut()
            .find(|block| matches!(block, ContentBlock::Text { .. }))
        {
            *text = format!("{memory}\n\n{text}");
        }
        content
    }

    /// Kick off the post-turn LLM memory-extraction pass on a detached task so
    /// it never adds turn latency. No-op unless `extract_config.enabled` and
    /// memory is on. The transcript slice is captured *synchronously here*
    /// (before the spawn) so a rapid next turn can't race the snapshot. A
    /// failure is logged, never surfaced. Call this from each front-end's
    /// turn-completion site (the engine returns the undrained event stream, so
    /// it can't self-trigger).
    pub fn spawn_post_turn_extraction(self: &Arc<Self>) {
        let Some(slice) = self.capture_extraction_slice() else {
            return;
        };
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            engine.extract_from_slice(slice).await;
        });
    }

    /// Inline (await) variant for callers that own the engine by value and run
    /// turns sequentially (the headless `-p` / REPL paths). Awaits the pass so
    /// the process doesn't exit before the memory write lands.
    pub async fn extract_post_turn_inline(&self) {
        let Some(slice) = self.capture_extraction_slice() else {
            return;
        };
        self.extract_from_slice(slice).await;
    }

    /// Snapshot the transcript and build the extractor input *synchronously*.
    /// Returns `None` when extraction is disabled, memory is off, or there is
    /// nothing to extract (empty user text). Holds the store's std mutex only
    /// for the snapshot — no `.await` while locked, and the snapshot is taken
    /// before any detached task so it reflects the turn that just completed.
    fn capture_extraction_slice(&self) -> Option<String> {
        if !self.extract_config.enabled || !self.noema.is_enabled() {
            return None;
        }
        let cfg = &self.extract_config;
        let (user_text, assistant_text) = {
            let store = self.store.lock().ok()?;
            last_user_assistant_text(&store)
        };
        crate::noema_extract::build_transcript_slice(
            &user_text?,
            assistant_text.as_deref(),
            cfg.scan_assistant,
            cfg.max_input_chars,
        )
    }

    /// The extraction body: run the cheap LLM pass over an already-captured
    /// transcript slice, parse candidates, and submit them through noema's
    /// governance. Best-effort — every failure path logs and returns.
    ///
    /// Uses the tracked one-shot so the extraction call retries transient
    /// failures and its token usage folds into `self.cost` (no more `/cost`
    /// undercount for the per-turn extraction when `autoExtract` is on).
    async fn extract_from_slice(&self, slice: String) {
        let cfg = &self.extract_config;
        let model = cfg.model.clone().unwrap_or_else(|| self.model.clone());
        let abort = AbortController::new();
        let raw = match crate::openpencil::design::llm_oneshot_tracked(
            &self.provider,
            &model,
            crate::noema_extract::EXTRACT_SYSTEM_PROMPT,
            &slice,
            &abort,
            Some(&self.cost),
        )
        .await
        {
            Ok(text) => text,
            Err(err) => {
                tracing::debug!(error = %err, "memory extraction call failed");
                return;
            }
        };

        let parsed = crate::noema_extract::parse_extraction(&raw, cfg.max_memories_per_turn);
        let items = parsed.items;
        if items.is_empty() {
            return;
        }
        #[cfg(feature = "noema")]
        {
            let outcomes = self
                .noema
                .submit_extracted(&items, Some(self.cwd.as_path()));
            let stored = outcomes.iter().filter(|o| o.is_ok()).count();
            tracing::debug!(
                candidates = items.len(),
                submitted = stored,
                degradation_count = parsed.degradation_count,
                "post-turn memory extraction complete"
            );
        }
    }

    pub fn supports_images(&self) -> bool {
        self.provider.capabilities().supports_images
    }
}

fn text_query(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Pull the text of the most recent user message and the most recent assistant
/// message from the store, for post-turn memory extraction. Either may be
/// `None` (e.g. a tool-only turn). Scans from the tail so it reflects the turn
/// that just completed.
fn last_user_assistant_text(store: &MessageStore) -> (Option<String>, Option<String>) {
    use agent::message::Message;
    let mut user = None;
    let mut assistant = None;
    let messages: Vec<&Message> = store.iter().collect();
    for msg in messages.into_iter().rev() {
        match msg {
            Message::User { content, .. } if user.is_none() => {
                let text = text_query(content);
                if !text.trim().is_empty() {
                    user = Some(text);
                }
            }
            Message::Assistant { content, .. } if assistant.is_none() => {
                let text = text_query(content);
                if !text.trim().is_empty() {
                    assistant = Some(text);
                }
            }
            _ => {}
        }
        if user.is_some() && assistant.is_some() {
            break;
        }
    }
    (user, assistant)
}

/// Access policy for tools exposed by an engine assembled for one task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolAccessMode {
    ReadOnly,
    Prompt,
    Auto,
}

/// How a tab's engine obtains its approval gate.
/// Everything needed to assemble a fresh `ZodeEngine`. The TUI keeps one of
/// these so it can spin up an independent engine per session tab and rebuild a
/// tab's engine for a hot model/provider/yolo switch. The approval `queue` is
/// retained even under `--yolo` so toggling yolo back off has a channel to use;
/// each tab's gate is labeled with its id.
#[derive(Clone)]
pub struct EngineTemplate {
    cfg: ZodeConfig,
    /// Live computer-use app policy shared across tabs and engine rebuilds.
    /// Settings replace its contents in place instead of reassembling engines.
    computer_app_policy: Arc<crate::computer::ComputerAppPolicy>,
    /// Exact named-provider selection. The resolved active `ProviderConfig`
    /// alone cannot recover this when two groups expose the same model through
    /// otherwise identical endpoint settings.
    selected_provider_key: Option<String>,
    cwd: PathBuf,
    /// Interactive approval channel (TUI). `None` → always bypass.
    queue: Option<ApprovalQueue>,
    /// Interactive question channel (TUI) for `AskUserQuestion`. `None` → the
    /// tool isn't registered (no UI to answer it).
    question_queue: Option<crate::question::QuestionQueue>,
    approval_policy: ApprovalPolicy,
    /// Plan mode: only read-only tools are registered and the system prompt
    /// directs the agent to research and present a plan, not make changes.
    plan_mode: bool,
    /// Restrict the registry to read-only tools without enabling plan mode or
    /// changing the system prompt.
    read_only_tools: bool,
    /// Optional task-local allow/deny filter used by headless/ACP clients.
    /// Kept on the template so rebuilds cannot silently restore denied tools.
    tool_filter: Option<crate::tool_filter::ToolFilter>,
    sandbox: Option<crate::sandbox::SandboxConfig>,
    date: String,
    /// Process-wide browser session, shared by every tab assembled from this
    /// template — one browser process per zode run, not one per tab.
    pub browser: Arc<BrowserSession>,
    /// Pin the `browser_*` tools of engines assembled from this template to
    /// an explicit target. Extension-task templates pin `Bridge` so
    /// side-panel turns drive the page beside the panel, regardless of the
    /// session-wide `/browser target` selection.
    browser_target_override: Option<BrowserTarget>,
}

fn provider_key_owns_model(cfg: &ZodeConfig, key: &str, model: &str) -> bool {
    cfg.providers.get(key).is_some_and(|entry| {
        entry.models.contains_key(model) || entry.model.as_deref() == Some(model) || key == model
    })
}

impl EngineTemplate {
    pub fn new(
        cfg: ZodeConfig,
        cwd: PathBuf,
        queue: Option<ApprovalQueue>,
        yolo: bool,
        sandbox: Option<crate::sandbox::SandboxConfig>,
        date: String,
    ) -> Self {
        // One process-wide genome shared by every tab and entry path.
        crate::evolution::EvolutionHarness::init_from_config(&cfg);
        let browser = BrowserSession::new(cfg.browser.clone(), Arc::new(ManagedFactory));
        let selected_provider_key = cfg.active_provider_key().map(str::to_string);
        let computer_app_policy = crate::computer::ComputerAppPolicy::from_config(&cfg.computer);
        Self {
            cfg,
            computer_app_policy,
            selected_provider_key,
            cwd,
            queue,
            question_queue: None,
            approval_policy: if yolo {
                ApprovalPolicy::Full
            } else {
                ApprovalPolicy::Request
            },
            plan_mode: false,
            read_only_tools: false,
            tool_filter: None,
            sandbox,
            date,
            browser,
            browser_target_override: None,
        }
    }

    /// Pin engines assembled from this template to an explicit browser
    /// target (see the field doc). Returns the template for chaining.
    pub fn with_browser_target_override(mut self, target: Option<BrowserTarget>) -> Self {
        self.browser_target_override = target;
        self
    }

    /// Wire the interactive question channel (TUI). Carried across reassembly
    /// clones, so `AskUserQuestion` survives provider/model/plugin swaps.
    pub fn with_question_queue(mut self, queue: Option<crate::question::QuestionQueue>) -> Self {
        self.question_queue = queue;
        self
    }

    /// Clone this template with a new base configuration for engines assembled
    /// later, preserving its runtime queues, sandbox, date, and mode flags.
    pub fn with_config(&self, cfg: ZodeConfig) -> Self {
        let mut template = self.clone();
        template.computer_app_policy =
            crate::computer::ComputerAppPolicy::from_config(&cfg.computer);
        template.browser = BrowserSession::new(cfg.browser.clone(), Arc::new(ManagedFactory));
        // `with_config` has no explicit provider-key argument. Preserve the
        // current exact selection while it still owns the replacement config's
        // active model; otherwise derive the best available fallback.
        template.selected_provider_key = cfg
            .provider
            .model
            .as_deref()
            .and_then(|model| {
                self.selected_provider_key
                    .as_deref()
                    .filter(|key| {
                        provider_key_owns_model(&cfg, key, model)
                            && cfg
                                .resolve_named_provider_model(key, model)
                                .is_some_and(|resolved| resolved == cfg.provider)
                    })
                    .map(str::to_string)
            })
            .or_else(|| cfg.active_provider_key().map(str::to_string));
        template.cfg = cfg;
        template
    }

    pub fn computer_app_policy(&self) -> Arc<crate::computer::ComputerAppPolicy> {
        self.computer_app_policy.clone()
    }

    /// Assemble a fresh engine using the template's default cwd and no source
    /// label.
    pub async fn assemble(&self) -> Result<ZodeEngine, CoreError> {
        self.assemble_tab(None, None).await
    }

    /// Assemble a fresh engine for a tab. `cwd_override` lets a resumed session
    /// run in its original directory; `label` tags approval prompts with the
    /// requesting tab's id. The gate is bypass when `yolo` (or no queue), else
    /// a labeled `QueueGate`.
    pub async fn assemble_tab(
        &self,
        cwd_override: Option<PathBuf>,
        label: Option<String>,
    ) -> Result<ZodeEngine, CoreError> {
        self.assemble_tab_with_carry(cwd_override, label, CarryState::default())
            .await
    }

    /// Like [`assemble_tab`] but carrying long-lived session state (cost,
    /// history, bg shells, todos, sub-agents, compaction latches, file
    /// cache) into the rebuilt engine — used by reassembly so a hot-swap
    /// preserves them. See [`ZodeEngine::assemble_with_carry`].
    pub async fn assemble_tab_with_carry(
        &self,
        cwd_override: Option<PathBuf>,
        label: Option<String>,
        carry: CarryState,
    ) -> Result<ZodeEngine, CoreError> {
        let interactive: Arc<dyn ApprovalGate> = match &self.queue {
            Some(q) => Arc::new(QueueGate::with_label(q.clone(), label.clone())),
            None => Arc::new(BypassGate),
        };
        let gate = gate_for_policy(self.approval_policy, interactive);
        // AskUserQuestion is registered only when a UI question channel exists.
        let question_tool: Option<Arc<dyn Tool>> = self.question_queue.as_ref().map(|q| {
            Arc::new(crate::question::AskUserQuestionTool::new(
                q.clone(),
                label.clone(),
            )) as Arc<dyn Tool>
        });
        // Reuse the tab label for consent routing, exactly like AskUserQuestionTool.
        let op_consent: Option<Arc<dyn crate::openpencil::Consent>> =
            self.question_queue.as_ref().map(|q| {
                Arc::new(crate::openpencil::tools::QueueConsent::new(
                    q.clone(),
                    label.clone(),
                )) as Arc<dyn crate::openpencil::Consent>
            });
        let cwd = cwd_override.unwrap_or_else(|| self.cwd.clone());
        // Rebase the sandbox onto this tab's cwd: a resumed session can run in a
        // different repo, and the sandbox must confine to THAT directory (its
        // writable roots + .git/.zode carveouts), not the launch cwd.
        let sandbox = self.sandbox.as_ref().map(|sb| sb.clone().with_cwd(&cwd));
        ZodeEngine::assemble_with_carry_and_access(
            &self.cfg,
            self.provider_scope(),
            cwd,
            gate,
            sandbox,
            &self.date,
            question_tool,
            op_consent,
            self.plan_mode,
            self.read_only_tools,
            Some(self.browser.clone()),
            self.browser_target_override.clone(),
            self.computer_app_policy.clone(),
            carry,
            self.tool_filter.as_ref(),
            None,
        )
        .await
    }

    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    /// Bind approval requests from `source` to the active turn. Cloned and
    /// reconfigured templates share the queue's registry.
    pub fn bind_approval_turn(&self, source: &str, turn_id: u64) {
        if let Some(queue) = &self.queue {
            queue.bind_turn(source, turn_id);
        }
    }

    /// Bind approval requests from `source` to a local operation. This is a
    /// distinct owner domain from agent turns even when their ids are equal.
    pub fn bind_approval_local_operation(&self, source: &str, local_op_id: u64) {
        if let Some(queue) = &self.queue {
            queue.bind_local_operation(source, local_op_id);
        }
    }

    /// Clear an approval binding only if it still belongs to `expected`.
    pub fn clear_approval_turn_if(&self, source: &str, expected: u64) {
        if let Some(queue) = &self.queue {
            queue.clear_turn_if(source, expected);
        }
    }

    /// Clear a local-operation approval binding only for the exact generation.
    pub fn clear_approval_local_operation_if(&self, source: &str, expected: u64) {
        if let Some(queue) = &self.queue {
            queue.clear_local_operation_if(source, expected);
        }
    }

    /// Remove approval turn ownership for a source that no longer exists.
    pub fn remove_approval_source(&self, source: &str) {
        if let Some(queue) = &self.queue {
            queue.remove_source(source);
        }
    }

    pub fn model(&self) -> Option<&str> {
        self.cfg.provider.model.as_deref()
    }

    fn provider_scope(&self) -> Option<&str> {
        self.selected_provider_key
            .as_deref()
            .filter(|key| {
                self.cfg
                    .provider
                    .model
                    .as_deref()
                    .is_some_and(|model| provider_key_owns_model(&self.cfg, key, model))
            })
            .or_else(|| self.cfg.active_provider_key())
    }

    pub fn images(&self) -> &crate::config::ImagesConfig {
        &self.cfg.images
    }

    pub fn provider_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.cfg.providers.keys().cloned().collect();
        names.sort();
        names
    }

    /// Named providers that can actually accept image input. For multi-model
    /// provider groups, any image-capable model makes the provider eligible;
    /// the vision path will select that model instead of blindly taking the
    /// group's first (often text-only) model.
    pub fn vision_provider_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .cfg
            .providers
            .keys()
            .filter(|name| self.resolve_vision_provider(name).is_some())
            .cloned()
            .collect();
        names.sort();
        names
    }

    pub fn model_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(model) = self.cfg.provider.model.as_deref() {
            out.push(model.to_string());
        }

        // Every provider entry contributes its default `model` plus any models
        // listed under its `models` map (multi-model providers).
        let mut provider_models: Vec<String> = Vec::new();
        for p in self.cfg.providers.values() {
            if let Some(model) = p.model.as_deref() {
                provider_models.push(model.to_string());
            }
            provider_models.extend(p.models.keys().cloned());
        }
        provider_models.retain(|model| !out.iter().any(|existing| existing == model));
        provider_models.sort();
        provider_models.dedup();
        out.extend(provider_models);
        out
    }

    /// Read the resolved active provider (test-only assertion helper).
    #[cfg(test)]
    pub(crate) fn active_provider(&self) -> &crate::config::ProviderConfig {
        &self.cfg.provider
    }

    pub fn yolo(&self) -> bool {
        self.approval_policy == ApprovalPolicy::Full
    }

    pub fn approval_policy(&self) -> ApprovalPolicy {
        self.approval_policy
    }

    pub fn plan_mode(&self) -> bool {
        self.plan_mode
    }

    pub fn tool_access(&self) -> ToolAccessMode {
        if self.read_only_tools {
            ToolAccessMode::ReadOnly
        } else if self.yolo() {
            ToolAccessMode::Auto
        } else {
            ToolAccessMode::Prompt
        }
    }

    /// Clone with a task-local tool access policy. Read-only access filters
    /// the registry independently from plan mode; prompt and auto select the
    /// existing queue and bypass gate paths respectively.
    pub fn with_tool_access(&self, access: ToolAccessMode) -> Self {
        let mut t = self.clone();
        t.read_only_tools = matches!(access, ToolAccessMode::ReadOnly);
        t.approval_policy = if matches!(access, ToolAccessMode::Auto) {
            ApprovalPolicy::Full
        } else {
            ApprovalPolicy::Request
        };
        t
    }

    /// Clone with a task-local tool selection. The filter survives provider,
    /// model, sandbox, and plugin reassembly.
    pub fn with_tool_filter(&self, filter: Option<crate::tool_filter::ToolFilter>) -> Self {
        let mut template = self.clone();
        template.tool_filter = filter;
        template
    }

    /// Clone with plan mode toggled (for `/plan`). Read-only tools only + a
    /// plan-mode system prompt; carried across reassembly clones.
    pub fn with_plan_mode(&self, plan_mode: bool) -> Self {
        let mut t = self.clone();
        t.plan_mode = plan_mode;
        t
    }

    /// Clone with the model overridden (for `/model <id>`). When the model
    /// belongs to a configured provider (its map key, its `model`, or its
    /// `models` map), the active provider adopts that provider's shared
    /// credentials and the per-model overrides — so switching to another
    /// provider's model "just works" without re-entering the API key. An
    /// unknown model is simply set on the current active provider.
    pub fn with_model(&self, model: String) -> Self {
        let mut t = self.clone();
        // When several provider groups expose the same wire model id, keep an
        // explicitly selected provider instead of letting the generic lookup
        // rebound the model to the first group. This is especially important
        // for provider-scoped catalog capabilities (one endpoint may support
        // image input while another does not).
        let preferred_key = t
            .selected_provider_key
            .clone()
            .or_else(|| t.cfg.active_provider_key().map(str::to_string))
            .filter(|key| provider_key_owns_model(&t.cfg, key, &model));
        if let Some((key, resolved)) = preferred_key.and_then(|key| {
            t.cfg
                .resolve_named_provider_model(&key, &model)
                .map(|provider| (key, provider))
        }) {
            t.cfg.provider = resolved;
            t.selected_provider_key = Some(key);
        } else if let Some(resolved) = t.cfg.resolve_model_provider(&model) {
            t.cfg.provider = resolved;
            t.selected_provider_key = t.cfg.active_provider_key().map(str::to_string);
        } else {
            // Unknown model on the current provider's credentials: drop the
            // previous model's per-model overrides so the new model resolves
            // its own context window / output cap / prices instead of
            // inheriting stale values (the status-bar % ctx denominator in
            // particular must follow the new model's real max context).
            t.cfg.provider.clear_model_overrides();
            t.cfg.provider.model = Some(model);
            t.selected_provider_key = t.cfg.active_provider_key().map(str::to_string);
        }
        t
    }

    /// Clone with yolo toggled (for `/yolo` and the settings mode switch).
    pub fn with_yolo(&self, yolo: bool) -> Self {
        let mut t = self.clone();
        // `/yolo` is the legacy normal-tool access switch. Clear a previous
        // task-local read-only override so the result remains one of the three
        // explicit access modes instead of an unrepresentable read-only+yolo
        // hybrid. Plan mode remains independent and can still filter tools.
        t.read_only_tools = false;
        t.approval_policy = if yolo {
            ApprovalPolicy::Full
        } else {
            ApprovalPolicy::Request
        };
        t
    }

    /// Clone with the session approval policy replaced.
    pub fn with_approval_policy(&self, policy: ApprovalPolicy) -> Self {
        let mut t = self.clone();
        t.approval_policy = policy;
        t
    }

    /// The current sandbox config (for the `/sandbox` command to show + toggle).
    /// The persisted `sandbox` config section. Runtime `/sandbox` toggles use
    /// it to rebuild a config with the SAME writable roots / temp policy /
    /// strict-read as startup, instead of bare defaults.
    pub fn sandbox_settings(&self) -> &crate::config::SandboxSettings {
        &self.cfg.sandbox
    }

    pub fn sandbox(&self) -> Option<&crate::sandbox::SandboxConfig> {
        self.sandbox.as_ref()
    }

    /// Whether assembling for `model` NOW would select the lite profile —
    /// explicit config, learned runtime verdicts, and the name heuristic all
    /// consulted. The TUI compares this against the running engine's
    /// `lite_profile` to apply a mid-session learned verdict via reassembly.
    pub fn would_be_lite(&self, model: &str) -> bool {
        matches!(
            crate::config::model_profile(&self.cfg.provider, model),
            crate::config::ModelProfile::Lite
        )
    }

    /// Clone with the sandbox replaced (for runtime `/sandbox` toggles). The
    /// next `reassemble_active` re-wraps Bash/BashRun accordingly.
    pub fn with_sandbox(&self, sandbox: Option<crate::sandbox::SandboxConfig>) -> Self {
        let mut t = self.clone();
        t.sandbox = sandbox;
        t
    }

    /// Effective permission rules carried by this template.
    pub fn permissions(&self) -> &crate::config::PermissionsConfig {
        &self.cfg.permissions
    }

    /// Clone with the permission rules replaced. Desktop sessions use this to
    /// isolate each workspace's merged global/project/state policy instead of
    /// inheriting the launch workspace's rules.
    pub fn with_permissions(&self, permissions: crate::config::PermissionsConfig) -> Self {
        let mut t = self.clone();
        t.cfg.permissions = permissions;
        t
    }

    /// Clone with a named provider selected (for the settings provider switch).
    /// `None` if the name isn't in `cfg.providers`. A multi-model provider (no
    /// top-level `model`, several under `models`) defaults to its first listed
    /// model with that model's override applied, and the active provider never
    /// carries the `models` map.
    pub fn with_provider(&self, name: &str) -> Option<Self> {
        let provider = self.cfg.resolve_named_provider(name)?;
        let mut t = self.clone();
        t.cfg.provider = provider;
        t.selected_provider_key = Some(name.to_string());
        Some(t)
    }

    /// Select a named provider for image description. When the provider groups
    /// several models, prefer the first model whose explicit/config-catalog
    /// capability accepts images. If none qualifies, retain the normal default
    /// so the existing submission-time check can return the precise
    /// "does not declare image support" error for stale/manual configs.
    pub fn with_vision_provider(&self, name: &str) -> Option<Self> {
        let mut t = self.with_provider(name)?;
        if let Some(provider) = self.resolve_vision_provider(name) {
            t.cfg.provider = provider;
        } else if t.model().is_none() {
            return None;
        }
        Some(t)
    }

    fn resolve_vision_provider(&self, name: &str) -> Option<crate::config::ProviderConfig> {
        self.resolve_vision_provider_with_catalog(name, cached_catalog())
    }

    fn resolve_vision_provider_with_catalog(
        &self,
        name: &str,
        catalog: &crate::Catalog,
    ) -> Option<crate::config::ProviderConfig> {
        let entry = self.cfg.providers.get(name)?;
        let mut models = Vec::new();
        if let Some(model) = entry.model.clone() {
            models.push(model);
        }
        for model in entry.models.keys() {
            if !models.contains(model) {
                models.push(model.clone());
            }
        }

        if models.is_empty() {
            // Image description still needs a concrete model id. A provider
            // transport may advertise image support by default (Anthropic in
            // particular), but assembling it without a model can only fail.
            return None;
        }

        models.into_iter().find_map(|model| {
            let provider = self.cfg.resolve_named_provider_model(name, &model)?;
            effective_provider_supports_images(&provider, Some(name), catalog).then_some(provider)
        })
    }

    /// The `providers`-map key that owns the active model — its `models` map
    /// contains it, its `model` equals it, or it is keyed by it. `None` when the
    /// active model isn't part of any configured group. Used to display
    /// "model(provider)" in the status bar.
    pub fn active_provider_name(&self) -> Option<String> {
        self.provider_scope().map(str::to_string)
    }

    /// Clone with the `providers` map replaced — keeps `active_provider_name`
    /// accurate after `/connect` adds a new group during the session.
    pub fn with_providers_map(
        &self,
        providers: indexmap::IndexMap<String, crate::config::ProviderConfig>,
    ) -> Self {
        let mut t = self.clone();
        t.cfg.providers = providers;
        t.selected_provider_key = t
            .cfg
            .provider
            .model
            .as_deref()
            .and_then(|model| {
                self.selected_provider_key
                    .as_deref()
                    .filter(|key| {
                        provider_key_owns_model(&t.cfg, key, model)
                            && t.cfg
                                .resolve_named_provider_model(key, model)
                                .is_some_and(|resolved| resolved == t.cfg.provider)
                    })
                    .map(str::to_string)
            })
            .or_else(|| t.cfg.active_provider_key().map(str::to_string));
        t
    }

    /// Variant used by `/connect`, which knows the exact group key before the
    /// freshly saved providers map is installed on the template.
    pub fn with_provider_config_for_key(
        &self,
        provider: crate::config::ProviderConfig,
        provider_key: String,
    ) -> Self {
        let mut t = self.clone();
        t.cfg.provider = provider;
        t.selected_provider_key = Some(provider_key);
        t
    }

    /// Clone with the active provider replaced by a complete provider config
    /// (for `/connect`, which writes a fresh provider into the global config).
    pub fn with_provider_config(&self, provider: crate::config::ProviderConfig) -> Self {
        let mut t = self.clone();
        t.cfg.provider = provider;
        t.selected_provider_key = t
            .cfg
            .provider
            .model
            .as_deref()
            .and_then(|model| {
                self.selected_provider_key
                    .as_deref()
                    .filter(|key| {
                        provider_key_owns_model(&t.cfg, key, model)
                            && t.cfg
                                .resolve_named_provider_model(key, model)
                                .is_some_and(|resolved| resolved == t.cfg.provider)
                    })
                    .map(str::to_string)
            })
            .or_else(|| t.cfg.active_provider_key().map(str::to_string));
        t
    }

    pub fn with_images_config(&self, images: crate::config::ImagesConfig) -> Self {
        let mut t = self.clone();
        t.cfg.images = images;
        t
    }

    /// Clone with browser control enabled/disabled while retaining the shared
    /// browser session. Reassembly uses the config value to register or omit
    /// browser tools; the shared session flag is synced only after the
    /// reassembly lands (`sync_browser_session_enabled`), so a failed rebuild
    /// never leaves the `/browser` panel claiming a state the tools don't have.
    pub fn with_browser_enabled(&self, enabled: bool) -> Self {
        let mut t = self.clone();
        t.cfg.browser.enabled = Some(enabled);
        t
    }

    /// Align the shared browser session's live panel flag with this template's
    /// config. Called when a template-replacing reassembly completes.
    pub fn sync_browser_session_enabled(&self) {
        self.browser.set_enabled(self.cfg.browser.enabled());
    }

    /// Clone with the disabled-plugin set replaced (for the `/plugin` picker,
    /// which reassembles so the new tool/MCP/skill/LSP set takes effect live).
    pub fn with_plugins_disabled(&self, disabled: Vec<String>) -> Self {
        let mut t = self.clone();
        t.cfg.plugins.disabled = disabled;
        t
    }

    /// Clone with the plugin enable/disable set re-read from disk (`/reload-plugins`).
    /// Re-loads the effective config (global ⊕ project) for `cwd` — the active
    /// tab's working directory, which may differ from the template's launch cwd —
    /// and adopts its `plugins.disabled`; all other in-session state is preserved.
    /// Errors propagate so the caller can tell the user the reload failed.
    pub fn reload_plugins_from_disk(&self, cwd: &std::path::Path) -> Result<Self, CoreError> {
        let fresh = crate::config::ConfigManager::load(cwd)?;
        Ok(self.with_plugins_disabled(fresh.plugins.disabled))
    }

    /// Re-read only the external-agent configuration after an explicit
    /// `/external-agents discover`, preserving every other in-session choice.
    pub fn reload_external_agents_from_disk(
        &self,
        cwd: &std::path::Path,
    ) -> Result<Self, CoreError> {
        let fresh = crate::config::ConfigManager::load(cwd)?;
        let mut t = self.clone();
        t.cfg.external_agents = fresh.external_agents;
        Ok(t)
    }

    /// The persistent goal injected into the system prompt (`/goal`).
    pub fn goal(&self) -> Option<&str> {
        self.cfg.goal.as_deref().filter(|g| !g.trim().is_empty())
    }

    /// Clone with the goal set/cleared (`/goal [text]`). Empty → cleared.
    pub fn with_goal(&self, goal: Option<String>) -> Self {
        let mut t = self.clone();
        t.cfg.goal = goal.filter(|g| !g.trim().is_empty());
        t
    }

    /// Apply a model change to an idle engine without rebuilding tools, MCP, or
    /// LSP state. This is the fast path for `/model`: the main conversation
    /// uses the new provider/model immediately, while tool topology remains the
    /// same until a setting that actually changes tools triggers reassembly.
    pub fn hot_swap_model(
        &self,
        engine: &mut ZodeEngine,
        model: String,
    ) -> Result<Self, CoreError> {
        let template = self.with_model(model);
        let active_provider_key = template.provider_scope();
        let provider_cfg = resolve_provider_capabilities(
            &template.cfg.provider,
            active_provider_key,
            cached_catalog(),
        );
        let provider = build_provider(&provider_cfg)?;
        let model = template
            .cfg
            .provider
            .model
            .clone()
            .ok_or_else(|| CoreError::Other("no model set in config".into()))?;
        let context_window = resolve_context_window(
            &template.cfg.provider,
            template.cfg.context_window,
            active_provider_key,
            cached_catalog(),
        );
        let max_output_tokens = resolve_max_output(
            &template.cfg.provider,
            template.cfg.max_output_tokens,
            active_provider_key,
            cached_catalog(),
            context_window,
        );
        let system = template.runtime_system_for_engine(engine, &model);
        // Re-derive the /effort knobs for the NEW provider — same inputs and
        // same precedence as `assemble` (see `map_effort`). Without this the
        // engine keeps whatever thinking/reasoning_effort the OLD provider
        // resolved to, which is wrong (and unsafe) once the provider kind
        // changes: e.g. swapping from an Anthropic-capable provider to an
        // OpenAI-compat one must drop a stale thinking budget that the new
        // provider would never accept.
        let (thinking, reasoning_effort) = map_effort(
            template.cfg.effort.as_deref(),
            provider.capabilities().supports_thinking,
            template.cfg.provider.reasoning.unwrap_or(false),
        );

        engine.provider = provider;
        engine.model = model.clone();
        engine.model_max_tokens = context_window;
        engine.max_output_tokens = max_output_tokens;
        // Same derivation as `assemble`, against the engine's (unchanged)
        // profile — the host forces a full reassembly when the swap crosses
        // the standard↔lite boundary, so `lite_profile` is accurate here.
        engine.pre_turn_compact_percent = {
            let pct = template
                .cfg
                .compact
                .auto_compact_percent()
                .unwrap_or(PRE_TURN_COMPACT_PERCENT);
            if engine.lite_profile {
                pct.min(LITE_PRE_TURN_COMPACT_PERCENT)
            } else {
                pct
            }
        };
        engine
            .model_runtime
            .update(engine.provider.clone(), model.clone());
        // Retarget cost to the new model IN PLACE so the accumulated session
        // total survives the swap (was: replaced with a fresh $0 tracker).
        engine.cost.set_model(model);
        engine.system = Some(system);
        engine.thinking = thinking;
        engine.reasoning_effort = reasoning_effort;
        Ok(template)
    }

    /// Apply a goal change by rebuilding only the system prompt for the existing
    /// engine. The goal tool is always registered, so no tool reassembly is
    /// needed for `/goal`.
    pub fn hot_swap_goal(&self, engine: &mut ZodeEngine, goal: Option<String>) -> Self {
        let template = self.with_goal(goal);
        engine.system = Some(template.runtime_system_for_engine(engine, &engine.model));
        template
    }

    fn runtime_system_for_engine(&self, engine: &ZodeEngine, model: &str) -> String {
        let sandbox = self
            .sandbox
            .as_ref()
            .map(|sb| sb.clone().with_cwd(&engine.cwd));
        let workflow_defs = crate::workflows::load_workflow_defs(&engine.cwd);
        // Sync hot-swap path (user-triggered, off the startup critical path).
        // Reuse the SESSION-START branch when the engine carries one: baking
        // the current branch here would rewrite the provider-cached prompt
        // prefix on every /goal after a branch switch — drift reaches the
        // model via the per-turn reminder instead. Seed-only: a tracker that
        // already advanced its baseline to a reported drift must not be
        // dragged back to the baked branch (that re-fires the same notice
        // after every hot-swap).
        let git_branch = match engine.session_git_branch.clone() {
            Some(session_branch) => session_branch,
            None => crate::instructions::detect_git_branch(&engine.cwd),
        };
        engine.reminders.seed_git_branch(git_branch.clone());
        render_runtime_system_prompt(
            &self.cfg,
            &engine.cwd,
            &self.date,
            &sandbox,
            self.plan_mode,
            self.question_queue.is_some(),
            engine.tools.get("TodoWrite").is_some(),
            engine.tools.get("RunCheck").is_some(),
            engine.tools.get("Skill").is_some(),
            model,
            &engine.skills,
            &engine.agent_types,
            &workflow_defs,
            &engine.lsp.as_ref().map(|m| m.langs()).unwrap_or_default(),
            Some(git_branch),
        )
    }

    /// The effort level ("low" | "medium" | "high") (`/effort`).
    pub fn effort(&self) -> Option<&str> {
        self.cfg.effort.as_deref()
    }

    /// Clone with the effort level set/cleared (`/effort [level]`).
    pub fn with_effort(&self, effort: Option<String>) -> Self {
        let mut t = self.clone();
        t.cfg.effort = effort;
        t
    }

    /// Whether the chat shows thinking/reasoning output (`/thinking`). Default on.
    pub fn show_thinking(&self) -> bool {
        self.cfg.show_thinking.unwrap_or(true)
    }

    /// Whether the chat shows tool-call detail (`/tool-details`). Default on.
    pub fn show_tool_details(&self) -> bool {
        self.cfg.show_tool_details.unwrap_or(true)
    }

    /// The configured UI language code (`language` in config / Settings).
    pub fn language(&self) -> Option<&str> {
        self.cfg.language.as_deref()
    }

    /// Whether the TUI captures mouse events (`mouseCapture` in config).
    /// Default ON (wheel scroll + in-app selection); `false` hands the mouse
    /// back to the terminal for native selection + its own ⌘C.
    pub fn mouse_capture(&self) -> bool {
        self.cfg.mouse_capture_enabled()
    }

    /// Effective unattended-turn watchdog policy. Kept on the template so
    /// model/provider reassembly cannot silently change a running app's policy.
    pub fn background_watchdog(&self) -> &crate::config::BackgroundWatchdogConfig {
        &self.cfg.background_watchdog
    }

    /// Whether autonomous orchestration is on (`/orchestration`). Default ON
    /// (unset → enabled); toggle off via Settings / `/orchestration`.
    pub fn autonomous_orchestration(&self) -> bool {
        self.cfg.autonomous_orchestration.unwrap_or(true)
    }

    /// Clone with autonomous orchestration toggled.
    pub fn with_autonomous_orchestration(&self, on: bool) -> Self {
        let mut t = self.clone();
        t.cfg.autonomous_orchestration = Some(on);
        t
    }

    /// Human-readable permission rules (`/permissions`): allow / ask / deny.
    pub fn permissions_summary(&self) -> Vec<String> {
        let p = &self.cfg.permissions;
        let mut out = Vec::new();
        let mut section = |label: &str, rules: &[String]| {
            if rules.is_empty() {
                out.push(format!("{label}: (none)"));
            } else {
                out.push(format!("{label}: {}", rules.join(", ")));
            }
        };
        section("allow", &p.allow);
        section("ask", &p.ask);
        section("deny", &p.deny);
        for rule in &p.rules {
            out.push(format!(
                "{:?}: {} {}",
                rule.behavior,
                rule.tool,
                serde_json::to_string(&rule.matcher).unwrap_or_default()
            ));
        }
        out
    }

    /// Configured hooks (`/hooks`), read fresh from disk (global ⊕ project).
    pub fn hooks_summary(&self) -> Vec<String> {
        crate::hooks_config::load_hook_entries(&self.cwd)
            .iter()
            .map(|e| match &e.tool {
                Some(tool) => format!("{} [{}] → {}", e.event, tool, e.script),
                None => format!("{} → {}", e.event, e.script),
            })
            .collect()
    }
}

/// The sub-agent types the Task tool can spawn (`/agents`): (name, summary).
pub fn agent_types() -> &'static [(&'static str, &'static str)] {
    crate::task_factory::ZodeTaskFactory::AGENT_TYPES
}

/// Re-register only the tools whose plugin group is enabled. Tools outside any
/// group (Skill, ToolSearch, MCP tools) are always kept.
fn filter_enabled_tools(src: ToolRegistry, plugins: &PluginManager) -> ToolRegistry {
    let mut out = ToolRegistry::new();
    for tool in src.list() {
        if plugins.tool_enabled(tool.name()) {
            out.register(tool);
        }
    }
    out
}

/// Keep only read-only tools (plan mode). Mutating/destructive tools — file
/// writes/edits, shell, git mutations, sub-agents — are dropped so the agent
/// can research but not change anything until the plan is approved.
fn filter_read_only(src: ToolRegistry) -> ToolRegistry {
    let mut out = ToolRegistry::new();
    for tool in src.list() {
        if matches!(tool.safety_class(), SafetyClass::ReadOnly) {
            out.register(tool);
        }
    }
    out
}

/// Tools whose unmatched calls should auto-allow: those with a scoped `ask`
/// rule that would otherwise run ungated — read-only, or in the user's real
/// `permissions.allow`. `user_allow` must be `cfg.permissions.allow`, NOT the
/// browser-padded `mutating_allow`: browser tools are force-gated and must
/// keep prompting even when a scoped ask rule is added.
fn compute_pass_unmatched(
    tools: &ToolRegistry,
    scoped_ask: &std::collections::BTreeSet<String>,
    user_allow: &[String],
) -> std::collections::BTreeSet<String> {
    tools
        .list()
        .into_iter()
        .filter(|tool| {
            scoped_ask.contains(tool.name())
                && (matches!(tool.safety_class(), SafetyClass::ReadOnly)
                    || user_allow.iter().any(|allow| allow == tool.name()))
        })
        .map(|tool| tool.name().to_string())
        .collect()
}

/// Re-register every tool, wrapping mutating/destructive ones in a
/// PermissionGatedTool. Read-only tools pass through unwrapped.
/// Gate every mutating tool behind the approval gate, EXCEPT those the user
/// has permanently allowed (`permissions.allow` — e.g. a persisted
/// "allow always" decision), which run un-prompted. Hard-deny rules are
/// enforced separately by the `PermissionManager`, so an allowed-but-denied
/// tool is still blocked.
fn wrap_mutating_tools(
    src: ToolRegistry,
    gate: &Arc<dyn ApprovalGate>,
    allow: &[String],
    ask: &[String],
    self_gated: &[&str],
) -> ToolRegistry {
    let mut out = ToolRegistry::new();
    for tool in src.list() {
        // Self-gated tools implement their own route-aware approval (spec
        // ADR-4) and are never wrapped here — not even by `ask`, which they
        // absorb internally. Checked BEFORE force_ask on purpose: the
        // mutating-allow list alone cannot skip an `ask` hit.
        if self_gated.iter().any(|n| *n == tool.name()) {
            out.register(tool);
            continue;
        }
        // browser_upload performs canonical-path preflight before its own
        // per-call approval and must never be wrapped by a gate outside that
        // validation boundary.
        if tool.name() == "BrowserUpload" {
            out.register(tool);
            continue;
        }
        // `ask` wins over everything: a tool the user explicitly wants to be
        // prompted on is gated even if it's read-only or in `allow`. This is
        // how a user forces confirmation on a normally auto-allowed tool or
        // overrides a broad allow rule.
        let force_ask = ask.iter().any(|a| a == tool.name());
        let auto_allowed = !force_ask && allow.iter().any(|a| a == tool.name());
        let read_only = matches!(tool.safety_class(), SafetyClass::ReadOnly);
        if !force_ask && (read_only || auto_allowed) {
            out.register(tool);
        } else {
            out.register(Arc::new(PermissionGatedTool::new(tool, gate.clone())));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::{Approval, ApprovalGate, BypassGate};
    use crate::config::{ProviderConfig, ProviderKind, ZodeConfig};

    #[derive(Debug)]
    struct DenyGate;
    #[async_trait::async_trait]
    impl ApprovalGate for DenyGate {
        async fn approve(&self, _tool: &str, _input: &serde_json::Value) -> Approval {
            Approval::Deny
        }
    }

    #[derive(Debug)]
    struct RoTool(&'static str);
    #[async_trait::async_trait]
    impl Tool for RoTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "read-only test tool"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn safety_class(&self) -> SafetyClass {
            SafetyClass::ReadOnly
        }
        async fn call(
            &self,
            _ctx: &agent::tool::ToolUseContext,
            _input: serde_json::Value,
        ) -> Result<serde_json::Value, agent::error::AgentError> {
            Ok(serde_json::json!({"ran": true}))
        }
    }

    #[derive(Debug)]
    struct RwTool(&'static str);
    #[async_trait::async_trait]
    impl Tool for RwTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "mutating test tool"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn safety_class(&self) -> SafetyClass {
            SafetyClass::Mutating
        }
        async fn call(
            &self,
            _ctx: &agent::tool::ToolUseContext,
            _input: serde_json::Value,
        ) -> Result<serde_json::Value, agent::error::AgentError> {
            Ok(serde_json::json!({"ran": true}))
        }
    }

    #[test]
    fn pass_unmatched_excludes_force_gated_mutating_tools() {
        // A mutating tool (e.g. browser_eval) that is force-gated but appears
        // in the double-gate marker list must NOT be treated as "runs
        // ungated": a scoped ask rule on it must keep prompting non-matching
        // calls, never auto-allow them.
        let mut src = ToolRegistry::new();
        src.register(Arc::new(RwTool("BrowserEval")));
        src.register(Arc::new(RoTool("FileRead")));
        let scoped_ask =
            std::collections::BTreeSet::from(["BrowserEval".to_string(), "FileRead".to_string()]);
        // user_allow is the real permissions.allow — browser_eval is NOT in it
        // (it only lives in the browser double-gate marker list).
        let pass = compute_pass_unmatched(&src, &scoped_ask, &[]);
        assert!(
            !pass.contains("BrowserEval"),
            "force-gated mutating tool must not auto-allow unmatched calls"
        );
        // A read-only tool with a scoped ask rule still auto-allows unmatched.
        assert!(pass.contains("FileRead"));
        // A genuinely allow-listed mutating tool does auto-allow (it would run
        // unprompted anyway).
        let pass_allowed = compute_pass_unmatched(&src, &scoped_ask, &["BrowserEval".to_string()]);
        assert!(pass_allowed.contains("BrowserEval"));
    }

    #[tokio::test]
    async fn ask_forces_gate_on_a_read_only_tool() {
        // A read-only tool would normally bypass the gate. Listing it in
        // `ask` must force it through — proven by a deny gate turning its
        // call into an error, while a sibling read-only tool NOT in `ask`
        // still runs.
        let gate: Arc<dyn ApprovalGate> = Arc::new(DenyGate);
        let mut src = ToolRegistry::new();
        src.register(Arc::new(RoTool("Peek")));
        src.register(Arc::new(RoTool("Glance")));
        let out = wrap_mutating_tools(src, &gate, &[], &["Peek".to_string()], &[]);
        let ctx = agent::tool::ToolUseContext::new(std::env::temp_dir());

        let peek = out.get("Peek").unwrap();
        assert!(
            peek.call(&ctx, serde_json::json!({})).await.is_err(),
            "ask-listed read-only tool must be gated (deny → error)"
        );
        let glance = out.get("Glance").unwrap();
        assert!(
            glance.call(&ctx, serde_json::json!({})).await.is_ok(),
            "a read-only tool not in ask still bypasses the gate"
        );
    }

    #[tokio::test]
    async fn ask_overrides_allow() {
        // `ask` beats `allow`: a tool in both is still prompted.
        let gate: Arc<dyn ApprovalGate> = Arc::new(DenyGate);
        let mut src = ToolRegistry::new();
        src.register(Arc::new(RoTool("Edit")));
        let out = wrap_mutating_tools(
            src,
            &gate,
            &["Edit".to_string()],
            &["Edit".to_string()],
            &[],
        );
        let ctx = agent::tool::ToolUseContext::new(std::env::temp_dir());
        assert!(
            out.get("Edit")
                .unwrap()
                .call(&ctx, serde_json::json!({}))
                .await
                .is_err(),
            "ask must override allow"
        );
    }

    #[test]
    fn sandbox_prompt_note_tells_model_the_policy() {
        use crate::sandbox::{SandboxConfig, SandboxMode};
        // OFF: explicitly tells the model writes are unconfined and to retry.
        let off = sandbox_prompt_note(&None);
        assert!(off.contains("OFF"));
        assert!(off.to_uppercase().contains("RETRY"), "{off}");
        assert!(off.contains("ANYWHERE"));
        // workspace-write: says writes confined + how to escape.
        if let Ok(ww) = SandboxConfig::new(
            std::path::Path::new("/tmp"),
            SandboxMode::WorkspaceWrite,
            false,
            &[],
        ) {
            let note = sandbox_prompt_note(&Some(ww));
            assert!(note.contains("workspace-write"));
            // The canonical escape flag is advertised (not the legacy boolean),
            // and a blocked write must steer the model to the escalation prompt
            // rather than to retries / shell workarounds.
            assert!(note.contains("require_escalated"), "{note}");
            assert!(!note.contains("dangerouslyDisableSandbox"), "{note}");
            assert!(note.contains("do NOT retry"), "{note}");
            assert!(note.contains("DENIED"), "network denied by default: {note}");
        }
    }

    #[test]
    fn sandbox_prompt_note_names_tmp_only_when_writable() {
        use crate::sandbox::{SandboxConfig, SandboxMode};
        let Ok(ww) = SandboxConfig::new(
            std::path::Path::new("/x"),
            SandboxMode::WorkspaceWrite,
            false,
            &[],
        ) else {
            return; // unsupported OS
        };
        // /tmp is writable by default — the model must be told exactly that.
        let note = sandbox_prompt_note(&Some(ww.clone()));
        assert!(note.contains("/tmp"), "{note}");
        // Excluded → the note must not advertise /tmp as writable.
        let note = sandbox_prompt_note(&Some(ww.with_temp_policy(true, true)));
        assert!(!note.contains("+ /tmp"), "{note}");
    }

    #[test]
    fn effort_maps_to_thinking_and_reasoning_effort() {
        use crate::engine::map_effort;
        // Anthropic-style provider: high effort enables a thinking budget,
        // and the effort string now rides along too so the vendor adaptive
        // path can emit output_config.effort.
        let (thinking, effort) = map_effort(Some("high"), true, false);
        assert_eq!(thinking.map(|t| t.max_tokens), Some(8192));
        assert_eq!(effort.as_deref(), Some("high"));
        // OpenAI-compat with reasoning opt-in: effort string is forwarded.
        let (thinking, effort) = map_effort(Some("low"), false, true);
        assert!(thinking.is_none());
        assert_eq!(effort.as_deref(), Some("low"));
        // OpenAI-compat opt-in now also forwards an explicit "medium".
        assert_eq!(
            map_effort(Some("medium"), false, true).1.as_deref(),
            Some("medium")
        );
        // medium on a thinking-capable provider gets the half budget — an
        // explicit /effort medium used to be a silent no-op on Anthropic.
        let (t, e) = map_effort(Some("medium"), true, false);
        assert_eq!(t.map(|t| t.max_tokens), Some(4096));
        assert_eq!(e.as_deref(), Some("medium"));
        // low on a thinking-capable provider stays thinking-free (fast path).
        let (t, e) = map_effort(Some("low"), true, false);
        assert!(t.is_none() && e.is_none());
        let (t, e) = map_effort(None, true, true);
        assert!(t.is_none() && e.is_none());
        let (t, e) = map_effort(Some("high"), false, false);
        assert!(t.is_none() && e.is_none());
        // High + opt-in on an OpenAI-compat provider forwards "high".
        assert_eq!(
            map_effort(Some("high"), false, true).1.as_deref(),
            Some("high")
        );
    }

    #[test]
    fn workspace_policy_follows_sandbox_mode() {
        use crate::sandbox::{SandboxConfig, SandboxMode};
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();

        // Sandbox OFF → writes allowed anywhere (the user's `/sandbox off` bug).
        let off = build_workspace_policy(cwd, &None).unwrap();
        assert!(
            off.resolve("/tmp/hello.txt", false).is_ok(),
            "off: /tmp must be writable"
        );

        // workspace-write → cwd writable, outside the workspace denied.
        let ww = SandboxConfig::new(cwd, SandboxMode::WorkspaceWrite, false, &[]).unwrap();
        let ww = build_workspace_policy(cwd, &Some(ww)).unwrap();
        assert!(ww.resolve("inside.txt", false).is_ok(), "ww: cwd writable");
        assert!(
            ww.resolve("/tmp/outside.txt", false).is_err(),
            "ww: /tmp denied"
        );

        // read-only → every write denied; reads still resolve.
        let ro = SandboxConfig::new(cwd, SandboxMode::ReadOnly, false, &[]).unwrap();
        let ro = build_workspace_policy(cwd, &Some(ro)).unwrap();
        assert!(
            ro.resolve("inside.txt", false).is_err(),
            "ro: cwd write denied"
        );
        assert!(
            ro.resolve("/tmp/x.txt", false).is_err(),
            "ro: /tmp write denied"
        );
    }

    #[test]
    fn workspace_policy_protects_git_and_zode_from_file_tools() {
        use crate::sandbox::{SandboxConfig, SandboxMode};
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let ww = SandboxConfig::new(cwd, SandboxMode::WorkspaceWrite, false, &[]).unwrap();
        let p = build_workspace_policy(cwd, &Some(ww)).unwrap();
        // Normal workspace writes are fine...
        assert!(p.resolve("src/main.rs", false).is_ok());
        // ...but .git / .zode are read-only even though they sit inside cwd
        // (the file-tool twin of the shell-sandbox carveout). Blocked even
        // before the dirs exist, so the agent can't create state.json to
        // self-escalate.
        assert!(
            p.resolve(".git/config", false).is_err(),
            ".git write must be denied by the policy"
        );
        assert!(
            p.resolve(".zode/state.json", false).is_err(),
            ".zode write must be denied by the policy"
        );
    }
    use agent::message::{ContentBlock, ImageSource, Message};
    use agent::provider::ProviderCapabilities;
    use futures::StreamExt;
    use std::sync::Arc;

    fn test_cfg() -> ZodeConfig {
        ZodeConfig {
            provider: ProviderConfig {
                r#type: Some(ProviderKind::Anthropic),
                api_key: Some("sk-test".into()),
                base_url: Some("https://api.minimaxi.com/anthropic/v1".into()),
                model: Some("MiniMax-M1".into()),
                dialect: None,
                ..Default::default()
            },
            noema: crate::config::NoemaSettings {
                enabled: Some(false),
                ..Default::default()
            },
            // Engine tests are hermetic: the process-wide evolution harness
            // is initialized explicitly by the tests that cover it.
            evolution: crate::evolution::EvolutionSettings {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn minimal_engine(provider: Arc<dyn Provider>) -> ZodeEngine {
        let model_runtime = ModelRuntimeState::new(provider.clone(), "mock-model".into());
        ZodeEngine {
            provider,
            tools: Arc::new(ToolRegistry::new()),
            permissions: Arc::new(PermissionManager::new().with_mode(PermissionMode::Bypass)),
            hooks: Arc::new(HookRunner::new()),
            checkpoints: crate::sessions::checkpoint::CheckpointTracker::default(),
            store: Arc::new(Mutex::new(MessageStore::new())),
            compacted_overlay: Arc::new(Mutex::new(MessageStore::new())),
            session_git_branch: None,
            pre_turn_compact_percent: PRE_TURN_COMPACT_PERCENT,
            reanchor_every: None,
            strict_loop_guard: false,
            lite_profile: false,
            browser_target_override: None,
            file_cache: Arc::new(FileStateCache::new(
                NonZeroUsize::new(1).expect("nonzero"),
                1024,
            )),
            compact_state: Arc::new(Mutex::new(AutoCompactState::default())),
            steer_tx: {
                let (tx, _rx) = futures::channel::mpsc::unbounded();
                tx
            },
            steer_rx: Arc::new(std::sync::Mutex::new(futures::channel::mpsc::unbounded().1)),
            model: "mock-model".into(),
            system: None,
            cwd: PathBuf::from("."),
            max_output_tokens: 128,
            model_max_tokens: DEFAULT_MODEL_MAX_TOKENS,
            max_iterations: usize::MAX,
            goal_completed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            verification: crate::verification::VerificationState::default(),
            tool_trace: crate::tool_trace::ToolTrace::with_path(
                std::env::temp_dir().join("zode-test-tool-trace.jsonl"),
            ),
            reminders: crate::reminders::ReminderTracker::default(),
            ledger: crate::session_ledger::SessionLedger::default(),
            auto_loop_max_turns: None,
            max_api_retries: 10,
            temperature: None,
            thinking: None,
            reasoning_effort: None,
            prompt_cache: false,
            noema: ZodeNoema::disabled(),
            extract_config: crate::noema_extract::ExtractConfig::default(),
            compact_settings: crate::config::CompactSettings::default(),
            session_store: None,
            recent_files: crate::compact_memory::RecentFiles::default(),
            restore_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            prefix_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_restore_note: Arc::new(std::sync::Mutex::new(None)),
            model_runtime,
            bash_sessions: BashSessionRegistry::new(),
            todo_state: TodoState::new(),
            subagents: crate::subagents::SubAgentRegistry::new(),
            external_grants: Arc::new(crate::external_agents::GrantStore::default()),
            team: None,
            history: Arc::new(tokio::sync::Mutex::new(EditHistory::new(1))),
            bg_shells_meta: BackgroundShellTracker::new(),
            skills: Arc::new(SkillRegistry::new()),
            mcp: None,
            lsp: None,
            cost: Arc::new(CostState::new("mock-model".into())),
            plugins: PluginManager::default(),
            all_mcp_servers: Vec::new(),
            all_skill_meta: Vec::new(),
            lsp_langs: Vec::new(),
            agent_types: Vec::new(),
            agent_model_overrides: Default::default(),
            workflows: Vec::new(),
            user_commands: Vec::new(),
            openpencil: Default::default(),
            browser: BrowserSession::new(
                crate::config::BrowserConfig::default(),
                Arc::new(ManagedFactory),
            ),
            desktop: crate::desktop::session::DesktopSession::new(
                crate::config::DesktopConfig::default(),
                crate::desktop::platform_factory(&crate::config::DesktopConfig::default()),
            ),
            computer: ComputerSession::new(crate::computer::default_backend()),
        }
    }

    #[test]
    fn template_model_ids_include_current_and_named_provider_models() {
        let mut cfg = test_cfg();
        cfg.providers.insert(
            "deepseek".into(),
            ProviderConfig {
                model: Some("deepseek-chat".into()),
                ..Default::default()
            },
        );
        cfg.providers.insert(
            "duplicate".into(),
            ProviderConfig {
                model: Some("MiniMax-M1".into()),
                ..Default::default()
            },
        );
        let template = EngineTemplate::new(
            cfg,
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-06-14".into(),
        );

        assert_eq!(
            template.model_ids(),
            vec!["MiniMax-M1".to_string(), "deepseek-chat".to_string()]
        );
    }

    #[test]
    fn template_rebuilds_keep_the_live_computer_policy_handle() {
        let template = EngineTemplate::new(
            test_cfg(),
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-06-14".into(),
        );
        let rebuilt = template.with_model("MiniMax-M1".into());
        let policy = template.computer_app_policy();
        assert!(Arc::ptr_eq(&policy, &rebuilt.computer_app_policy()));

        policy.replace(&crate::config::ComputerConfig {
            allowed_apps: vec!["Notes".into()],
            any_app: Some(false),
            policy_revision: 1,
            ..Default::default()
        });
        assert_eq!(
            rebuilt.computer_app_policy().decision("Notes"),
            crate::computer::AppDecision::Allowed
        );
        assert_eq!(
            rebuilt.computer_app_policy().decision("Finder"),
            crate::computer::AppDecision::Denied
        );
    }

    #[tokio::test]
    async fn template_clones_share_approval_turn_bindings() {
        let (queue, mut approvals) = crate::approval::approval_queue();
        let template = EngineTemplate::new(
            test_cfg(),
            std::path::PathBuf::from("/tmp/zode"),
            Some(queue.clone()),
            false,
            None,
            "2026-06-14".into(),
        );
        let rebuilt = template.with_config(test_cfg());

        template.bind_approval_turn("tab-7", 41);
        rebuilt.bind_approval_turn("tab-7", 42);
        template.clear_approval_turn_if("tab-7", 41);

        let pending = tokio::spawn(async move {
            queue
                .request("Bash", &serde_json::json!({}), Some("tab-7".into()))
                .await
        });
        let request = approvals.next().await.expect("request should be queued");
        assert_eq!(request.turn_id, Some(42));
        request.respond(Approval::Deny).unwrap();
        assert_eq!(pending.await.unwrap(), Approval::Deny);
    }

    #[tokio::test]
    async fn template_clones_share_typed_local_approval_bindings() {
        let (queue, mut approvals) = crate::approval::approval_queue();
        let template = EngineTemplate::new(
            test_cfg(),
            std::path::PathBuf::from("/tmp/zode"),
            Some(queue.clone()),
            false,
            None,
            "2026-06-14".into(),
        );
        let rebuilt = template.with_config(test_cfg());

        template.bind_approval_local_operation("tab-7", 41);
        rebuilt.bind_approval_local_operation("tab-7", 42);
        template.clear_approval_local_operation_if("tab-7", 41);

        let pending = tokio::spawn(async move {
            queue
                .request("Bash", &serde_json::json!({}), Some("tab-7".into()))
                .await
        });
        let request = approvals.next().await.expect("request should be queued");
        assert_eq!(request.turn_id, None);
        assert_eq!(request.local_op_id, Some(42));
        request.respond(Approval::Deny).unwrap();
        assert_eq!(pending.await.unwrap(), Approval::Deny);
    }

    #[tokio::test]
    async fn template_remove_approval_source_clears_shared_binding() {
        let (queue, mut approvals) = crate::approval::approval_queue();
        let template = EngineTemplate::new(
            test_cfg(),
            std::path::PathBuf::from("/tmp/zode"),
            Some(queue.clone()),
            false,
            None,
            "2026-06-14".into(),
        );
        let clone = template.clone();
        template.bind_approval_turn("tab-7", 41);
        clone.remove_approval_source("tab-7");

        let pending = tokio::spawn(async move {
            queue
                .request("Bash", &serde_json::json!({}), Some("tab-7".into()))
                .await
        });
        let request = approvals.next().await.expect("request should be queued");
        assert_eq!(request.turn_id, None);
        request.respond(Approval::Deny).unwrap();
        assert_eq!(pending.await.unwrap(), Approval::Deny);
    }

    #[test]
    fn template_with_provider_config_replaces_active_provider() {
        let template = EngineTemplate::new(
            test_cfg(),
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-06-14".into(),
        );
        let switched = template.with_provider_config(ProviderConfig {
            r#type: Some(ProviderKind::Openai),
            api_key: Some("sk".into()),
            base_url: Some("https://api.deepseek.com/v1".into()),
            model: Some("deepseek-v4-pro".into()),
            dialect: Some("deepseek".into()),
            ..Default::default()
        });

        assert_eq!(switched.model(), Some("deepseek-v4-pro"));
        assert_eq!(template.model(), Some("MiniMax-M1"));
    }

    fn deepseek_multi_model_cfg() -> ZodeConfig {
        let mut cfg = test_cfg();
        let mut models = indexmap::IndexMap::new();
        models.insert(
            "deepseek-v4-pro".to_string(),
            crate::config::ModelOverride {
                context_window: Some(1_000_000),
                ..Default::default()
            },
        );
        models.insert(
            "deepseek-v4-flash".to_string(),
            crate::config::ModelOverride::default(),
        );
        cfg.providers.insert(
            "deepseek".into(),
            ProviderConfig {
                r#type: Some(ProviderKind::Anthropic),
                api_key: Some("sk-deepseek".into()),
                base_url: Some("https://api.deepseek.com/anthropic".into()),
                models,
                ..Default::default()
            },
        );
        cfg
    }

    #[test]
    fn active_provider_name_finds_owning_group() {
        // Active model not owned by any group → None.
        let template = EngineTemplate::new(
            deepseek_multi_model_cfg(),
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-06-14".into(),
        );
        assert_eq!(template.active_provider_name(), None); // MiniMax-M1 unowned

        // Active model inside the deepseek group's `models` map → "deepseek".
        let mut cfg = deepseek_multi_model_cfg();
        cfg.provider.model = Some("deepseek-v4-pro".into());
        let template = EngineTemplate::new(
            cfg,
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-06-14".into(),
        );
        assert_eq!(template.active_provider_name().as_deref(), Some("deepseek"));
    }

    #[test]
    fn vision_provider_selects_image_model_in_multi_model_group() {
        let mut cfg = test_cfg();
        let mut qwen_models = indexmap::IndexMap::new();
        // Deliberately put the text-only model first: ordinary provider
        // selection keeps this default, while vision selection must skip it.
        qwen_models.insert(
            "qwen3-coder-plus".to_string(),
            crate::config::ModelOverride::default(),
        );
        qwen_models.insert(
            "qwen3-vl-plus".to_string(),
            crate::config::ModelOverride::default(),
        );
        cfg.providers.insert(
            "qwen".into(),
            ProviderConfig {
                r#type: Some(ProviderKind::Openai),
                api_key: Some("sk-qwen".into()),
                base_url: Some("https://dashscope.example/v1".into()),
                models: qwen_models,
                ..Default::default()
            },
        );
        cfg.providers.insert(
            "text-only".into(),
            ProviderConfig {
                r#type: Some(ProviderKind::Openai),
                api_key: Some("sk-text".into()),
                model: Some("qwen3-coder-plus".into()),
                ..Default::default()
            },
        );
        cfg.providers.insert(
            "missing-model".into(),
            ProviderConfig {
                r#type: Some(ProviderKind::Anthropic),
                api_key: Some("sk-no-model".into()),
                supports_images: Some(true),
                ..Default::default()
            },
        );
        let template = EngineTemplate::new(
            cfg,
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-07-15".into(),
        );

        assert_eq!(
            template.with_provider("qwen").unwrap().model(),
            Some("qwen3-coder-plus")
        );
        assert_eq!(
            template.with_vision_provider("qwen").unwrap().model(),
            Some("qwen3-vl-plus")
        );
        assert_eq!(template.vision_provider_names(), vec!["qwen".to_string()]);
        assert!(template.with_vision_provider("missing-model").is_none());
        assert!(template.resolve_vision_provider("missing-model").is_none());
    }

    fn duplicate_model_image_scope_fixture() -> (ZodeConfig, crate::Catalog) {
        let mut cfg = test_cfg();
        for name in ["alpha", "beta"] {
            let mut models = indexmap::IndexMap::new();
            models.insert(
                "shared".to_string(),
                crate::config::ModelOverride::default(),
            );
            cfg.providers.insert(
                name.to_string(),
                ProviderConfig {
                    r#type: Some(ProviderKind::Openai),
                    // Deliberately identical endpoint identity: only the
                    // explicit provider key can distinguish these groups.
                    api_key: Some("sk-shared".to_string()),
                    base_url: Some("https://shared.example/v1".to_string()),
                    models,
                    ..Default::default()
                },
            );
        }
        cfg.provider = cfg.resolve_named_provider("alpha").unwrap();

        let catalog = crate::Catalog::from_json(
            r#"{
              "alpha": { "id":"alpha", "name":"Alpha", "models": {
                "shared": { "id":"shared", "name":"Shared",
                  "modalities":{"input":["text"],"output":["text"]} }
              } },
              "beta": { "id":"beta", "name":"Beta", "models": {
                "shared": { "id":"shared", "name":"Shared",
                  "modalities":{"input":["text","image"],"output":["text"]} }
              } }
            }"#,
        )
        .expect("parse duplicate-model capability fixture");
        (cfg, catalog)
    }

    #[test]
    fn explicit_provider_scope_survives_assemble_hot_swap_and_vision_selection() {
        let (cfg, catalog) = duplicate_model_image_scope_fixture();

        // Ordinary assembly resolves capabilities from the active provider key.
        // Selecting beta must not be rebound to the first owner (alpha) merely
        // because both endpoints use the same wire model id.
        let template = EngineTemplate::new(
            cfg,
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-07-15".into(),
        )
        .with_provider("beta")
        .unwrap();
        assert_eq!(
            template.cfg.active_provider_key(),
            Some("alpha"),
            "the resolved configs are intentionally indistinguishable"
        );
        assert_eq!(template.provider_scope(), Some("beta"));
        let resolved = resolve_provider_capabilities(
            &template.cfg.provider,
            template.provider_scope(),
            &catalog,
        );
        assert!(
            build_provider(&resolved)
                .unwrap()
                .capabilities()
                .supports_images
        );

        // The vision picker scopes each duplicate model to the provider being
        // inspected, and therefore exposes beta but not text-only alpha.
        assert!(template
            .resolve_vision_provider_with_catalog("alpha", &catalog)
            .is_none());
        assert_eq!(
            template
                .resolve_vision_provider_with_catalog("beta", &catalog)
                .and_then(|provider| provider.base_url),
            Some("https://shared.example/v1".to_string())
        );

        // hot_swap_model starts with `with_model`; repeating/switching to a
        // model owned by the selected provider must preserve beta's scope.
        let hot_swap_template = template
            .with_provider("beta")
            .unwrap()
            .with_model("shared".into());
        assert_eq!(
            hot_swap_template.active_provider_name().as_deref(),
            Some("beta")
        );
        let hot_resolved = resolve_provider_capabilities(
            hot_swap_template.active_provider(),
            hot_swap_template.provider_scope(),
            &catalog,
        );
        assert!(
            build_provider(&hot_resolved)
                .unwrap()
                .capabilities()
                .supports_images
        );

        // Generic template/config replacement helpers must not discard an
        // exact selection while beta still owns the active model.
        assert_eq!(
            template
                .with_config(template.cfg.clone())
                .active_provider_name()
                .as_deref(),
            Some("beta")
        );
        assert_eq!(
            template
                .with_provider_config(template.cfg.provider.clone())
                .active_provider_name()
                .as_deref(),
            Some("beta")
        );
        assert_eq!(
            template
                .with_providers_map(template.cfg.providers.clone())
                .active_provider_name()
                .as_deref(),
            Some("beta")
        );

        // `/connect` knows the new group key before it installs the updated
        // providers map. Carry that key explicitly so an otherwise identical
        // newly connected group is not rebound to alpha.
        let connected = ProviderConfig {
            r#type: Some(ProviderKind::Openai),
            api_key: Some("sk-shared".to_string()),
            base_url: Some("https://shared.example/v1".to_string()),
            model: Some("shared".to_string()),
            ..Default::default()
        };
        let mut saved = template.cfg.clone();
        saved.connect_provider(
            "gamma",
            connected.clone(),
            crate::config::ModelOverride::default(),
        );
        let connected_template = template
            .with_provider_config_for_key(connected, "gamma".to_string())
            .with_providers_map(saved.providers);
        assert_eq!(
            connected_template.active_provider_name().as_deref(),
            Some("gamma")
        );
    }

    #[test]
    fn hot_swap_model_recomputes_thinking_for_new_provider() {
        // Two named providers with different `supports_thinking` capability
        // (Anthropic vs. an OpenAI-compat endpoint), each owning a distinct
        // model id — same shape as `duplicate_model_image_scope_fixture`
        // above, but exercising the REAL `hot_swap_model` path (which builds
        // a live provider and must recompute engine.thinking/reasoning_effort
        // from it) instead of just `with_model` on the template.
        let mut cfg = test_cfg();
        cfg.effort = Some("high".into());
        cfg.providers.insert(
            "anthropic-p".to_string(),
            ProviderConfig {
                r#type: Some(ProviderKind::Anthropic),
                api_key: Some("sk-anthropic".into()),
                model: Some("claude-thinking".into()),
                ..Default::default()
            },
        );
        cfg.providers.insert(
            "openai-p".to_string(),
            ProviderConfig {
                r#type: Some(ProviderKind::Openai),
                api_key: Some("sk-openai".into()),
                model: Some("gpt-compat".into()),
                ..Default::default()
            },
        );
        cfg.provider = cfg.resolve_named_provider("anthropic-p").unwrap();

        let template = EngineTemplate::new(
            cfg,
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-07-16".into(),
        )
        .with_provider("anthropic-p")
        .unwrap();

        let seed_provider = build_provider(&template.cfg.provider).unwrap();
        let mut engine = minimal_engine(seed_provider);
        assert!(
            engine.thinking.is_none(),
            "minimal_engine starts with no knobs computed"
        );

        // Hot-swap onto the anthropic model: /effort=high + supports_thinking
        // must populate a thinking budget for THIS provider.
        let template = template
            .hot_swap_model(&mut engine, "claude-thinking".into())
            .unwrap();
        assert_eq!(
            template.active_provider_name().as_deref(),
            Some("anthropic-p")
        );
        assert!(
            engine.thinking.is_some(),
            "anthropic provider with /effort=high must get a thinking budget"
        );

        // Hot-swap to the openai-compat model (supports_thinking=false): the
        // stale anthropic thinking budget must be dropped, not carried over.
        let template = template
            .hot_swap_model(&mut engine, "gpt-compat".into())
            .unwrap();
        assert_eq!(template.active_provider_name().as_deref(), Some("openai-p"));
        assert!(
            engine.thinking.is_none(),
            "switching to a non-thinking provider must clear the stale thinking budget"
        );
    }

    #[test]
    fn with_provider_on_multi_model_picks_first_model() {
        let template = EngineTemplate::new(
            deepseek_multi_model_cfg(),
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-06-14".into(),
        );
        // Selecting a multi-model provider via the settings picker adopts its
        // shared creds and defaults to its first listed model — no map leak.
        let switched = template.with_provider("deepseek").expect("named provider");
        assert_eq!(switched.model(), Some("deepseek-v4-pro"));
        let p = switched.active_provider();
        assert_eq!(p.api_key.as_deref(), Some("sk-deepseek"));
        assert_eq!(p.context_window, Some(1_000_000)); // default model's override applied
        assert!(p.models.is_empty());
    }

    #[test]
    fn model_ids_include_multi_model_provider_models() {
        let template = EngineTemplate::new(
            deepseek_multi_model_cfg(),
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-06-14".into(),
        );
        let ids = template.model_ids();
        assert!(
            ids.contains(&"MiniMax-M1".to_string()),
            "active model listed"
        );
        assert!(ids.contains(&"deepseek-v4-pro".to_string()));
        assert!(ids.contains(&"deepseek-v4-flash".to_string()));
    }

    #[test]
    fn with_model_adopts_owning_provider_creds_and_override() {
        let template = EngineTemplate::new(
            deepseek_multi_model_cfg(),
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-06-14".into(),
        );
        // Switching to a model under the deepseek provider adopts its shared
        // credentials plus the per-model override.
        let switched = template.with_model("deepseek-v4-pro".into());
        assert_eq!(switched.model(), Some("deepseek-v4-pro"));
        let p = switched.active_provider();
        assert_eq!(p.api_key.as_deref(), Some("sk-deepseek"));
        assert_eq!(
            p.base_url.as_deref(),
            Some("https://api.deepseek.com/anthropic")
        );
        assert_eq!(p.context_window, Some(1_000_000));
        assert!(p.models.is_empty(), "active provider drops the models map");

        // An unknown model just sets the model; active creds are untouched.
        let unknown = template.with_model("totally-unknown".into());
        assert_eq!(unknown.model(), Some("totally-unknown"));
        assert_eq!(
            unknown.active_provider().api_key.as_deref(),
            Some("sk-test")
        );
    }

    #[tokio::test]
    async fn turn_blocks_preserves_rich_user_content() {
        let mut caps = ProviderCapabilities::default();
        caps.supports_images = true;
        let provider = agent::testing::MockProvider::new(Vec::new()).with_capabilities(caps);
        let eng = minimal_engine(Arc::new(provider));
        let content = vec![
            ContentBlock::Text {
                text: "describe".into(),
            },
            ContentBlock::Image {
                source: ImageSource::Base64 {
                    media_type: "image/png".into(),
                    data: "abc123".into(),
                },
            },
        ];

        let mut stream = eng
            .turn_blocks(content.clone(), AbortController::new())
            .await
            .unwrap();
        while stream.next().await.is_some() {}

        let store = eng.store.lock().unwrap();
        let Message::User {
            content: observed, ..
        } = store.iter().next().unwrap()
        else {
            panic!("expected first message to be user content");
        };
        assert_eq!(observed, &content);
    }

    #[cfg(feature = "noema")]
    #[tokio::test]
    async fn turn_blocks_injects_noema_memory_into_text_block() {
        let provider = agent::testing::MockProvider::new(Vec::new());
        let mut eng = minimal_engine(Arc::new(provider));
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        eng.cwd = cwd.path().to_path_buf();
        eng.noema = ZodeNoema::from_root_with_user(root.path(), Some("kay".to_string()));
        eng.noema
            .remember(
                "Prefer Rust for zode Noema integration work.",
                crate::noema::ZodeMemoryScope::User,
                None,
            )
            .unwrap();

        let mut stream = eng
            .turn_blocks(
                vec![ContentBlock::Text {
                    text: "rust integration preference?".into(),
                }],
                AbortController::new(),
            )
            .await
            .unwrap();
        while stream.next().await.is_some() {}

        let store = eng.store.lock().unwrap();
        let Message::User { content, .. } = store.iter().next().unwrap() else {
            panic!("expected first message to be user content");
        };
        let ContentBlock::Text { text } = &content[0] else {
            panic!("expected text content");
        };
        assert!(text.contains("## Relevant Memories"), "{text}");
        assert!(
            text.contains("Prefer Rust for zode Noema integration work."),
            "{text}"
        );
        assert!(text.contains("rust integration preference?"), "{text}");
    }

    #[test]
    fn prepend_reminder_lands_in_first_text_block() {
        let content = vec![agent::message::ContentBlock::Text { text: "hi".into() }];
        let out = crate::reminders::prepend_reminder(content, &["note".into()]);
        match &out[0] {
            agent::message::ContentBlock::Text { text } => {
                assert!(text.starts_with("<system-reminder>"));
                assert!(text.contains("- note"));
                assert!(text.ends_with("hi"));
            }
            _ => panic!("expected text block"),
        }
    }

    #[cfg(feature = "noema")]
    #[tokio::test]
    async fn turn_blocks_auto_remembers_explicit_memory_request() {
        let provider = agent::testing::MockProvider::new(Vec::new());
        let mut eng = minimal_engine(Arc::new(provider));
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        eng.cwd = cwd.path().to_path_buf();
        eng.noema = ZodeNoema::from_root_with_user(root.path(), Some("kay".to_string()));

        let mut stream = eng
            .turn_blocks(
                vec![ContentBlock::Text {
                    text: "请记住我喜欢 Rust 工具".into(),
                }],
                AbortController::new(),
            )
            .await
            .unwrap();
        while stream.next().await.is_some() {}

        let recalled = eng
            .noema
            .recall_for_turn("Rust 工具", Some(cwd.path()))
            .unwrap()
            .expect("auto memory recalled");
        assert!(recalled.contains("我喜欢 Rust 工具"), "{recalled}");
    }

    #[test]
    fn compact_direction_halves_when_near_the_window() {
        use agent::compact::PartialCompactDirection;
        // Small transcript → Full (maximal compaction).
        assert!(matches!(
            compact_direction(50_000, 200_000),
            PartialCompactDirection::Full
        ));
        // Near/over the window → a Full request would itself overflow the
        // provider input limit (the observed 220k-into-196k deadlock), so
        // compact the earliest half instead.
        assert!(matches!(
            compact_direction(120_000, 200_000),
            PartialCompactDirection::EarliestHalf
        ));
        assert!(matches!(
            compact_direction(220_000, 196_000),
            PartialCompactDirection::EarliestHalf
        ));
        // Unknown window → no basis to restrict.
        assert!(matches!(
            compact_direction(1_000_000, 0),
            PartialCompactDirection::Full
        ));
    }

    #[tokio::test]
    async fn compact_folds_transcript_into_summary() {
        use agent::message::Header;
        use agent::stream::Event;

        // A valid summarization response: <analysis> then <summary>.
        let response =
            "<analysis>covered the basics</analysis>\n<summary>We set up the project.</summary>";
        let provider = agent::testing::MockProvider::new(vec![Event::TextDelta {
            delta: response.into(),
        }]);
        let eng = minimal_engine(Arc::new(provider));
        {
            let mut store = eng.store.lock().unwrap();
            store
                .push(Message::User {
                    header: Header::new(),
                    content: vec![ContentBlock::Text {
                        text: "set up the project".into(),
                    }],
                })
                .unwrap();
            store
                .push(Message::Assistant {
                    header: Header::new(),
                    content: vec![ContentBlock::Text {
                        text: "done, here is the scaffold".into(),
                    }],
                })
                .unwrap();
        }

        let outcome = eng.compact(AbortController::new()).await.unwrap();
        assert_eq!(outcome.replaced, 2, "both messages folded in");
        assert!(outcome.post_tokens > 0);

        let store = eng.store.lock().unwrap();
        let tombstones = store
            .iter()
            .filter(|m| matches!(m, Message::Tombstone { .. }))
            .count();
        assert_eq!(tombstones, 2, "originals tombstoned");
        // The summary is spliced back as a User message prefixed with
        // "[Context summary]" (so Anthropic, which drops System body text,
        // still sees it).
        let has_summary = store.iter().any(|m| {
            matches!(
                m,
                Message::User { content, .. }
                    if content.iter().any(|b| matches!(
                        b,
                        ContentBlock::Text { text }
                            if text.contains("[Context summary]")
                                && text.contains("We set up the project")
                    ))
            )
        });
        assert!(has_summary, "summary message spliced in");
        drop(store);

        // The prefix-rewrite latch is armed for the durable-save layer and
        // consumed exactly once.
        assert!(eng.take_prefix_dirty(), "compaction latches prefix_dirty");
        assert!(!eng.take_prefix_dirty(), "take consumes the latch");

        // The tombstoned originals are captured for display: the overlay
        // merged over the store restores the pre-compaction text.
        let overlay = eng.compacted_overlay_snapshot();
        assert_eq!(overlay.len(), 2, "originals captured in the overlay");
        let store = eng.store.lock().unwrap();
        let display = crate::sessions::overlay_compacted_originals(&store, &overlay);
        let texts: Vec<String> = display
            .iter()
            .filter_map(|m| match m {
                Message::User { content, .. } | Message::Assistant { content, .. } => {
                    content.iter().find_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                }
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|t| t == "set up the project"));
        assert!(texts.iter().any(|t| t == "done, here is the scaffold"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn restore_pending_injects_files_before_the_user_prompt() {
        use agent::stream::Event;
        use agent::testing::MockProvider;
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let touched = dir.path().join("recent.rs");
        std::fs::write(&touched, "pub fn recently_touched() {}").unwrap();

        let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![
            Event::TextDelta { delta: "ok".into() },
            Event::Result {
                data: agent::stream::ResultData {
                    stop_reason: Some("end_turn".into()),
                    ..Default::default()
                },
            },
        ]));
        let engine = minimal_engine(provider);
        engine.recent_files.record(touched.clone());
        engine.restore_pending.store(true, Ordering::SeqCst);

        let mut stream = engine
            .turn("continue please", AbortController::new())
            .await
            .unwrap();
        while let Some(item) = stream.next().await {
            item.unwrap();
        }

        let snap: Vec<Message> = engine.store.lock().unwrap().iter().cloned().collect();
        // Restoration message sits BEFORE the user prompt.
        let restore_idx = snap.iter().position(|m| matches!(
            m,
            Message::User { content, .. } if content.iter().any(|b| matches!(
                b,
                ContentBlock::Text { text } if text.contains("[Post-compaction file restoration")
            ))
        ));
        let prompt_idx = snap.iter().position(|m| {
            matches!(
                m,
                Message::User { content, .. } if content.iter().any(|b| matches!(
                    b,
                    ContentBlock::Text { text } if text.contains("continue please")
                ))
            )
        });
        assert!(
            restore_idx.is_some(),
            "restoration message missing: {snap:?}"
        );
        assert!(restore_idx.unwrap() < prompt_idx.unwrap());
        assert_eq!(
            engine.take_restore_note().as_deref(),
            Some("post-compact restore: 1 file(s)")
        );
        assert!(engine.take_restore_note().is_none()); // take clears
                                                       // Latch consumed — next turn will not re-inject.
        assert!(!engine.restore_pending.load(Ordering::SeqCst));
    }

    #[cfg(feature = "noema")]
    #[tokio::test]
    #[serial_test::serial]
    async fn post_turn_extraction_stores_high_confidence_memory() {
        use agent::message::Header;
        use agent::stream::Event;

        // The MockProvider returns a JSON array as if the extraction model
        // identified one durable, high-confidence preference.
        let json = r#"[{"body":"User prefers tabs over spaces","kind":"preference","scope":"user","sensitivity":"internal","importance":0.7,"confidence":0.95}]"#;
        let provider =
            agent::testing::MockProvider::new(vec![Event::TextDelta { delta: json.into() }]);

        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("NOEMA_ROOT", dir.path());
        let noema = ZodeNoema::from_settings(&crate::config::NoemaSettings {
            auto_extract: Some(true), // applies autoSafe
            user: Some("kay".into()),
            ..Default::default()
        });
        std::env::remove_var("NOEMA_ROOT");

        let mut eng = minimal_engine(Arc::new(provider));
        eng.noema = noema;
        eng.extract_config = crate::noema_extract::ExtractConfig {
            enabled: true,
            ..Default::default()
        };
        {
            let mut store = eng.store.lock().unwrap();
            store
                .push(Message::User {
                    header: Header::new(),
                    content: vec![ContentBlock::Text {
                        text: "I always use tabs, never spaces.".into(),
                    }],
                })
                .unwrap();
        }

        // Use the awaited inline path for deterministic assertion.
        eng.extract_post_turn_inline().await;

        // The extracted preference is now recallable.
        let recalled = eng.noema.recall_for_turn("tabs spaces", None).unwrap();
        assert!(
            recalled.is_some_and(|m| m.contains("tabs over spaces")),
            "extracted memory should be recallable"
        );
    }

    #[cfg(feature = "noema")]
    #[tokio::test]
    #[serial_test::serial]
    async fn post_turn_extraction_noop_when_disabled() {
        let provider = agent::testing::MockProvider::new(Vec::new());
        let eng = Arc::new(minimal_engine(Arc::new(provider)));
        // extract_config defaults to disabled → must not touch the provider/store.
        eng.spawn_post_turn_extraction();
        // Nothing to assert beyond "did not panic / did not block"; the disabled
        // guard returns before any await.
    }

    #[tokio::test]
    async fn assemble_registers_core_tools() {
        let dir = tempfile::tempdir().unwrap();
        let eng = ZodeEngine::assemble(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let names: Vec<String> = eng.tools.names().map(|s| s.to_string()).collect();
        assert!(names.contains(&"FileRead".to_string()), "names: {names:?}");
        assert!(names.contains(&"Bash".to_string()), "names: {names:?}");
        assert!(names.contains(&"BashRun".to_string()), "names: {names:?}");
        assert!(
            names.contains(&"ToolSearch".to_string()),
            "names: {names:?}"
        );
        assert!(names.contains(&"Task".to_string()), "names: {names:?}");
        assert_eq!(eng.model, "MiniMax-M1");
    }

    #[tokio::test]
    async fn task_tool_is_registered_and_gated() {
        // Task is SafetyClass::Mutating, so it must reach the gate (be
        // wrapped) rather than pass through unwrapped like a read-only tool.
        let dir = tempfile::tempdir().unwrap();
        let eng = ZodeEngine::assemble(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let task = eng.tools.get("Task").expect("Task tool registered");
        assert!(!matches!(task.safety_class(), SafetyClass::ReadOnly));
        assert_eq!(
            task.input_schema()["properties"]["mode"]["enum"],
            serde_json::json!(["inherit", "default", "plan", "read-only"]),
            "assembled Task must expose child execution modes"
        );
        // Cost tracker is wired to the configured model.
        assert!(eng.cost.report().await.contains("MiniMax-M1"));
    }

    #[tokio::test]
    async fn plan_mode_keeps_only_read_only_tools() {
        let dir = tempfile::tempdir().unwrap();
        let eng = ZodeEngine::assemble(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            true, // plan_mode
            None,
        )
        .await
        .unwrap();
        let names: Vec<String> = eng.tools.names().map(|s| s.to_string()).collect();
        // Read-only research tools survive.
        assert!(names.contains(&"FileRead".to_string()), "{names:?}");
        assert!(names.contains(&"Glob".to_string()), "{names:?}");
        // Mutating/destructive tools and sub-agents are dropped.
        assert!(!names.contains(&"FileWrite".to_string()), "{names:?}");
        assert!(!names.contains(&"Bash".to_string()), "{names:?}");
        assert!(!names.contains(&"Task".to_string()), "{names:?}");
        // The plan-mode preamble is in the system prompt.
        assert!(eng.system.as_deref().unwrap_or("").contains("PLAN MODE"));
    }

    /// Red line: with no external agents manually configured, the internal
    /// Task path keeps today's exact shape — a PermissionGatedTool around the
    /// upstream TaskTool, so a deny gate blocks it.
    #[tokio::test]
    async fn internal_task_behavior_unchanged_when_no_external_agents() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_cfg();
        cfg.external_agents.enabled = Some(false);
        let eng = ZodeEngine::assemble(
            &cfg,
            dir.path().to_path_buf(),
            Arc::new(DenyGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let task = eng.tools.get("Task").expect("Task registered");
        let ctx = agent::tool::ToolUseContext::new(dir.path());
        let err = task
            .call(
                &ctx,
                serde_json::json!({"agent_type":"general","prompt":"hi"}),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("denied"), "{err}");
    }

    /// Red line: `permissions.ask=["Task"]` on an external agent_type yields
    /// exactly ONE approval (the trust view), never a generic second prompt;
    /// and the internal route through the same router is still gate-blocked.
    #[tokio::test]
    #[cfg(unix)]
    async fn ask_on_task_prompts_once_not_twice() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct CountingGate(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl ApprovalGate for CountingGate {
            fn interactive(&self) -> bool {
                true
            }
            async fn approve(&self, _t: &str, _i: &serde_json::Value) -> Approval {
                self.0.fetch_add(1, Ordering::SeqCst);
                Approval::Deny // internal route: deny so no provider call runs
            }
            async fn approve_scoped(
                &self,
                _t: &str,
                _i: &serde_json::Value,
                _s: crate::approval::ApprovalScope,
            ) -> Approval {
                self.0.fetch_add(1, Ordering::SeqCst);
                Approval::AllowOnce
            }
        }

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/extagent/fake-claude.sh");
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_cfg();
        cfg.permissions.ask.push("Task".to_string());
        cfg.external_agents.agents.insert(
            "fake-ext".to_string(),
            serde_json::from_value(serde_json::json!({
                "command": fixture.display().to_string(),
                "args": [],
                "promptTransport": "stdin",
                "output": "jsonl-claude",
            }))
            .unwrap(),
        );
        let count = Arc::new(AtomicUsize::new(0));
        let eng = ZodeEngine::assemble(
            &cfg,
            dir.path().to_path_buf(),
            Arc::new(CountingGate(count.clone())),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let task = eng.tools.get("Task").expect("Task registered");
        let ctx = agent::tool::ToolUseContext::new(dir.path());

        // External route: exactly one (scoped trust) prompt.
        let out = task
            .call(
                &ctx,
                serde_json::json!({"agent_type":"fake-ext","prompt":"go"}),
            )
            .await
            .unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1, "one approval, never two");
        assert_eq!(out["__external_agent__"]["profile"], "fake-ext");

        // Internal route through the same router: ask-forced gate intact.
        let before = count.load(Ordering::SeqCst);
        let err = task
            .call(
                &ctx,
                serde_json::json!({"agent_type":"general","prompt":"hi"}),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("denied"), "{err}");
        assert_eq!(count.load(Ordering::SeqCst), before + 1);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn scoped_task_ask_still_gates_internal_mode_when_external_routes_exist() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct CountingDenyGate(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl ApprovalGate for CountingDenyGate {
            fn interactive(&self) -> bool {
                true
            }

            async fn approve(&self, _tool: &str, _input: &serde_json::Value) -> Approval {
                self.0.fetch_add(1, Ordering::SeqCst);
                Approval::Deny
            }
        }

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/extagent/fake-claude.sh");
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_cfg();
        cfg.permissions.allow.push("Task".to_string());
        cfg.permissions
            .rules
            .push(crate::permission_rules::PermissionRuleSpec {
                behavior: agent::permission::PermissionBehavior::Ask,
                tool: "Task".into(),
                matcher: agent::permission::PermissionMatcher::field_glob("/mode", "plan"),
            });
        cfg.external_agents.agents.insert(
            "fake-ext".to_string(),
            serde_json::from_value(serde_json::json!({
                "command": fixture.display().to_string(),
                "args": [],
                "promptTransport": "stdin",
                "output": "jsonl-claude",
            }))
            .unwrap(),
        );
        let count = Arc::new(AtomicUsize::new(0));
        let eng = ZodeEngine::assemble(
            &cfg,
            dir.path().to_path_buf(),
            Arc::new(CountingDenyGate(count.clone())),
            None,
            "2026-07-27",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let task = eng.tools.get("Task").expect("Task registered");
        let error = task
            .call(
                &agent::tool::ToolUseContext::new(dir.path()),
                serde_json::json!({
                    "agent_type": "general",
                    "prompt": "plan safely",
                    "mode": "plan"
                }),
            )
            .await
            .unwrap_err();

        assert!(error.to_string().contains("denied"), "{error}");
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn team_tools_registered_and_plan_mode_keeps_only_readonly() {
        let dir = tempfile::tempdir().unwrap();
        // Normal mode: full team tool set present.
        let eng = ZodeEngine::assemble(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-07-17",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let names: Vec<String> = eng.tools.names().map(|s| s.to_string()).collect();
        assert!(names.contains(&"TeamHire".to_string()), "{names:?}");
        assert!(names.contains(&"TeamSend".to_string()));
        assert!(names.contains(&"TeamBoardRead".to_string()));
        assert!(eng.team.is_some());

        // Plan mode: only the read-only team tools survive.
        let eng = ZodeEngine::assemble(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-07-17",
            None,
            None,
            true,
            None,
        )
        .await
        .unwrap();
        let names: Vec<String> = eng.tools.names().map(|s| s.to_string()).collect();
        assert!(names.contains(&"TeamList".to_string()), "{names:?}");
        assert!(names.contains(&"TeamBoardRead".to_string()));
        assert!(!names.contains(&"TeamHire".to_string()), "{names:?}");
        assert!(!names.contains(&"TeamSend".to_string()));
    }

    #[tokio::test]
    async fn team_manager_survives_carry_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let eng = ZodeEngine::assemble(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-07-17",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let team1 = eng.team.clone().unwrap();
        let carry = eng.carry_state();
        let eng2 = ZodeEngine::assemble_with_carry(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-07-17",
            None,
            None,
            false,
            None,
            carry,
        )
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&team1, &eng2.team.clone().unwrap()));
    }

    #[test]
    fn tool_access_mode_serializes_as_camel_case() {
        assert_eq!(
            serde_json::to_value(ToolAccessMode::ReadOnly).unwrap(),
            serde_json::json!("readOnly")
        );
        assert_eq!(
            serde_json::from_value::<ToolAccessMode>(serde_json::json!("prompt")).unwrap(),
            ToolAccessMode::Prompt
        );
        assert_eq!(
            serde_json::from_value::<ToolAccessMode>(serde_json::json!("auto")).unwrap(),
            ToolAccessMode::Auto
        );
    }

    #[tokio::test]
    async fn read_only_tools_does_not_add_plan_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let template = EngineTemplate::new(
            test_cfg(),
            dir.path().to_path_buf(),
            None,
            false,
            None,
            "2026-06-13".into(),
        )
        .with_tool_access(ToolAccessMode::ReadOnly);

        let eng = template.assemble().await.unwrap();
        let names: Vec<String> = eng.tools.names().map(str::to_string).collect();
        assert!(names.contains(&"FileRead".to_string()), "{names:?}");
        assert!(!names.contains(&"FileWrite".to_string()), "{names:?}");
        assert!(
            eng.tools
                .list()
                .iter()
                .all(|tool| matches!(tool.safety_class(), SafetyClass::ReadOnly)),
            "read-only access exposed a mutating tool"
        );
        assert!(!template.plan_mode());
        assert!(
            !eng.system.as_deref().unwrap_or("").contains("# Plan mode"),
            "read-only access must not inject the plan-mode prompt"
        );
        // read_only_tools filters `RunCheck` (Mutating) same as plan_mode;
        // the prompt must not advertise a tool the model doesn't have.
        assert!(
            eng.tools.get("RunCheck").is_none(),
            "run_check must be filtered under read-only tool access"
        );
        assert!(
            !eng.system.as_deref().unwrap_or("").contains("RunCheck"),
            "run_check must not be advertised when read-only access filtered it out"
        );
    }

    #[tokio::test]
    async fn read_only_tool_access_uses_queue_gate_for_ask_listed_reads() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("input.txt"), "secret").unwrap();
        let mut cfg = test_cfg();
        cfg.permissions.ask.push("FileRead".into());
        let (queue, mut approvals) = crate::approval::approval_queue();
        let template = EngineTemplate::new(
            cfg,
            dir.path().to_path_buf(),
            Some(queue),
            true,
            None,
            "2026-06-13".into(),
        )
        .with_tool_access(ToolAccessMode::ReadOnly);
        let eng = template.assemble().await.unwrap();
        let tool = eng.tools.get("FileRead").expect("FileRead registered");
        let ctx = ToolUseContext::new(dir.path());

        let call = tokio::spawn(async move {
            tool.call(&ctx, serde_json::json!({"path": "input.txt"}))
                .await
        });
        let request = tokio::time::timeout(std::time::Duration::from_secs(1), approvals.next())
            .await
            .expect("read-only access should retain the queue gate")
            .expect("approval queue should remain open");
        assert_eq!(request.tool, "FileRead");
        request.respond(Approval::Deny).unwrap();
        assert!(call.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn plan_mode_still_adds_prompt_with_explicit_tool_access() {
        let dir = tempfile::tempdir().unwrap();
        let template = EngineTemplate::new(
            test_cfg(),
            dir.path().to_path_buf(),
            None,
            false,
            None,
            "2026-06-13".into(),
        )
        .with_tool_access(ToolAccessMode::Auto)
        .with_plan_mode(true);

        let eng = template.assemble().await.unwrap();
        assert!(eng.system.as_deref().unwrap_or("").contains("# Plan mode"));
        assert!(
            eng.tools
                .list()
                .iter()
                .all(|tool| matches!(tool.safety_class(), SafetyClass::ReadOnly)),
            "plan mode must remain read-only regardless of task access"
        );
    }

    #[test]
    fn legacy_yolo_switch_replaces_explicit_tool_access() {
        let template = EngineTemplate::new(
            test_cfg(),
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-06-13".into(),
        )
        .with_tool_access(ToolAccessMode::ReadOnly);

        let yolo = template.with_yolo(true);
        assert!(yolo.yolo());
        assert_eq!(yolo.tool_access(), ToolAccessMode::Auto);
        let prompt = yolo.with_yolo(false);
        assert!(!prompt.yolo());
        assert_eq!(prompt.tool_access(), ToolAccessMode::Prompt);
    }

    #[tokio::test]
    async fn prompt_tool_access_uses_approval_queue() {
        let dir = tempfile::tempdir().unwrap();
        let (queue, mut approvals) = crate::approval::approval_queue();
        let template = EngineTemplate::new(
            test_cfg(),
            dir.path().to_path_buf(),
            Some(queue),
            true,
            None,
            "2026-06-13".into(),
        )
        .with_tool_access(ToolAccessMode::Prompt);
        let eng = template.assemble().await.unwrap();
        let tool = eng.tools.get("FileWrite").expect("FileWrite registered");
        let ctx = ToolUseContext::new(dir.path());

        let call = tokio::spawn(async move {
            tool.call(
                &ctx,
                serde_json::json!({"path": "prompt.txt", "content": "blocked"}),
            )
            .await
        });
        let request = tokio::time::timeout(std::time::Duration::from_secs(1), approvals.next())
            .await
            .expect("prompt access should request approval")
            .expect("approval queue should remain open");
        assert_eq!(request.tool, "FileWrite");
        request.respond(Approval::Deny).unwrap();
        assert!(call.await.unwrap().is_err());
        assert!(!dir.path().join("prompt.txt").exists());
    }

    #[tokio::test]
    async fn auto_tool_access_bypasses_approval_queue() {
        let dir = tempfile::tempdir().unwrap();
        let (queue, mut approvals) = crate::approval::approval_queue();
        let template = EngineTemplate::new(
            test_cfg(),
            dir.path().to_path_buf(),
            Some(queue),
            false,
            None,
            "2026-06-13".into(),
        )
        .with_tool_access(ToolAccessMode::Auto);
        let eng = template.assemble().await.unwrap();
        let tool = eng.tools.get("FileWrite").expect("FileWrite registered");
        let ctx = ToolUseContext::new(dir.path());

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tool.call(
                &ctx,
                serde_json::json!({"path": "auto.txt", "content": "allowed"}),
            ),
        )
        .await
        .expect("auto access must not wait for approval");
        assert!(
            result.is_ok(),
            "auto access should execute the tool: {result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("auto.txt")).unwrap(),
            "allowed"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), approvals.next())
                .await
                .is_err(),
            "auto access must not enqueue an approval"
        );
    }

    #[tokio::test]
    async fn goal_and_effort_inject_into_system_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_cfg();
        cfg.goal = Some("ship v1 of the parser".into());
        cfg.effort = Some("high".into());
        let eng = ZodeEngine::assemble(
            &cfg,
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let sys = eng.system.as_deref().unwrap_or("");
        assert!(sys.contains("Current goal"), "{sys}");
        assert!(sys.contains("ship v1 of the parser"), "{sys}");
        assert!(sys.contains("RunCheck"), "{sys}");
        assert!(sys.contains("Effort: high"), "{sys}");
    }

    #[tokio::test]
    async fn goal_prompt_omits_run_check_when_tool_unavailable() {
        // read-only access filters `RunCheck` (Mutating) the same way plan
        // mode does — the goal block must not tell the model to reach for a
        // tool it doesn't have, but must still push it toward `GoalComplete`.
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_cfg();
        cfg.goal = Some("ship v1 of the parser".into());
        let template = EngineTemplate::new(
            cfg,
            dir.path().to_path_buf(),
            None,
            false,
            None,
            "2026-06-13".into(),
        )
        .with_tool_access(ToolAccessMode::ReadOnly);
        let eng = template.assemble().await.unwrap();
        assert!(
            eng.tools.get("RunCheck").is_none(),
            "run_check must be filtered under read-only tool access"
        );
        let sys = eng.system.as_deref().unwrap_or("");
        assert!(sys.contains("Current goal"), "{sys}");
        assert!(!sys.contains("RunCheck"), "{sys}");
        assert!(sys.contains("GoalComplete"), "{sys}");
        assert!(sys.contains("AUTONOMOUSLY"), "{sys}");
    }

    #[tokio::test]
    async fn orchestration_is_on_by_default() {
        // Unset autonomous_orchestration → ON: define_agent registered + the
        // orchestration directive injected into the system prompt.
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_cfg();
        assert!(cfg.autonomous_orchestration.is_none());
        let eng = ZodeEngine::assemble(
            &cfg,
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let names: Vec<String> = eng.tools.names().map(|s| s.to_string()).collect();
        assert!(names.contains(&"DefineAgent".to_string()), "{names:?}");
        assert!(eng
            .system
            .as_deref()
            .unwrap_or("")
            .contains("Autonomous orchestration"));
    }

    #[tokio::test]
    async fn unconfigured_tool_resolves_to_allow_so_the_gate_runs() {
        // BLOCK regression: under Bypass the loop must NOT pre-empt an
        // unconfigured mutating tool with Ask — it must reach Allow so the
        // PermissionGatedTool decorator can prompt.
        let dir = tempfile::tempdir().unwrap();
        let eng = ZodeEngine::assemble(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let decision =
            eng.permissions
                .evaluate("FileWrite", &serde_json::json!({"path": "x"}), None);
        assert!(decision.is_allow(), "expected Allow, got {decision:?}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn assemble_registers_evolution_hook() {
        crate::evolution::reset_for_tests();
        let genome_dir = tempfile::tempdir().unwrap();
        let _harness = crate::evolution::EvolutionHarness::init(
            genome_dir.path().to_path_buf(),
            crate::evolution::EvolutionSettings::default(),
        );
        let dir = tempfile::tempdir().unwrap();
        let eng = ZodeEngine::assemble(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        // The ninth hook is the self-evolving harness observer.
        assert_eq!(eng.hooks.len(), 9);
        crate::evolution::reset_for_tests();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn assemble_registers_edit_history_hook() {
        let dir = tempfile::tempdir().unwrap();
        let eng = ZodeEngine::assemble(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        // EditHistory + checkpoint + BgShell + compact-tracker + verification
        // + tool-trace + reminders + session-ledger.
        assert_eq!(eng.hooks.len(), 8);
        assert!(eng.undo().await.is_err()); // empty history
    }

    #[tokio::test]
    async fn deny_rule_still_wins_under_bypass() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_cfg();
        cfg.permissions.deny = vec!["Bash".into()];
        let eng = ZodeEngine::assemble(
            &cfg,
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let decision = eng
            .permissions
            .evaluate("Bash", &serde_json::json!({}), None);
        assert!(decision.is_deny());
    }

    #[tokio::test]
    async fn browser_tools_registered_when_enabled() {
        // BrowserConfig.enabled() defaults true (test_cfg() leaves it unset).
        let dir = tempfile::tempdir().unwrap();
        let eng = ZodeEngine::assemble(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let names: Vec<String> = eng.tools.names().map(|s| s.to_string()).collect();
        for t in [
            "BrowserRead",
            "BrowserAct",
            "BrowserEval",
            "BrowserTabs",
            "BrowserUpload",
        ] {
            assert!(names.iter().any(|n| n == t), "missing {t}: {names:?}");
        }
        // browser_read stays ReadOnly and un-gated; the mutating trio is
        // pre-wrapped via browser_gated (not double-wrapped by
        // wrap_mutating_tools).
        let read = eng.tools.get("BrowserRead").expect("BrowserRead");
        assert_eq!(read.safety_class(), SafetyClass::ReadOnly);
        for t in ["BrowserAct", "BrowserEval", "BrowserTabs", "BrowserUpload"] {
            let tool = eng.tools.get(t).unwrap_or_else(|| panic!("missing {t}"));
            assert_eq!(tool.safety_class(), SafetyClass::Mutating);
        }
    }

    #[tokio::test]
    async fn desktop_tools_registered_with_derived_allow_set() {
        // DesktopConfig.enabled() defaults true (test_cfg() leaves it unset).
        let dir = tempfile::tempdir().unwrap();
        let eng = ZodeEngine::assemble(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let names: Vec<String> = eng.tools.names().map(|s| s.to_string()).collect();
        for t in [
            "DesktopRead",
            "DesktopAct",
            "DesktopScreenshot",
            "DesktopEval",
        ] {
            assert!(names.iter().any(|n| n == t), "missing {t}: {names:?}");
        }
        // desktop_read stays ReadOnly and un-gated (its own consent/allowlist
        // checks run inside); the mutating tools are pre-wrapped via
        // desktop_gated and NOT double-gated by wrap_mutating_tools.
        let read = eng.tools.get("DesktopRead").expect("DesktopRead");
        assert_eq!(read.safety_class(), SafetyClass::ReadOnly);
        for t in ["DesktopAct", "DesktopScreenshot", "DesktopEval"] {
            let tool = eng.tools.get(t).unwrap_or_else(|| panic!("missing {t}"));
            assert_eq!(tool.safety_class(), SafetyClass::Mutating);
        }
    }

    #[tokio::test]
    async fn browser_target_override_pins_engine_tools_to_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let template = EngineTemplate::new(
            test_cfg(),
            dir.path().to_path_buf(),
            None,
            false,
            None,
            "2026-07-16".into(),
        )
        .with_browser_target_override(Some(crate::browser::BrowserTarget::Bridge));
        let eng = template.assemble().await.unwrap();
        let read = eng.tools.get("BrowserRead").expect("BrowserRead");
        // The session default is managed; the pinned bridge target is
        // unpaired, so the tool must fail with the pairing hint instead of
        // launching a managed Chrome.
        let err = read
            .call(
                &agent::tool::ToolUseContext::new(dir.path()),
                serde_json::json!({"action": "tabs"}),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("pair"), "{err}");
    }

    #[tokio::test]
    async fn browser_tools_absent_when_group_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_cfg();
        cfg.plugins.disabled.push("tools:browser".into());
        let eng = ZodeEngine::assemble(
            &cfg,
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let names: Vec<String> = eng.tools.names().map(|s| s.to_string()).collect();
        assert!(!names.iter().any(|n| n.starts_with("Browser")), "{names:?}");
    }

    #[tokio::test]
    async fn computer_tools_registered_when_enabled() {
        // ComputerConfig.enabled() defaults true (test_cfg() leaves it unset).
        let dir = tempfile::tempdir().unwrap();
        let eng = ZodeEngine::assemble(
            &test_cfg(),
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let names: Vec<String> = eng.tools.names().map(|s| s.to_string()).collect();
        for t in ["computer_read", "computer_act"] {
            assert!(names.iter().any(|n| n == t), "missing {t}: {names:?}");
        }
        // computer_read stays ReadOnly and un-gated; computer_act is
        // pre-wrapped via computer_gated (not double-wrapped by
        // wrap_mutating_tools).
        let read = eng.tools.get("computer_read").expect("computer_read");
        assert_eq!(read.safety_class(), SafetyClass::ReadOnly);
        let act = eng.tools.get("computer_act").expect("computer_act");
        assert_eq!(act.safety_class(), SafetyClass::Mutating);
    }

    #[tokio::test]
    async fn computer_tools_absent_when_group_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_cfg();
        cfg.plugins.disabled.push("tools:computer".into());
        let eng = ZodeEngine::assemble(
            &cfg,
            dir.path().to_path_buf(),
            Arc::new(BypassGate),
            None,
            "2026-06-13",
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();
        let names: Vec<String> = eng.tools.names().map(|s| s.to_string()).collect();
        assert!(
            !names.iter().any(|n| n.starts_with("computer_")),
            "{names:?}"
        );
    }

    #[test]
    fn limits_prefer_provider_over_top_level() {
        use crate::config::ProviderConfig;
        // A model id shared across two providers with DIFFERENT windows.
        let cat = crate::Catalog::from_json(
            r#"{
              "alpha": { "id":"alpha","name":"Alpha","models": {
                "shared": { "id":"shared","name":"Shared","limit": { "context": 128000 } } } },
              "beta": { "id":"beta","name":"Beta","models": {
                "shared": { "id":"shared","name":"Shared","limit": { "context": 1000000 } } } }
            }"#,
        )
        .expect("parse fixture catalog");

        // Explicit per-provider window wins over top-level and catalog.
        let provider = ProviderConfig {
            context_window: Some(1_000_000),
            max_output_tokens: Some(8192),
            ..Default::default()
        };
        assert_eq!(
            resolve_context_window(&provider, Some(200_000), None, &cat),
            1_000_000
        );
        assert_eq!(
            resolve_max_output(&provider, Some(4096), None, &cat, 1_000_000),
            8192
        );

        // No per-provider window → top-level value.
        let bare = ProviderConfig::default();
        assert_eq!(
            resolve_context_window(&bare, Some(200_000), None, &cat),
            200_000
        );

        // No config window → models.dev catalog, scoped to the active provider
        // (so the shared id resolves to the right provider's window).
        let shared = ProviderConfig {
            model: Some("shared".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_context_window(&shared, None, Some("beta"), &cat),
            1_000_000
        );
        assert_eq!(
            resolve_context_window(&shared, None, Some("alpha"), &cat),
            128_000
        );

        // Unknown model with no config → conservative default.
        assert_eq!(
            resolve_context_window(&bare, None, None, &cat),
            DEFAULT_MODEL_MAX_TOKENS
        );
        assert_eq!(
            resolve_max_output(&bare, None, None, &cat, DEFAULT_MODEL_MAX_TOKENS),
            DEFAULT_MAX_OUTPUT_TOKENS
        );
    }

    #[test]
    fn provider_image_capability_is_inferred_without_overriding_user_choice() {
        use crate::config::ProviderConfig;
        let cat = crate::Catalog::from_json(
            r#"{
              "alibaba": { "id":"alibaba", "name":"Alibaba", "models": {
                "qwen-vl": { "id":"qwen-vl", "name":"Qwen VL",
                  "modalities":{"input":["text","image"],"output":["text"]} },
                "qwen-text": { "id":"qwen-text", "name":"Qwen Text",
                  "modalities":{"input":["text"],"output":["text"]} }
              } }
            }"#,
        )
        .expect("parse fixture catalog");

        let vision = ProviderConfig {
            model: Some("qwen-vl".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_provider_capabilities(&vision, Some("custom-qwen"), &cat).supports_images,
            Some(true),
            "custom provider names should fall back to matching model metadata"
        );

        let text = ProviderConfig {
            model: Some("qwen-text".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_provider_capabilities(&text, Some("alibaba"), &cat).supports_images,
            Some(false)
        );

        let explicit_off = ProviderConfig {
            model: Some("qwen-vl".into()),
            supports_images: Some(false),
            ..Default::default()
        };
        assert_eq!(
            resolve_provider_capabilities(&explicit_off, Some("alibaba"), &cat).supports_images,
            Some(false),
            "an explicit supportsImages override must win over the catalog"
        );
    }

    #[test]
    fn resolve_max_output_is_automatic_and_self_correcting() {
        let cat = crate::Catalog::from_json(
            r#"{ "xfyun": { "id":"xfyun","name":"X","models": {
                "astron-code-latest": { "id":"astron-code-latest","name":"A",
                  "limit": { "context": 200000, "output": 8192 } } } } }"#,
        )
        .expect("parse fixture catalog");

        // The reported misconfig: maxOutputTokens == contextWindow. The
        // physically-impossible value is ignored; the catalog's real cap wins.
        let bad = ProviderConfig {
            model: Some("astron-code-latest".into()),
            max_output_tokens: Some(200_000),
            ..Default::default()
        };
        assert_eq!(
            resolve_max_output(&bad, None, Some("xfyun"), &cat, 200_000),
            8192,
            "max_output >= context must be rejected and auto-resolved from catalog"
        );

        // No explicit value, known model → catalog cap (fully automatic).
        let auto = ProviderConfig {
            model: Some("astron-code-latest".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_max_output(&auto, None, Some("xfyun"), &cat, 200_000),
            8192
        );

        // Unknown model, NO explicit value → conservative default (clean auto path).
        let unknown_auto = ProviderConfig {
            model: Some("mystery".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_max_output(&unknown_auto, None, None, &cat, 200_000),
            DEFAULT_MAX_OUTPUT_TOKENS
        );

        // Unknown model, bad explicit value → rejected → conservative default.
        let unknown = ProviderConfig {
            model: Some("mystery".into()),
            max_output_tokens: Some(999_999),
            ..Default::default()
        };
        assert_eq!(
            resolve_max_output(&unknown, None, None, &cat, 200_000),
            DEFAULT_MAX_OUTPUT_TOKENS
        );

        // Degenerate context window (0 or 1) must NOT clamp the cap to 0 — every
        // provider rejects max_tokens=0.
        let bare = ProviderConfig::default();
        assert_eq!(
            resolve_max_output(&bare, None, None, &cat, 0),
            DEFAULT_MAX_OUTPUT_TOKENS
        );
        assert_eq!(
            resolve_max_output(&bare, None, None, &cat, 1),
            DEFAULT_MAX_OUTPUT_TOKENS
        );

        // A sane explicit value is honored as-is.
        let sane = ProviderConfig {
            max_output_tokens: Some(32_768),
            ..Default::default()
        };
        assert_eq!(resolve_max_output(&sane, None, None, &cat, 200_000), 32_768);
    }

    #[test]
    fn pre_turn_compact_reserves_completion_budget() {
        // Reported Anthropic failure:
        // messages=871_190, completion=384_000, window=1_048_565.
        // Input alone is only ~83% of the window, so an occupancy-only guard
        // would skip compaction, but providers validate prompt + max_tokens —
        // the fixed safety trigger fires regardless of the percent knob.
        assert!(pre_turn_compact_needed(871_190, 1_048_565, 384_000, 98));

        // The same prompt with a normal 16k completion still has enough room.
        assert!(!pre_turn_compact_needed(871_190, 1_048_565, 16_384, 98));
        // The lite percent trips far earlier on the same occupancy.
        assert!(pre_turn_compact_needed(871_190, 1_048_565, 16_384, 70));

        // Preserve the old near-full prompt behavior even with small outputs.
        assert!(pre_turn_compact_needed(1_030_000, 1_048_565, 512, 98));
    }

    #[test]
    fn pre_turn_compact_occupancy_trigger_uses_the_badge_value() {
        // The occupancy trigger keys off the prompt alone: at the default 85
        // percent, a 200k-window prompt compacts at 170k even though prompt +
        // a small completion budget is nowhere near the window. The old
        // combined formula (prompt + completion vs 98%) waited until ~94%
        // here.
        assert!(pre_turn_compact_needed(
            170_000,
            200_000,
            8_192,
            PRE_TURN_COMPACT_PERCENT
        ));
        assert!(!pre_turn_compact_needed(
            160_000,
            200_000,
            8_192,
            PRE_TURN_COMPACT_PERCENT
        ));
        // Degenerate window still short-circuits.
        assert!(!pre_turn_compact_needed(0, 0, 8_192, 85));
    }

    #[test]
    fn with_model_to_unknown_clears_previous_model_overrides() {
        // Active provider currently describes a 1M-window model with prices.
        let mut cfg = test_cfg();
        cfg.provider.context_window = Some(1_000_000);
        cfg.provider.max_output_tokens = Some(64_000);
        cfg.provider.input_price = Some(3.0);
        let template = EngineTemplate::new(
            cfg,
            std::path::PathBuf::from("/tmp/zode"),
            None,
            false,
            None,
            "2026-06-14".into(),
        );

        // Switching to a model no provider group describes drops those stale
        // per-model fields so the new model resolves its own context window.
        let switched = template.with_model("brand-new-model".into());
        let p = switched.active_provider();
        assert_eq!(p.model.as_deref(), Some("brand-new-model"));
        assert_eq!(p.context_window, None);
        assert_eq!(p.max_output_tokens, None);
        assert_eq!(p.input_price, None);
        // Shared credentials are preserved across the model switch.
        assert_eq!(p.api_key.as_deref(), Some("sk-test"));
    }

    #[cfg(feature = "noema")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn manual_compact_sinks_analysis_into_noema() {
        use agent::stream::Event;
        use agent::testing::MockProvider;

        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("NOEMA_ROOT", dir.path());
        let adapter = crate::noema::ZodeNoema::from_settings(&crate::config::NoemaSettings {
            auto_extract: Some(true), // → autoSafe write policy
            user: Some("tester".into()),
            ..Default::default()
        });
        std::env::remove_var("NOEMA_ROOT");

        let tagged = "<analysis>\n\
            - REQUIREMENT: dark mode must be the default theme.\n\
            </analysis>\n\
            <summary>User asked for dark mode; work continues.</summary>";
        let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![
            Event::TextDelta {
                delta: tagged.into(),
            },
            Event::Result {
                data: Default::default(),
            },
        ]));
        let mut engine = minimal_engine(provider);
        engine.session_store = Some(Arc::new(crate::compact_memory::NoemaSessionStore::new(
            adapter.clone(),
            PathBuf::from("."),
            Some(engine.ledger.clone()),
        )));
        {
            let mut store = engine.store.lock().unwrap();
            store
                .push(Message::User {
                    header: agent::message::Header::new(),
                    content: vec![ContentBlock::Text {
                        text: "please default to dark mode".into(),
                    }],
                })
                .unwrap();
            store
                .push(Message::Assistant {
                    header: agent::message::Header::new(),
                    content: vec![ContentBlock::Text {
                        text: "done".into(),
                    }],
                })
                .unwrap();
        }

        let outcome = engine.compact(AbortController::new()).await.unwrap();
        assert_eq!(outcome.replaced, 2);

        // The REQUIREMENT bullet (0.85 confidence, autoSafe) is stored and
        // recallable straight away. `candidate_from_entry` sinks compact
        // bullets at `ZodeMemoryScope::Project` (they describe THIS
        // project's decisions/constraints, not user-global preferences),
        // and noema only loads the project cortex when a `cwd` is given —
        // so recall must pass the same cwd the sink wrote under (`engine.cwd`,
        // ".", matching `NoemaSessionStore::new`'s second arg above). This
        // mirrors every real call site (e.g. `inject_noema_memory`), which
        // always recalls with `Some(self.cwd.as_path())`.
        let recalled = adapter
            .recall_for_turn("dark mode theme", Some(engine.cwd.as_path()))
            .unwrap();
        assert!(recalled.is_some(), "expected the sunk memory to recall");

        // The same bullet was teed into the session ledger, so the NEXT
        // post-compact restore carries it deterministically.
        let ledger = engine.ledger.render().expect("ledger has the bullet");
        assert!(
            ledger.contains("REQUIREMENT: dark mode must be the default theme."),
            "{ledger}"
        );
    }

    #[tokio::test]
    async fn branch_drift_uses_tracker_baseline() {
        let tracker = crate::reminders::ReminderTracker::default();
        // Baseline = what the prompt was rendered with.
        assert!(tracker.note_git_branch(Some("main".into())).is_none());
        // Simulate a checkout observed at the next turn.
        let note = tracker.note_git_branch(Some("feature/y".into())).unwrap();
        assert!(note.contains("feature/y"));
        assert!(note.contains("main"));
    }
}
