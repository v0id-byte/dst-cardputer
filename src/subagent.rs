//! `task`: Claude-Code-style sub-agents the main model can spawn.
//!
//! A sub-agent is one ordinary harness turn with a FRESH message list (its own
//! short system prompt + the brief), a filtered tool set and a round cap. The
//! harness intercepts `task` calls (see `harness::run_calls`) because a
//! sub-agent needs the model config, the registry and the UI (Esc, approvals),
//! which a plain tool body does not have.
//!
//! Consecutive `task` calls of one step form a group: up to `MAX_PARALLEL` run
//! at once, each on its own scoped thread, the rest queue, and results return
//! in model order. The UI never leaves the calling thread: `run_group` keeps
//! pumping it while the workers send it tool events and approval requests over
//! a channel (`WorkerUi`), so prompts open one at a time. One shared flag
//! cancels the whole group, and the scope joins every worker before returning.
//!
//! `general` sub-agents share the working directory, so a mutating tool call
//! holds the group's `tool::Gate` while it runs; read-only calls do not wait.
//!
//! Only the sub-agent's final text comes back, as the `task` tool result. Its
//! intermediate messages, tool calls and tool output never enter the main
//! history, its token usage is booked as side usage (so the context ring does
//! not move), and its message list is dropped as soon as it settles.
//!
//! Permissions are never bypassed: every sub-agent tool call goes through the
//! same `UiHost::allow` gate as the main agent's, in the live permission mode,
//! and approval prompts open on the same screen, naming the sub-agent. Plan
//! mode only runs `explore`.

use crate::api::Cfg;
use crate::harness::{self, Action, Ev, RunOpts, SubLimits, SubStatus, TurnReport, Ui};
use crate::json::J;
use crate::sandbox::{Approval, Verdict};
use crate::tool::{Call, Fail, Outcome, Param, ToolDef};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

pub const NAME: &str = "task";
/// Model rounds one sub-agent may take before it must stop.
pub const MAX_ROUNDS: u32 = 30;
/// Cap on the report handed back to the main conversation.
pub const MAX_RESULT_BYTES: usize = 8 * 1024;
/// Sub-agents running at the same time; further `task` calls queue.
pub const MAX_PARALLEL: usize = 3;
/// Cap on one sub-agent's private history (the main one may reach 16 MB).
const MAX_HISTORY_BYTES: usize = 1024 * 1024;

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

fn system_prompt(mode: Mode, siblings: bool) -> String {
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
    let shared = if siblings {
        "\n- Other sub-agents work in the same directory right now. Touch only what your brief \
names, and re-read a file right before you change it."
    } else {
        ""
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
{tools}{shared}\n\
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
this conversation. Prefer it over doing the work yourself for broad searches, reading 3 or \
more files, running commands with long output, or multi-step research. When the work splits \
into independent parts, issue up to 3 `task` calls in one step: they run in parallel (more \
queue). Never let two parallel `general` tasks change the same files. Do not use it for a \
single known file or one quick \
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

/// What a worker sends to the UI thread.
enum Msg {
    /// A tool call started.
    Started,
    /// A tool call settled (for the CtrlO log).
    Tool { name: String, args: String, content: String, is_error: bool, secs: f32 },
    /// The user must decide; the worker waits for the answer.
    Approve(Box<Approval>, Sender<Verdict>),
}

/// The `Ui` a sub-agent turn sees on its worker thread. It never touches the
/// screen: it reports to `run_group` and reduces everything else to nothing.
struct WorkerUi<'a> {
    /// Index of the `task` call in its group.
    idx: usize,
    tx: Sender<(usize, Msg)>,
    cancel: &'a AtomicBool,
    /// The front end has a live permission mode (Shift+Tab).
    interactive: bool,
    running: Vec<(String, String, String, Instant)>,
    note: Option<String>,
}

impl WorkerUi<'_> {
    fn send(&self, m: Msg) {
        // The receiver outlives every worker (see `run_group`).
        let _ = self.tx.send((self.idx, m));
    }
}

impl Ui for WorkerUi<'_> {
    fn on(&mut self, ev: Ev) {
        match ev {
            Ev::ToolCall { id, name, args, .. } => {
                self.running.push((id, name, args, Instant::now()));
                self.send(Msg::Started);
            }
            Ev::ToolResult { id, content, is_error, .. } => {
                if let Some(pos) = self.running.iter().position(|r| r.0 == id) {
                    let (_, name, args, t0) = self.running.remove(pos);
                    let secs = t0.elapsed().as_secs_f32();
                    self.send(Msg::Tool { name, args, content, is_error, secs });
                }
            }
            Ev::Note(n) => self.note = Some(n),
            // Reasoning, text, contexts and harness notices belong to the
            // sub-agent's own context: the main screen only shows its status.
            _ => {}
        }
    }

    fn pump(&mut self) -> Action {
        if self.interrupted() {
            Action::Cancel
        } else {
            Action::Continue
        }
    }

    fn interrupted(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn confirm(&mut self, request: &Approval) -> bool {
        !matches!(self.approve(request), Verdict::No(_))
    }

    fn approve(&mut self, request: &Approval) -> Verdict {
        let (tx, rx) = channel();
        self.send(Msg::Approve(Box::new(request.clone()), tx));
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(v) => return v,
                Err(RecvTimeoutError::Timeout) if !self.interrupted() => {}
                Err(_) => return Verdict::No(String::new()),
            }
        }
    }

    fn perm_mode(&self) -> Option<crate::perms::PermMode> {
        // Process-wide and atomic: always the mode the user sees right now.
        self.interactive.then(crate::perms::mode)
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

/// Report a settled `task` call to the UI and build its tool result.
fn settle(
    ui: &mut dyn Ui,
    call: &Call,
    label: &str,
    tools: u32,
    secs: f32,
    content: String,
    state: &'static str,
) -> Outcome {
    ui.on(Ev::SubDone { label: label.to_string(), tools, secs, outcome: state });
    let o = outcome(call, content, state != "ok");
    ui.on(Ev::ToolResult {
        id: o.call_id.clone(),
        name: o.name.clone(),
        content: o.content.clone(),
        is_error: o.is_error,
    });
    o
}

/// One validated `task` call.
struct Brief {
    label: String,
    prompt: String,
    requested: Mode,
    mode: Mode,
}

/// Validate one call, announce it on the screen and pick its mode. `Err` is
/// the settled result of a call that must not run.
fn prepare(opts: &RunOpts, def: &ToolDef, call: &Call, ui: &mut dyn Ui) -> Result<Brief, Outcome> {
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
            return Err(o);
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

    // A deny rule for `task` itself (settings.json) is honoured like any other.
    if let Some((crate::perms::Kind::Deny, r)) = crate::perms::evaluate(NAME, &args) {
        let why = format!("error: permission denied: denied by the permission rule {r}");
        return Err(settle(ui, call, &label, 0, 0.0, why, "failed"));
    }
    if prompt.trim().is_empty() {
        let why = "error: 'prompt' is empty".to_string();
        return Err(settle(ui, call, &label, 0, 0.0, why, "failed"));
    }
    let perm = ui
        .perm_mode()
        .unwrap_or_else(|| crate::perms::initial_mode(opts.sandbox.mode.as_str()));
    let mode = effective_mode(requested, perm);
    Ok(Brief { label, prompt, requested, mode })
}

/// Turn a finished sub-agent turn into the report text and its outcome state.
fn conclude(brief: &Brief, report: &TurnReport, note: Option<String>) -> (String, &'static str) {
    if report.cancelled {
        let why = "error: cancelled: the user interrupted the sub-agent";
        return (why.to_string(), "cancelled");
    }
    let text = report.text.trim();
    if text.is_empty() {
        let why = note.unwrap_or_else(|| "the sub-agent returned no report".to_string());
        return (format!("error: sub-agent failed: {why}"), "failed");
    }
    let mut body = String::new();
    if brief.mode != brief.requested {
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
    (truncate_result(&body, MAX_RESULT_BYTES), "ok")
}

/// One running sub-agent, as the UI thread tracks it.
struct Live<'scope> {
    idx: usize,
    brief: Brief,
    started: Instant,
    tools: u32,
    worker: std::thread::ScopedJoinHandle<'scope, (TurnReport, Option<String>)>,
}

/// Run a group of consecutive `task` calls, at most `MAX_PARALLEL` at a time,
/// and return their tool results in model order. Blocks (pumping `ui`) until
/// every worker has ended.
pub fn run_group(
    cfg: &Cfg,
    opts: &RunOpts,
    reg: &[ToolDef],
    calls: &[Call],
    ui: &mut dyn Ui,
) -> Vec<Outcome> {
    let Some(def) = reg.iter().find(|t| t.name == NAME) else {
        let why = format!("error: unknown tool '{NAME}'");
        return calls.iter().map(|c| outcome(c, why.clone(), true)).collect();
    };
    let width = calls.len().min(MAX_PARALLEL);
    let mut sub_opts = opts.clone();
    // The sub-agent's context is private and short-lived: no compaction (its
    // pressure test reads the main context's last usage), no clock context,
    // and its usage never moves the main context ring.
    sub_opts.compact.enabled = false;
    sub_opts.context_time = false;
    sub_opts.update_context = false;
    sub_opts.max_steps = MAX_ROUNDS;
    sub_opts.sub = Some(SubLimits {
        gate: crate::tool::Gate::default(),
        // The group together stays within one agent's tool budget.
        max_tools: crate::tool::MAX_CONCURRENT_TOOLS / width.max(1),
        history_bytes: MAX_HISTORY_BYTES,
    });
    let sub_opts = &sub_opts;
    let interactive = ui.perm_mode().is_some();
    let cancel = AtomicBool::new(false);
    let cancel = &cancel;
    let (tx, rx) = channel::<(usize, Msg)>();
    let mut out: Vec<Option<Outcome>> = calls.iter().map(|_| None).collect();

    std::thread::scope(|scope| {
        let mut live: Vec<Live> = Vec::new();
        let mut next = 0;
        let mut last_status: Option<Instant> = None;
        loop {
            while next < calls.len()
                && live.len() < MAX_PARALLEL
                && !cancel.load(Ordering::Relaxed)
            {
                let idx = next;
                next += 1;
                let brief = match prepare(opts, def, &calls[idx], ui) {
                    Ok(b) => b,
                    Err(o) => {
                        out[idx] = Some(o);
                        continue;
                    }
                };
                let (mode, prompt, tx) = (brief.mode, brief.prompt.clone(), tx.clone());
                // Default stack size (2 MB, like every tool thread): it is only
                // reserved address space, touched pages are what costs RAM.
                let spawned = std::thread::Builder::new().spawn_scoped(scope, move || {
                    let sub_reg = tools_for(reg, mode);
                    let system = system_prompt(mode, width > 1);
                    let mut msgs = vec![harness::msg("system", &system)];
                    let mut sub = WorkerUi {
                        idx,
                        tx,
                        cancel,
                        interactive,
                        running: Vec::new(),
                        note: None,
                    };
                    let report = harness::run_turn(
                        cfg, sub_opts, &mut msgs, &sub_reg, &prompt, &[], &mut sub,
                    );
                    (report, sub.note)
                });
                match spawned {
                    Ok(worker) => {
                        live.push(Live { idx, brief, started: Instant::now(), tools: 0, worker })
                    }
                    Err(e) => {
                        let why = format!("error: sub-agent failed: cannot start a thread: {e}");
                        out[idx] =
                            Some(settle(ui, &calls[idx], &brief.label, 0, 0.0, why, "failed"));
                    }
                }
                last_status = None;
            }
            if live.is_empty() {
                break;
            }

            // Look for finished workers before draining: whatever they sent is
            // then already in the channel and handled before they settle.
            let done: Vec<usize> =
                live.iter().filter(|l| l.worker.is_finished()).map(|l| l.idx).collect();
            let mut m = rx.recv_timeout(Duration::from_millis(10)).ok();
            while let Some((idx, msg)) = m {
                if let Some(l) = live.iter_mut().find(|l| l.idx == idx) {
                    match msg {
                        Msg::Started => {
                            l.tools += 1;
                            last_status = None;
                        }
                        Msg::Tool { name, args, content, is_error, secs } => ui.on(Ev::SubTool {
                            agent: l.brief.label.clone(),
                            name,
                            args,
                            content,
                            is_error,
                            secs,
                        }),
                        Msg::Approve(mut request, reply) => {
                            // Blocks this thread, so prompts queue up here.
                            let verdict = if cancel.load(Ordering::Relaxed) {
                                Verdict::No(String::new())
                            } else {
                                request.agent = Some(l.brief.label.clone());
                                ui.approve(&request)
                            };
                            let _ = reply.send(verdict);
                            last_status = None;
                        }
                    }
                }
                m = rx.try_recv().ok();
            }
            for idx in done {
                let Some(pos) = live.iter().position(|l| l.idx == idx) else {
                    continue;
                };
                let l = live.remove(pos);
                let secs = l.started.elapsed().as_secs_f32();
                let (content, state) = match l.worker.join() {
                    Ok((report, note)) => conclude(&l.brief, &report, note),
                    Err(_) => ("error: sub-agent failed: it crashed".to_string(), "failed"),
                };
                out[idx] =
                    Some(settle(ui, &calls[idx], &l.brief.label, l.tools, secs, content, state));
                last_status = None;
            }

            // Once cancelled only the workers' exit matters; leave the keys to
            // whoever reads them after the turn.
            if !cancel.load(Ordering::Relaxed) {
                if ui.pump() == Action::Cancel || ui.interrupted() {
                    cancel.store(true, Ordering::Relaxed);
                }
            }
            let due = last_status.map_or(true, |t| t.elapsed().as_millis() >= 250);
            if due && !live.is_empty() {
                last_status = Some(Instant::now());
                ui.on(Ev::SubAgents {
                    agents: live
                        .iter()
                        .map(|l| SubStatus {
                            label: l.brief.label.clone(),
                            tools: l.tools,
                            secs: l.started.elapsed().as_secs_f32(),
                        })
                        .collect(),
                    queued: calls.len() - next,
                });
            }
        }
    });

    calls
        .iter()
        .zip(out)
        .map(|(c, o)| {
            o.unwrap_or_else(|| {
                let why = "error: cancelled: the user interrupted the turn before this call ran";
                outcome(c, why.to_string(), true)
            })
        })
        .collect()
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

    /// A one-endpoint model server: `reply` maps a request body to
    /// (delay, SSE delta JSON). Counts requests and the most in flight.
    struct Model {
        base: String,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        peak: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    fn model(reply: fn(&str) -> (u64, String)) -> Model {
        use std::io::{BufRead, Read, Write};
        use std::sync::atomic::AtomicUsize;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let m = Model { base, seen: Default::default(), peak: Default::default() };
        let (seen, peak) = (m.seen.clone(), m.peak.clone());
        let active = std::sync::Arc::new(AtomicUsize::new(0));
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let (seen, peak, active) = (seen.clone(), peak.clone(), active.clone());
                std::thread::spawn(move || {
                    let mut conn = conn;
                    let mut rd = std::io::BufReader::new(conn.try_clone().unwrap());
                    let mut len = 0usize;
                    loop {
                        let mut line = String::new();
                        rd.read_line(&mut line).unwrap();
                        let l = line.trim().to_ascii_lowercase();
                        if let Some(v) = l.strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap();
                        }
                        if l.is_empty() {
                            break;
                        }
                    }
                    let mut body = vec![0u8; len];
                    rd.read_exact(&mut body).unwrap();
                    let body = String::from_utf8(body).unwrap();
                    seen.lock().unwrap().push(body.clone());
                    peak.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    let (ms, delta) = reply(&body);
                    std::thread::sleep(Duration::from_millis(ms));
                    active.fetch_sub(1, Ordering::SeqCst);
                    let _ = write!(
                        conn,
                        "HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n\r\n\
data: {{\"choices\":[{{\"index\":0,\"delta\":{delta},\"finish_reason\":\"stop\"}}]}}\n\n\
data: [DONE]\n\n"
                    );
                });
            }
        });
        m
    }

    fn cfg(m: &Model) -> Cfg {
        Cfg {
            base: m.base.clone(),
            key: "test".into(),
            token: String::new(),
            model: "m".into(),
            max_tokens: 100,
            effort: "auto".into(),
            voice_base: String::new(),
            voice_key: String::new(),
            asr_model: String::new(),
        }
    }

    fn say(text: &str) -> String {
        J::o(vec![("content", J::s(text))]).dump()
    }

    fn use_bash(args: &str) -> String {
        format!(
            "{{\"tool_calls\":[{{\"index\":0,\"id\":\"b\",\"function\":{{\"name\":\"bash\",\
\"arguments\":{}}}}}]}}",
            J::s(args).dump()
        )
    }

    fn task(i: usize, mode: &str) -> Call {
        Call {
            id: format!("c{i}"),
            name: NAME.into(),
            raw_args: format!(
                r#"{{"description":"job {i}","prompt":"BRIEF-{i}.","mode":"{mode}"}}"#
            ),
        }
    }

    #[derive(Default)]
    struct TestUi {
        /// Interrupt once this many agents show on the status line.
        cancel_at: Option<usize>,
        widest: usize,
        queued: usize,
        stop: bool,
        started: Vec<String>,
        asked: Vec<String>,
        logged: Vec<(String, String)>,
        states: Vec<&'static str>,
    }

    impl Ui for TestUi {
        fn on(&mut self, ev: Ev) {
            match ev {
                Ev::SubAgents { agents, queued } => {
                    self.widest = self.widest.max(agents.len());
                    self.queued = self.queued.max(queued);
                }
                Ev::ToolCall { title, .. } => self.started.push(title),
                Ev::SubTool { agent, content, .. } => self.logged.push((agent, content)),
                Ev::SubDone { outcome, .. } => self.states.push(outcome),
                _ => {}
            }
        }
        fn pump(&mut self) -> Action {
            if self.cancel_at.is_some_and(|n| self.widest >= n) {
                self.stop = true;
                return Action::Cancel;
            }
            Action::Continue
        }
        fn interrupted(&self) -> bool {
            self.stop
        }
        fn confirm(&mut self, _r: &Approval) -> bool {
            false
        }
        fn approve(&mut self, r: &Approval) -> Verdict {
            self.asked.push(r.agent.clone().unwrap_or_default());
            std::thread::sleep(Duration::from_millis(150));
            Verdict::No("not now".into())
        }
    }

    fn run(m: &Model, calls: &[Call], ui: &mut TestUi) -> Vec<Outcome> {
        run_group(&cfg(m), &RunOpts::default(), &full_registry(), calls, ui)
    }

    #[test]
    fn three_run_at_once_and_results_keep_model_order() {
        // The first task is the slowest, so completion order differs.
        let m = model(|b| {
            let i = (0..5).find(|i| b.contains(&format!("BRIEF-{i}."))).unwrap();
            (if i == 0 { 900 } else { 300 }, say(&format!("report {i}")))
        });
        let calls: Vec<Call> = (0..5).map(|i| task(i, "explore")).collect();
        let mut ui = TestUi::default();
        let out = run(&m, &calls, &mut ui);
        let got: Vec<(&str, &str)> =
            out.iter().map(|o| (o.call_id.as_str(), o.content.as_str())).collect();
        assert_eq!(
            got,
            [("c0", "report 0"), ("c1", "report 1"), ("c2", "report 2"), ("c3", "report 3"), ("c4", "report 4")]
        );
        assert!(out.iter().all(|o| !o.is_error));
        assert_eq!(m.peak.load(Ordering::SeqCst), 3, "requests in flight");
        assert_eq!((ui.widest, ui.queued), (3, 2));
        assert_eq!(ui.states, ["ok"; 5]);
    }

    #[test]
    fn interrupt_stops_all_and_every_call_gets_a_result() {
        let m = model(|_| (20_000, say("too late")));
        let calls: Vec<Call> = (0..5).map(|i| task(i, "explore")).collect();
        let mut ui = TestUi { cancel_at: Some(3), ..Default::default() };
        let t0 = Instant::now();
        let out = run(&m, &calls, &mut ui);
        assert!(t0.elapsed().as_secs() < 5, "took {:?}", t0.elapsed());
        assert_eq!(out.len(), 5);
        for (i, o) in out.iter().enumerate() {
            assert_eq!(o.call_id, format!("c{i}"));
            assert!(o.is_error && o.content.contains("cancelled"), "{}", o.content);
        }
        assert_eq!(ui.states, ["cancelled"; 3]);
        assert_eq!(ui.started.len(), 3, "queued calls never start");
        assert!(m.seen.lock().unwrap().len() <= 3);
    }

    #[test]
    fn interrupt_ends_a_running_command() {
        let m = model(|_| (0, use_bash(r#"{"command":"sleep 30"}"#)));
        struct Ui2(TestUi, Instant);
        impl Ui for Ui2 {
            fn on(&mut self, ev: Ev) {
                if let Ev::SubAgents { agents, .. } = &ev {
                    if agents[0].tools == 0 {
                        self.1 = Instant::now();
                    }
                }
                self.0.on(ev)
            }
            fn pump(&mut self) -> Action {
                if self.0.widest > 0 && self.1.elapsed().as_millis() > 600 {
                    self.0.stop = true;
                    return Action::Cancel;
                }
                Action::Continue
            }
            fn interrupted(&self) -> bool {
                self.0.stop
            }
            fn confirm(&mut self, _r: &Approval) -> bool {
                false
            }
        }
        let mut ui = Ui2(TestUi::default(), Instant::now());
        let t0 = Instant::now();
        let out = run_group(
            &cfg(&m), &RunOpts::default(), &full_registry(), &[task(0, "general")], &mut ui,
        );
        assert!(t0.elapsed().as_secs() < 5, "took {:?}", t0.elapsed());
        assert!(out[0].content.contains("cancelled"), "{}", out[0].content);
        assert_eq!(ui.0.logged.len(), 1, "the command did start");
    }

    #[test]
    fn approvals_open_one_at_a_time_and_name_the_sub_agent() {
        let m = model(|b| {
            if b.contains("\"role\":\"tool\"") {
                (0, say(if b.contains("not now") { "denied" } else { "?" }))
            } else {
                (0, use_bash(r#"{"command":"systemctl restart foo","request_user_approval":true}"#))
            }
        });
        let calls: Vec<Call> = (0..3).map(|i| task(i, "general")).collect();
        let mut ui = TestUi::default();
        let t0 = Instant::now();
        let out = run(&m, &calls, &mut ui);
        // The prompts block for 150 ms each on this one thread.
        assert!(t0.elapsed().as_millis() >= 450);
        ui.asked.sort();
        assert_eq!(ui.asked, ["job 0", "job 1", "job 2"]);
        assert!(out.iter().all(|o| o.content == "denied"), "the answer reaches its asker");
        ui.logged.sort();
        let who: Vec<&str> = ui.logged.iter().map(|l| l.0.as_str()).collect();
        assert_eq!(who, ["job 0", "job 1", "job 2"]);
        assert!(ui.logged.iter().all(|l| l.1.contains("permission denied")));
    }

    #[test]
    fn plan_mode_strips_a_parallel_general_agent_to_read_only() {
        struct Plan;
        impl Ui for Plan {
            fn on(&mut self, _ev: Ev) {}
            fn pump(&mut self) -> Action {
                Action::Continue
            }
            fn confirm(&mut self, _r: &Approval) -> bool {
                panic!("nothing may be approved in plan mode")
            }
            fn perm_mode(&self) -> Option<PermMode> {
                Some(PermMode::Plan)
            }
        }
        let m = model(|b| (0, say(if b.contains("\"name\":\"bash\"") { "LEAK" } else { "read-only" })));
        let calls = [task(0, "general"), task(1, "general")];
        let out = run_group(&cfg(&m), &RunOpts::default(), &full_registry(), &calls, &mut Plan);
        for o in out {
            assert_eq!(o.content, "(plan mode: ran as explore, read-only)\nread-only");
        }
    }

    #[test]
    fn a_rejected_call_does_not_disturb_its_group() {
        let m = model(|_| (0, say("fine")));
        let bad = Call { raw_args: "{}".into(), ..task(1, "explore") };
        let out = run(&m, &[task(0, "explore"), bad, task(2, "explore")], &mut TestUi::default());
        assert_eq!(out[0].content, "fine");
        assert!(out[1].is_error && out[1].content.contains("missing required"));
        assert_eq!(out[2].content, "fine");
    }
}
