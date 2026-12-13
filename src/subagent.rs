//! `task`: Claude-Code-style sub-agents the main model can spawn.
//!
//! A sub-agent is one ordinary harness turn with a FRESH message list (its own
//! short system prompt + the brief), a filtered tool set and a round cap. It
//! runs in-process on the UI thread, one at a time: the harness intercepts
//! `task` calls (see `harness::run_calls`) because a sub-agent needs the model
//! config, the registry and the UI (Esc, approvals), which a plain tool body
//! running on a worker thread does not have.
//!
//! Only the sub-agent's final text comes back, as the `task` tool result. Its
//! intermediate messages, tool calls and tool output never enter the main
//! history, its token usage is booked as side usage (so the context ring does
//! not move), and its message list is dropped as soon as it settles.
//!
//! Permissions are never bypassed: every sub-agent tool call goes through the
//! same `UiHost::allow` gate as the main agent's, in the live permission mode,
//! and approval prompts open on the same screen. Plan mode only runs `explore`.

use crate::api::Cfg;
use crate::harness::{self, Action, Ev, RunOpts, Ui};
use crate::json::J;
use crate::tool::{Call, Fail, Outcome, Param, ToolDef};
use std::time::Instant;

pub const NAME: &str = "task";
/// Model rounds one sub-agent may take before it must stop.
pub const MAX_ROUNDS: u32 = 30;
/// Cap on the report handed back to the main conversation.
pub const MAX_RESULT_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Read-only tools (the `/btw` set).
    Explore,
    /// The main tool set minus recursion and foreground-only tools.
    General,
}

impl Mode {
    fn parse(s: &str) -> Mode {
        if s.trim() == "general" {
            Mode::General
        } else {
            Mode::Explore
        }
    }
}

/// Tools a `general` sub-agent never gets: itself (no recursion), anything
/// that prompts the user or takes over the screen, and state owned by the
/// foreground conversation (goals, schedules, watchers, the turn's todo list,
/// the session title, memory, creator-mode saves).
const GENERAL_EXCLUDED: &[&str] = &[
    NAME,
    "ask_user",
    "exit_plan_mode",
    "get_goal",
    "create_goal",
    "update_goal",
    "cron",
    "watch",
    "watcher_start",
    "watcher_list",
    "watcher_stop",
    "app_run",
    "artifact",
    "speak",
    "state_report",
    "rename",
    "todo_write",
    "memory_write",
    "skill_save",
    "skill_rollback",
    "skill_file",
];

/// Plan mode only allows read-only work, so a sub-agent there always explores.
pub fn effective_mode(requested: Mode, perm: crate::perms::PermMode) -> Mode {
    if perm == crate::perms::PermMode::Plan {
        Mode::Explore
    } else {
        requested
    }
}

/// The sub-agent's tool set: a filtered copy of the live registry, so the
/// endpoint capabilities and `disabled_tools` of the main agent still apply.
pub fn tools_for(reg: &[ToolDef], mode: Mode) -> Vec<ToolDef> {
    reg.iter()
        .filter(|t| t.name != NAME)
        .filter(|t| match mode {
            Mode::Explore => crate::tools::VIEW_TOOL_NAMES.contains(&t.name),
            Mode::General => !GENERAL_EXCLUDED.contains(&t.name),
        })
        .cloned()
        .collect()
}

/// Bound the report on a char boundary and say how much was cut.
pub fn truncate_result(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let mut end = cap;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n... [sub-agent report truncated: {} more bytes]",
        &text[..end],
        text.len() - end
    )
}

fn system_prompt(mode: Mode) -> String {
    let tools = match mode {
        Mode::Explore => {
            "- Mode: explore. Your tools are read-only (read/list/glob/grep, web reads); you \
cannot edit files or run commands. If the task needs that, say so in the report."
        }
        Mode::General => {
            "- Mode: general. Every tool call passes the same permission checks as the main \
agent's; a denied or rejected call is final: do not retry it, report it."
        }
    };
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    format!(
        "You are a sub-agent of dst, a coding and device agent on a handheld Cardputer Zero \
(Raspberry Pi CM0, 512 MB RAM). The main agent delegated one task to you. It sees only \
your final message, never your tool calls or their output.\n\
- Work autonomously with your tools until the task is done, then reply with ONE concise \
final report: the answer or findings first, with the concrete paths, line numbers, \
commands and results the main agent needs. No preamble, no step narration, well under \
8,000 characters.\n\
- You cannot ask the user anything and you have no screen. If you are blocked or \
information is missing, say exactly what is missing in the report.\n\
- Stay inside the brief. Batch independent read-only calls in one step; keep outputs \
bounded (the CPU is slow and RAM is tight).\n\
- Never claim something you did not verify with a tool result.\n\
{tools}\n\
- Working directory: {cwd}"
    )
}

/// The registered tool. Its body only runs where the harness does not
/// intercept the call (a scheduled cron turn, `--call`).
pub fn tool_def() -> ToolDef {
    ToolDef {
        name: NAME,
        description: "Delegate a self-contained task to a sub-agent that works in a fresh, \
separate context and returns only its final report, so the bulk of the work never enters \
this conversation. Use it for broad searches, reading many files, running commands with \
long output, or multi-step research. Do not use it for a single known file or one quick \
command: do those directly. The sub-agent cannot see this conversation or ask the user \
anything, so `prompt` must carry every detail it needs.",
        params: vec![
            Param::req(
                "description",
                "string",
                "Short label (3-6 words) shown on the screen while it runs.",
            ),
            Param::req(
                "prompt",
                "string",
                "Complete, self-contained brief: the goal, relevant paths and facts, and \
exactly what the report must contain.",
            ),
            Param::one_of_opt(
                "mode",
                "`explore`: read-only tools (read, list, glob, grep, web reads). `general`: \
the full tool set including edits and shell, every call under the same permission checks; \
use it only when the task must change or run something. Plan mode always runs `explore`.",
                &["explore", "general"],
            )
            .default_str("explore"),
        ],
        concurrency_safe: false,
        access: None,
        timeout_ms: 0,
        execute: |_| {
            Err(Fail::new(
                "task runs only inside an interactive turn; do the work directly here",
            ))
        },
        schema_override: None,
        dynamic: None,
        render: |_, _| String::new(),
        present: |a| crate::tool::str_arg(a, "description").unwrap_or_default(),
        post: None,
    }
}

/// Forwards keyboard, approvals and the permission mode to the main UI, and
/// reduces everything the sub-agent streams to a live status line plus CtrlO
/// log entries.
struct SubUi<'a> {
    inner: &'a mut dyn Ui,
    label: String,
    started: Instant,
    tools: u32,
    running: Vec<(String, String, String, Instant)>,
    last_status: Option<Instant>,
    note: Option<String>,
}

impl SubUi<'_> {
    fn status(&mut self, force: bool) {
        let due = self
            .last_status
            .map(|t| t.elapsed().as_millis() >= 250)
            .unwrap_or(true);
        if force || due {
            self.last_status = Some(Instant::now());
            self.inner.on(Ev::SubAgent {
                label: self.label.clone(),
                tools: self.tools,
                secs: self.started.elapsed().as_secs_f32(),
            });
        }
    }
}

impl Ui for SubUi<'_> {
    fn on(&mut self, ev: Ev) {
        match ev {
            Ev::ToolCall { id, name, args, .. } => {
                self.tools += 1;
                self.running.push((id, name, args, Instant::now()));
                self.status(true);
            }
            Ev::ToolResult { id, content, is_error, .. } => {
                if let Some(pos) = self.running.iter().position(|r| r.0 == id) {
                    let (_, name, args, t0) = self.running.remove(pos);
                    self.inner.on(Ev::SubTool {
                        name,
                        args,
                        content,
                        is_error,
                        secs: t0.elapsed().as_secs_f32(),
                    });
                }
                self.status(true);
            }
            Ev::Note(n) => self.note = Some(n),
            Ev::Thinking { .. } | Ev::ToolTick { .. } | Ev::Delta(_) => self.status(false),
            // Reasoning, text, contexts and harness notices belong to the
            // sub-agent's own context: the main screen only shows its status.
            _ => {}
        }
    }

    fn pump(&mut self) -> Action {
        self.status(false);
        self.inner.pump()
    }

    fn interrupted(&self) -> bool {
        self.inner.interrupted()
    }

    fn confirm(&mut self, request: &crate::sandbox::Approval) -> bool {
        self.inner.confirm(request)
    }

    fn approve(&mut self, request: &crate::sandbox::Approval) -> crate::sandbox::Verdict {
        let v = self.inner.approve(request);
        self.status(true);
        v
    }

    fn perm_mode(&self) -> Option<crate::perms::PermMode> {
        self.inner.perm_mode()
    }
}

fn outcome(call: &Call, content: String, is_error: bool) -> Outcome {
    Outcome {
        call_id: call.id.clone(),
        name: call.name.clone(),
        content,
        is_error,
        context: None,
        value: None,
    }
}

/// Run one `task` call to completion and return its tool result.
pub fn run_call(cfg: &Cfg, opts: &RunOpts, reg: &[ToolDef], call: &Call, ui: &mut dyn Ui) -> Outcome {
    let def = match reg.iter().find(|t| t.name == NAME) {
        Some(d) => d,
        None => return outcome(call, format!("error: unknown tool '{NAME}'"), true),
    };
    let args: J = match crate::tool::pre_execute(def, call) {
        Ok(a) => a,
        Err(reason) => {
            ui.on(Ev::ToolCall {
                id: call.id.clone(),
                name: NAME.to_string(),
                title: format!("{NAME} (rejected)"),
                args: call.raw_args.clone(),
            });
            let o = outcome(call, format!("error: {reason}"), true);
            ui.on(Ev::ToolResult {
                id: o.call_id.clone(),
                name: o.name.clone(),
                content: o.content.clone(),
                is_error: true,
            });
            return o;
        }
    };
    let label = crate::tool::str_arg(&args, "description")
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let prompt = crate::tool::str_arg(&args, "prompt").unwrap_or_default();
    let requested = Mode::parse(&crate::tool::str_arg(&args, "mode").unwrap_or_default());
    ui.on(Ev::ToolCall {
        id: call.id.clone(),
        name: NAME.to_string(),
        title: label.clone(),
        args: args.dump(),
    });
    let started = Instant::now();
    let settle = |ui: &mut dyn Ui, tools: u32, content: String, state: &'static str| {
        ui.on(Ev::SubDone {
            label: label.clone(),
            tools,
            secs: started.elapsed().as_secs_f32(),
            outcome: state,
        });
        let o = outcome(call, content, state != "ok");
        ui.on(Ev::ToolResult {
            id: o.call_id.clone(),
            name: o.name.clone(),
            content: o.content.clone(),
            is_error: o.is_error,
        });
        o
    };

    // A deny rule for `task` itself (settings.json) is honoured like any other.
    if let Some((crate::perms::Kind::Deny, r)) = crate::perms::evaluate(NAME, &args) {
        let why = format!("error: permission denied: denied by the permission rule {r}");
        return settle(ui, 0, why, "failed");
    }
    if prompt.trim().is_empty() {
        return settle(ui, 0, "error: 'prompt' is empty".to_string(), "failed");
    }

    let perm = ui
        .perm_mode()
        .unwrap_or_else(|| crate::perms::initial_mode(opts.sandbox.mode.as_str()));
    let mode = effective_mode(requested, perm);
    let sub_reg = tools_for(reg, mode);
    let mut sub_opts = opts.clone();
    // The sub-agent's context is private and short-lived: no compaction (its
    // pressure test reads the main context's last usage), no clock context,
    // and its usage never moves the main context ring.
    sub_opts.compact.enabled = false;
    sub_opts.context_time = false;
    sub_opts.update_context = false;
    sub_opts.max_steps = MAX_ROUNDS;
    let mut msgs = vec![harness::msg("system", &system_prompt(mode))];

    let mut sub = SubUi {
        inner: &mut *ui,
        label: label.clone(),
        started,
        tools: 0,
        running: Vec::new(),
        last_status: None,
        note: None,
    };
    sub.status(true);
    let report = harness::run_turn(cfg, &sub_opts, &mut msgs, &sub_reg, &prompt, &[], &mut sub);
    let tools = sub.tools;
    let note = sub.note.take();
    drop(msgs);
    drop(sub_reg);

    let text = report.text.trim();
    if report.cancelled {
        return settle(
            ui,
            tools,
            "error: cancelled: the user interrupted the sub-agent".to_string(),
            "cancelled",
        );
    }
    if text.is_empty() {
        let why = note.unwrap_or_else(|| "the sub-agent returned no report".to_string());
        return settle(ui, tools, format!("error: sub-agent failed: {why}"), "failed");
    }
    let mut body = String::new();
    if mode != requested {
        body.push_str("(plan mode: ran as explore, read-only)\n");
    }
    body.push_str(text);
    if report.limit_hit {
        body.push_str(&format!(
            "\n[the sub-agent hit its {MAX_ROUNDS}-round cap; this report may be incomplete]"
        ));
    } else if report.failed {
        body.push_str("\n[the sub-agent's last request failed; this report may be incomplete]");
    }
    settle(ui, tools, truncate_result(&body, MAX_RESULT_BYTES), "ok")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perms::PermMode;

    fn full_registry() -> Vec<ToolDef> {
        let caps = crate::config::Capabilities {
            web_tools: true,
            speech: true,
            asr: true,
        };
        let mut reg = crate::tools::registry(caps);
        reg.extend(crate::ask::tool_defs());
        reg.extend(crate::goal::tool_defs());
        reg.extend(crate::session::tool_defs());
        reg.extend(crate::bg::tool_defs());
        reg.extend(crate::instructions::tool_defs());
        reg.extend(crate::todo::tool_defs());
        reg.extend(crate::perms::tool_defs());
        reg.extend(crate::apps::tool_defs());
        reg.extend(crate::skills::tool_defs());
        reg.push(tool_def());
        reg
    }

    fn names(reg: &[ToolDef]) -> Vec<&'static str> {
        reg.iter().map(|t| t.name).collect()
    }

    #[test]
    fn no_sub_agent_can_spawn_another() {
        let reg = full_registry();
        assert!(names(&reg).contains(&NAME));
        for mode in [Mode::Explore, Mode::General] {
            assert!(!names(&tools_for(&reg, mode)).contains(&NAME), "{mode:?}");
        }
    }

    #[test]
    fn explore_is_read_only() {
        let reg = full_registry();
        let got = names(&tools_for(&reg, Mode::Explore));
        assert!(got.contains(&"read_file") && got.contains(&"grep"), "{got:?}");
        for t in &got {
            assert!(crate::tools::VIEW_TOOL_NAMES.contains(t), "{t} is not read-only");
        }
        for w in ["bash", "write_file", "edit_file", "job_start", "memory_write"] {
            assert!(!got.contains(&w), "{w} leaked into explore");
        }
    }

    #[test]
    fn general_drops_foreground_tools_but_keeps_work_tools() {
        let reg = full_registry();
        let got = names(&tools_for(&reg, Mode::General));
        for keep in ["bash", "read_file", "write_file", "edit_file", "grep", "job_start"] {
            assert!(got.contains(&keep), "{keep} missing from general");
        }
        for drop in [
            "ask_user",
            "exit_plan_mode",
            "create_goal",
            "update_goal",
            "get_goal",
            "cron",
            "watch",
            "watcher_start",
            "app_run",
            "artifact",
            "state_report",
            "todo_write",
        ] {
            assert!(!got.contains(&drop), "{drop} leaked into general");
        }
    }

    #[test]
    fn plan_mode_forces_explore() {
        assert_eq!(effective_mode(Mode::General, PermMode::Plan), Mode::Explore);
        assert_eq!(effective_mode(Mode::Explore, PermMode::Plan), Mode::Explore);
        assert_eq!(effective_mode(Mode::General, PermMode::Default), Mode::General);
        assert_eq!(effective_mode(Mode::General, PermMode::Bypass), Mode::General);
        // Every explore tool is one plan mode lets through.
        let reg = full_registry();
        for t in tools_for(&reg, effective_mode(Mode::General, PermMode::Plan)) {
            assert!(crate::perms::plan_allows(t.name, &J::o(vec![])), "{}", t.name);
        }
    }

    #[test]
    fn mode_defaults_to_explore() {
        assert_eq!(Mode::parse(""), Mode::Explore);
        assert_eq!(Mode::parse("bogus"), Mode::Explore);
        assert_eq!(Mode::parse("general"), Mode::General);
    }

    #[test]
    fn report_is_truncated_on_a_char_boundary() {
        assert_eq!(truncate_result("short", 8), "short");
        let long = "é".repeat(10); // 20 bytes
        let cut = truncate_result(&long, 5);
        assert!(cut.starts_with("éé"), "{cut}");
        assert!(cut.contains("truncated: 16 more bytes"), "{cut}");
        let big = "x".repeat(MAX_RESULT_BYTES + 100);
        let cut = truncate_result(&big, MAX_RESULT_BYTES);
        assert!(cut.len() < MAX_RESULT_BYTES + 80);
        assert!(cut.contains("100 more bytes"));
    }
}
