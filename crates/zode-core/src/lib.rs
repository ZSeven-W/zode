//! zode-core — UI-agnostic product logic for the Zode CLI.
//!
//! Wraps the vendored `agent` runtime: config loading, provider
//! construction, the query engine assembly, product tools, commands,
//! and context/skills/MCP wiring. The TUI (`zode-tui`) and the binary
//! (`zode`) depend on this crate; this crate never depends on them.

pub mod agents;
pub mod approval;
pub mod bg_shells;
pub mod bootstrap;
pub mod browser;
pub mod clipboard;
pub mod commands;
pub mod compact_memory;
pub mod computer;
pub mod config;
pub mod cost;
pub mod currency;
pub mod desktop;
pub mod diff;
#[path = "duration-fmt.rs"]
pub mod duration_fmt;
pub mod engine;
pub mod error;
pub mod evolution;
pub mod export;
pub mod external_agents;
pub mod fs_escalate;
pub mod gated_tool;
pub mod git_stat;
pub mod goal;
pub mod history;
pub mod hooks_config;
pub mod i18n;
pub mod i18n_data;
pub mod images;
pub mod instructions;
pub mod js_hook;
pub mod js_plugin;
pub mod js_ui;
pub mod lsp;
pub mod mcp;
pub mod models_dev;
pub mod noema;
pub mod noema_extract;
pub mod openpencil;
pub mod permission_rules;
pub mod plugin;
pub mod plugin_market;
pub mod plugin_package;
pub mod portability;
#[path = "process-supervision.rs"]
mod process_supervision;
pub mod provider;
pub mod question;
pub mod reminders;
pub mod run_event;
pub mod sandbox;
pub mod scheduler;
pub mod session_ledger;
pub mod session_meta;
pub mod sessions;
pub mod skills;
pub mod skin;
pub mod subagents;
pub mod task_factory;
#[path = "task-mode.rs"]
pub mod task_mode;
pub mod task_tool;
pub mod ui;

/// The harness crate behind the UI/evolution layers (re-exported so app
/// crates can mount plugins without adding a separate dependency).
pub use cordis_rs;
pub mod team;
pub mod telemetry;
pub mod tool_filter;
pub mod tool_trace;
pub mod tools;
pub mod ui_extensions;
pub mod updater;
pub mod user_commands;
pub mod verification;
pub mod workflows;
pub mod workflows_js;

pub use agent_tools_code::{TodoItem, TodoStatus};
pub use config::{persist_allow_always, revoke_allow_always};
pub use diff::{CoreDiffFile, CoreDiffFileStatus, CoreDiffSnapshot};
pub use engine::{EngineTemplate, ToolAccessMode, ZodeEngine};
pub use error::CoreError;
pub use git_stat::GitFileStat;
pub use models_dev::{Catalog, CatalogModel, CatalogProvider};
pub use plugin::{Plugin, PluginKind, PluginManager};
pub use subagents::{SubAgent, SubAgentLine, SubAgentRegistry, SubAgentStatus};
