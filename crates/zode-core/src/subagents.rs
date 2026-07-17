//! In-memory registry of `Task`-spawned sub-agents and their live activity.
//!
//! A `SubAgentRegistry` is held by a `ZodeEngine` (one per tab) and written by
//! `ZodeTaskObserver` (a `TaskObserver` the Task tool drives). The TUI reads a
//! `snapshot()` to render the sub-agent overlay. Cheap `Arc` clone, like
//! `TodoState`.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::{SystemTime, UNIX_EPOCH};

use agent::stream::Event;
use agent_tools_code::task::TaskObserver;
use serde_json::Value;

const DEFAULT_CAP: usize = 50;
const SUMMARY_MAX: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubAgentStatus {
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubAgentLine {
    Text(String),
    Thinking(String),
    ToolUse { name: String, input: String },
    ToolResult { ok: bool, summary: String },
    Error(String),
    Notice(String),
}

#[derive(Debug, Clone)]
pub struct SubAgent {
    pub id: u64,
    pub agent_type: String,
    pub description: Option<String>,
    pub depth: usize,
    pub status: SubAgentStatus,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub transcript: Vec<SubAgentLine>,
    /// Usage aggregation state: Usage frames are cumulative WITHIN one
    /// provider turn and reset between turns, so totals = settled turns +
    /// the current turn's peak (mirrors TaskTool's algorithm in
    /// agent-tools-code task.rs).
    pub committed_input: u32,
    pub committed_output: u32,
    pub turn_input: u32,
    pub turn_output: u32,
    /// The child loop's raw final answer text, captured unconditionally at a
    /// successful `finish()` (unlike `transcript`, which only gets the
    /// result text appended when the transcript was otherwise empty). `None`
    /// on error and until the agent finishes. Hosts truncate/sanitize this
    /// for display; it is not itself display-safe.
    pub final_output: Option<String>,
}

#[derive(Debug)]
struct State {
    agents: Vec<SubAgent>,
    cap: usize,
}

/// Shared sub-agent registry. Clone is cheap (`Arc`).
#[derive(Debug, Clone)]
pub struct SubAgentRegistry {
    inner: Arc<Mutex<State>>,
    next_id: Arc<AtomicU64>,
}

impl Default for SubAgentRegistry {
    fn default() -> Self {
        Self::with_cap(DEFAULT_CAP)
    }
}

impl SubAgentRegistry {
    pub fn new() -> Self {
        Self::with_cap(DEFAULT_CAP)
    }

    pub fn with_cap(cap: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(State {
                agents: Vec::new(),
                cap: cap.max(1),
            })),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Snapshot for the sync TUI render. Cheap Vec clone.
    pub fn snapshot(&self) -> Vec<SubAgent> {
        self.inner
            .lock()
            .map(|s| s.agents.clone())
            .unwrap_or_default()
    }

    /// A `TaskObserver` that writes into this registry.
    pub fn observer(&self) -> Arc<dyn TaskObserver> {
        Arc::new(ZodeTaskObserver { reg: self.clone() })
    }

    fn start(&self, agent_type: &str, description: Option<&str>, depth: usize) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut s) = self.inner.lock() {
            s.agents.push(SubAgent {
                id,
                agent_type: agent_type.to_string(),
                description: description.map(str::to_string),
                depth,
                status: SubAgentStatus::Running,
                started_at: now_secs(),
                finished_at: None,
                input_tokens: 0,
                output_tokens: 0,
                transcript: Vec::new(),
                committed_input: 0,
                committed_output: 0,
                turn_input: 0,
                turn_output: 0,
                final_output: None,
            });
            trim_finished_overflow(&mut s);
        }
        id
    }

    fn push_event(&self, id: u64, event: &Event) {
        if let Ok(mut s) = self.inner.lock() {
            if let Some(a) = s.agents.iter_mut().find(|a| a.id == id) {
                if a.status == SubAgentStatus::Running {
                    apply_event(a, event);
                }
            }
        }
    }

    fn finish(&self, id: u64, result: &str, error: Option<&str>) {
        if let Ok(mut s) = self.inner.lock() {
            if let Some(a) = s.agents.iter_mut().find(|a| a.id == id) {
                if a.status != SubAgentStatus::Running {
                    return;
                }
                a.finished_at = Some(now_secs());
                if let Some(err) = error {
                    a.status = SubAgentStatus::Failed;
                    a.transcript.push(SubAgentLine::Error(err.to_string()));
                } else {
                    a.status = SubAgentStatus::Done;
                    if a.transcript.is_empty() && !result.is_empty() {
                        a.transcript.push(SubAgentLine::Text(result.to_string()));
                    }
                    if !result.is_empty() {
                        a.final_output = Some(result.to_string());
                    }
                }
            }
            trim_finished_overflow(&mut s);
        }
    }
}

/// Enforce the retention cap without ever evicting a live agent. Nested
/// fan-out may temporarily exceed the cap; rows are trimmed as children
/// finish, preferring the oldest finished record.
fn trim_finished_overflow(state: &mut State) {
    while state.agents.len() > state.cap {
        let Some(victim) = state
            .agents
            .iter()
            .position(|a| a.status != SubAgentStatus::Running)
        else {
            break;
        };
        state.agents.remove(victim);
    }
}

/// Apply one streamed event to a sub-agent, coalescing consecutive text /
/// thinking deltas into a single trailing line.
fn apply_event(a: &mut SubAgent, event: &Event) {
    match event {
        Event::TextDelta { delta } => match a.transcript.last_mut() {
            Some(SubAgentLine::Text(t)) => t.push_str(delta),
            _ => a.transcript.push(SubAgentLine::Text(delta.clone())),
        },
        Event::Thinking { delta } => match a.transcript.last_mut() {
            Some(SubAgentLine::Thinking(t)) => t.push_str(delta),
            _ => a.transcript.push(SubAgentLine::Thinking(delta.clone())),
        },
        Event::ToolUse { name, input, .. } => a.transcript.push(SubAgentLine::ToolUse {
            name: name.clone(),
            input: summarize(input),
        }),
        Event::ToolResult { ok, output, .. } => a.transcript.push(SubAgentLine::ToolResult {
            ok: *ok,
            summary: summarize(output),
        }),
        Event::Usage {
            input_tokens,
            output_tokens,
            ..
        } => {
            // Cumulative within a provider turn; a counter regression marks
            // a new turn — settle the finished turn's peak, then track the
            // new one. A plain max would under-count multi-turn children.
            if *input_tokens < a.turn_input || *output_tokens < a.turn_output {
                a.committed_input = a.committed_input.saturating_add(a.turn_input);
                a.committed_output = a.committed_output.saturating_add(a.turn_output);
                a.turn_input = 0;
                a.turn_output = 0;
            }
            a.turn_input = a.turn_input.max(*input_tokens);
            a.turn_output = a.turn_output.max(*output_tokens);
            a.input_tokens = a.committed_input.saturating_add(a.turn_input);
            a.output_tokens = a.committed_output.saturating_add(a.turn_output);
        }
        Event::Error { message, .. } => a.transcript.push(SubAgentLine::Error(message.clone())),
        Event::Notice { message, .. } => a.transcript.push(SubAgentLine::Notice(message.clone())),
        // Result totals are handled at finish; Unknown is forward-compat noise.
        _ => {}
    }
}

/// Compact a JSON value to a single truncated line for the transcript.
fn summarize(v: &Value) -> String {
    let raw = match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let one_line: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > SUMMARY_MAX {
        let mut t: String = one_line.chars().take(SUMMARY_MAX - 1).collect();
        t.push('…');
        t
    } else {
        one_line
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug)]
struct ZodeTaskObserver {
    reg: SubAgentRegistry,
}

impl TaskObserver for ZodeTaskObserver {
    fn on_start(&self, agent_type: &str, description: Option<&str>, depth: usize) -> u64 {
        self.reg.start(agent_type, description, depth)
    }
    fn on_event(&self, id: u64, event: &Event) {
        self.reg.push_event(id, event);
    }
    fn on_finish(&self, id: u64, result: &str, error: Option<&str>) {
        self.reg.finish(id, result, error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent::stream::Event;

    #[test]
    fn usage_settles_per_turn_peaks_across_multi_turn_children() {
        let reg = SubAgentRegistry::new();
        let obs = reg.observer();
        let id = obs.on_start("general", None, 1);
        let usage = |i: u32, o: u32| Event::Usage {
            input_tokens: i,
            output_tokens: o,
            cache_read: 0,
            cache_create: 0,
        };
        // Turn 1: cumulative frames 100→300; turn 2 resets to 50→120.
        obs.on_event(id, &usage(100, 10));
        obs.on_event(id, &usage(300, 40));
        obs.on_event(id, &usage(50, 5)); // regression = new turn
        obs.on_event(id, &usage(120, 30));
        let a = &reg.snapshot()[0];
        assert_eq!(a.input_tokens, 420, "300 (turn1 peak) + 120 (turn2 peak)");
        assert_eq!(a.output_tokens, 70, "40 + 30 — a plain max would say 40");
    }

    #[test]
    fn lifecycle_start_event_finish_builds_subagent() {
        let reg = SubAgentRegistry::new();
        let obs = reg.observer();
        let id = obs.on_start("researcher", Some("dig"), 0);
        obs.on_event(
            id,
            &Event::TextDelta {
                delta: "hello ".into(),
            },
        );
        obs.on_event(
            id,
            &Event::TextDelta {
                delta: "world".into(),
            },
        );
        obs.on_event(
            id,
            &Event::ToolUse {
                id: "t1".into(),
                name: "Read".into(),
                input: serde_json::json!({"path": "a.rs"}),
            },
        );
        obs.on_event(
            id,
            &Event::Usage {
                input_tokens: 30,
                output_tokens: 12,
                cache_read: 0,
                cache_create: 0,
            },
        );
        obs.on_finish(id, "done", None);

        let snap = reg.snapshot();
        assert_eq!(snap.len(), 1);
        let a = &snap[0];
        assert_eq!(a.agent_type, "researcher");
        assert_eq!(a.description.as_deref(), Some("dig"));
        assert_eq!(a.status, SubAgentStatus::Done);
        assert_eq!(a.input_tokens, 30);
        assert_eq!(a.output_tokens, 12);
        // Text deltas coalesce into ONE Text line.
        assert_eq!(a.transcript[0], SubAgentLine::Text("hello world".into()));
        assert!(matches!(&a.transcript[1], SubAgentLine::ToolUse { name, .. } if name == "Read"));
        // `final_output` is captured even though the transcript already had
        // entries at finish time (so the conditional transcript-append above
        // did NOT run) — this is the exact case the field exists to cover.
        assert_eq!(a.final_output.as_deref(), Some("done"));
    }

    #[test]
    fn final_output_is_none_until_a_successful_finish() {
        let reg = SubAgentRegistry::new();
        let obs = reg.observer();
        let id = obs.on_start("researcher", None, 0);
        assert_eq!(reg.snapshot()[0].final_output, None);
        obs.on_finish(id, "the answer", None);
        assert_eq!(
            reg.snapshot()[0].final_output.as_deref(),
            Some("the answer")
        );
    }

    #[test]
    fn error_finish_marks_failed() {
        let reg = SubAgentRegistry::new();
        let obs = reg.observer();
        let id = obs.on_start("planner", None, 1);
        obs.on_finish(id, "", Some("boom"));
        let snap = reg.snapshot();
        assert_eq!(snap[0].status, SubAgentStatus::Failed);
        assert_eq!(snap[0].depth, 1);
        assert_eq!(
            snap[0].final_output, None,
            "a failed run has no final answer"
        );
        assert_eq!(
            snap[0].transcript.last(),
            Some(&SubAgentLine::Error("boom".into()))
        );
    }

    #[test]
    fn usage_takes_max_not_sum() {
        let reg = SubAgentRegistry::new();
        let obs = reg.observer();
        let id = obs.on_start("r", None, 0);
        obs.on_event(
            id,
            &Event::Usage {
                input_tokens: 10,
                output_tokens: 4,
                cache_read: 0,
                cache_create: 0,
            },
        );
        obs.on_event(
            id,
            &Event::Usage {
                input_tokens: 25,
                output_tokens: 9,
                cache_read: 0,
                cache_create: 0,
            },
        );
        let snap = reg.snapshot();
        assert_eq!((snap[0].input_tokens, snap[0].output_tokens), (25, 9));
    }

    #[test]
    fn registry_caps_retained_subagents() {
        let reg = SubAgentRegistry::with_cap(2);
        let obs = reg.observer();
        for i in 0..3 {
            let id = obs.on_start(&format!("a{i}"), None, 0);
            obs.on_finish(id, "ok", None);
        }
        let snap = reg.snapshot();
        assert_eq!(snap.len(), 2);
        // Oldest evicted; newest retained.
        assert_eq!(
            snap.iter()
                .map(|a| a.agent_type.clone())
                .collect::<Vec<_>>(),
            vec!["a1", "a2"]
        );
    }

    #[test]
    fn cap_prefers_evicting_finished_over_running() {
        let reg = SubAgentRegistry::with_cap(2);
        let obs = reg.observer();
        // Two running agents fill the cap.
        let r1 = obs.on_start("run1", None, 0);
        let _r2 = obs.on_start("run2", None, 0);
        // Mark r1 finished so it is the preferred eviction victim.
        obs.on_finish(r1, "done", None);
        // A third start must evict the oldest FINISHED agent (r1), not the
        // still-running run2.
        let _r3 = obs.on_start("run3", None, 0);
        let snap = reg.snapshot();
        assert_eq!(snap.len(), 2);
        // The finished run1 was evicted; the still-running run2 + new run3 remain.
        let names: Vec<String> = snap.iter().map(|a| a.agent_type.clone()).collect();
        assert_eq!(names, vec!["run2".to_string(), "run3".to_string()]);
    }

    #[test]
    fn cap_temporarily_overflows_instead_of_evicting_running_agents() {
        let reg = SubAgentRegistry::with_cap(2);
        let obs = reg.observer();
        let r1 = obs.on_start("run1", None, 0);
        let _r2 = obs.on_start("run2", None, 1);
        let _r3 = obs.on_start("run3", None, 2);

        let running = reg.snapshot();
        assert_eq!(running.len(), 3);
        assert!(running
            .iter()
            .all(|agent| agent.status == SubAgentStatus::Running));

        obs.on_finish(r1, "done", None);
        let trimmed = reg.snapshot();
        assert_eq!(trimmed.len(), 2);
        assert_eq!(
            trimmed
                .iter()
                .map(|agent| agent.agent_type.as_str())
                .collect::<Vec<_>>(),
            vec!["run2", "run3"]
        );
    }
}
