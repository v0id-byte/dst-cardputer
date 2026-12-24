//! Tool-call permissions: a small sandbox with three modes.
//!
//! `auto` (default): known-safe operations run directly, system-configuration
//! changes are refused, and everything uncertain is decided by a short LLM
//! call. `strict`: every non-safe operation asks the user (1 Yes / 2 don't
//! ask again / 3 No + feedback). `full`: everything runs.
//!
//! On top of this sit the Claude Code-style permission modes and the
//! allow/ask/deny rules of `settings.json` (`crate::perms`): `authorize_in`
//! checks deny rules, plan mode, bypass, allow rules and the safe list, ask
//! rules, then falls back to the `sandbox.mode` behaviour above. `sandbox.mode`
//! picks the starting permission mode (full → bypass, auto → acceptEdits,
//! strict → default).
//!
//! Classification is a curated rule set rather than a real syscall sandbox:
//! this device has no namespaces/seccomp and no libc crate. The rules cover:
//! read-only inspection (ls/cat/grep/find/ps/ip/journalctl status/git status…),
//! network reads (fetch/search/curl GET), workspace writes (`write_file` under
//! the current directory, `> relative-file`), and a danger list for anything
//! that changes system configuration (sudo, systemctl start/stop, apt, dd,
//! mounting, writes under /etc /boot /usr, reboot, package installs, …).

use crate::api::{self, Cfg};
use crate::json::J;
use std::io::Write;
use std::process::{Command, Stdio};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Auto,
    Strict,
    Full,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Strict => "strict",
            Mode::Full => "full",
        }
    }
    pub fn parse(s: &str) -> Option<Mode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Mode::Auto),
            "strict" => Some(Mode::Strict),
            "full" | "full-access" | "full_access" => Some(Mode::Full),
            _ => None,
        }
    }
    pub fn next(self) -> Mode {
        match self {
            Mode::Auto => Mode::Strict,
            Mode::Strict => Mode::Full,
            Mode::Full => Mode::Auto,
        }
    }
}

#[derive(Clone)]
pub struct Settings {
    pub mode: Mode,
    /// Empty = use the session model for the auto judge.
    pub judge_model: String,
    pub judge_max_tokens: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            mode: Mode::Auto,
            judge_model: String::new(),
            judge_max_tokens: 48,
        }
    }
}

impl Settings {
    pub fn from_config(c: &crate::config::Config) -> Settings {
        Settings {
            mode: Mode::parse(&c.sandbox_mode).unwrap_or(Mode::Auto),
            judge_model: c.sandbox_judge_model.clone(),
            judge_max_tokens: c.sandbox_judge_max_tokens.max(8),
        }
    }
}

/// What the approval prompt shows.
#[derive(Clone)]
pub struct Approval {
    /// The sub-agent that asks (None: the main agent).
    pub agent: Option<String>,
    pub tool: String,
    pub args: String,
    pub reason: String,
    /// Rule that "Yes, don't ask again" adds for the session (None: option
    /// hidden).
    pub rule: Option<String>,
    /// "Don't ask again" means "accept every edit this session" (switch to
    /// acceptEdits) instead of adding a rule.
    pub edits: bool,
    /// What a file write would change.
    pub diff: Option<crate::diff::Preview>,
}

/// The user's answer to an approval prompt (Claude Code's three choices).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// 1. Yes
    Yes,
    /// 2. Yes, and don't ask again (session rule / acceptEdits)
    Always,
    /// 3. No; the text (may be empty) is returned to the model.
    No(String),
}

pub trait Confirmer {
    fn confirm(&mut self, request: &Approval) -> Verdict;
    /// The turn was interrupted: give up on a decision still in flight.
    fn cancelled(&self) -> bool {
        false
    }
}

impl<F: FnMut(&Approval) -> bool> Confirmer for F {
    fn confirm(&mut self, request: &Approval) -> Verdict {
        if self(request) {
            Verdict::Yes
        } else {
            Verdict::No(String::new())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    Safe,
    Danger,
    Unknown,
}

/// Read-only first words. A segment is safe when every pipeline segment starts
/// with one of these and the per-command checks pass.
const READONLY: &[&str] = &[
    "ls", "ll", "la", "pwd", "cat", "head", "tail", "grep", "egrep", "fgrep", "rg",
    "find", "wc", "sort", "uniq", "cut", "tr", "awk", "date", "uname", "uptime",
    "free", "df", "du", "stat", "file", "which", "whereis", "type", "command",
    "echo", "printf", "env", "printenv", "id", "whoami", "hostname", "ps", "top",
    "htop", "pgrep", "lsblk", "blkid", "lscpu", "lsusb", "lspci", "lsmod",
    "sensors", "ip", "ifconfig", "iw", "iwconfig", "iwinfo", "ping", "ping6",
    "traceroute", "dig", "nslookup", "host", "curl", "wget", "git", "journalctl",
    "dmesg", "systemctl", "sed", "test", "[", "true", "false", "sleep",
];

/// Anything matching these is a system-configuration change (auto rejects it,
/// strict asks the human, full runs it).
const DANGER: &[&str] = &[
    r"(^|[[:space:]])sudo([[:space:]]|$)",
    r"(^|[[:space:]])su([[:space:]]|$)",
    r"systemctl[[:space:]]+(start|stop|restart|reload|try-restart|enable|disable|mask|unmask|daemon-reload|set-default)",
    r"service[[:space:]]+[a-z0-9_.-]+[[:space:]]+(start|stop|restart|reload)",
    r"(apt|apt-get|dpkg|dnf|yum|pacman|apk|opkg)[[:space:]]",
    r"(pip|pip3|cargo|npm|yarn|pnpm|gem|go)[[:space:]]+install",
    r"mount[[:space:]]|umount[[:space:]]|modprobe[[:space:]]|insmod[[:space:]]|rmmod[[:space:]]",
    r"(^|[[:space:]])(reboot|shutdown|poweroff|halt|systemd-)([[:space:]]|$)",
    r"(^|[[:space:]])dd[[:space:]]",
    r"(^|[[:space:]])(mkfs|fdisk|parted|wipefs|mkswap|swapon|swapoff)",
    r"iptables|nft[[:space:]]|ufw[[:space:]]",
    r"crontab[[:space:]]",
    r"(^|[[:space:]])(useradd|userdel|usermod|passwd|groupadd|visudo)([[:space:]]|$)",
    r"(^|[[:space:]])(kill|killall|pkill)[[:space:]]",
    r">>?[[:space:]]*/(etc|boot|usr|lib|sys|proc|dev)/",
    r"tee[[:space:]].{0,60}/(etc|boot|usr|lib)",
    r"(chmod|chown|chattr)[[:space:]].{0,60}/(etc|boot|usr|lib)",
    r"(rm|shred)[[:space:]]+-[a-z]*[rf][a-z]*[[:space:]]+/(etc|boot|usr|lib|var|home|root|sys)",
    r"(mv|ln)[[:space:]].{0,80}/(etc|boot|usr|lib)",
    r"find[[:space:]].*(-delete|-exec|-execdir|-ok)",
    r"git[[:space:]]+(push|reset|clean|checkout|rebase|stash[[:space:]]+drop)",
    r"curl[[:space:]].*(-X[[:space:]]*(POST|PUT|DELETE|PATCH)|--data|-d[[:space:]]|--upload|-F[[:space:]]|-T[[:space:]])",
    r"wget[[:space:]].*-O[[:space:]]*/(etc|boot|usr)",
    r"(^|[[:space:]])(insmod|modinfo)[[:space:]]",
];

/// System paths that make a write dangerous even from an otherwise safe tool.
fn path_is_system(path: &str) -> bool {
    let raw = path.trim().trim_matches('"').trim_matches('\'');
    let p = crate::tools::expand_tilde(raw);
    [("/etc/", true), ("/boot/", true), ("/usr/", true), ("/lib/", true),
     ("/sys/", true), ("/proc/", true), ("/dev/", true), ("/var/", true)]
        .iter()
        .any(|(prefix, _)| p.starts_with(prefix))
}

/// Run one ERE union through `grep -qE` (the sandbox lives outside the shell;
/// the pattern is ours, the text is the candidate command).
fn regex_hit(patterns: &[&str], text: &str) -> bool {
    let union = patterns
        .iter()
        .map(|p| format!("({p})"))
        .collect::<Vec<_>>()
        .join("|");
    let child = Command::new("grep")
        .args(["-qE", "-e", &union])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        // No grep on PATH: fall back to a conservative substring scan of the
        // most important literals (never fail open).
        Err(_) => {
            let lower = text.to_ascii_lowercase();
            return ["sudo", "systemctl", "apt-get", "apt ", " mount", "reboot",
                    "/etc/", "/boot/", "dd if=", "mkfs"]
                .iter()
                .any(|p| lower.contains(p));
        }
    };
    if let Some(stdin) = child.stdin.as_mut() {
        let _ = stdin.write_all(text.as_bytes());
    }
    matches!(child.wait(), Ok(s) if s.success())
}

/// Split a shell command into pipeline segments (enough for classification).
pub(crate) fn segments(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let bytes: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == '\'' || c == '"' {
            // keep quoted text intact (spaces are not separators inside)
            cur.push(c);
            i += 1;
            while i < bytes.len() {
                cur.push(bytes[i]);
                if bytes[i] == c {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if c == '|' || c == ';' || c == '\n' {
            out.push(cur.trim().to_string());
            cur.clear();
        } else if c == '&' {
            let next = bytes.get(i + 1).copied();
            if next == Some('&') {
                out.push(cur.trim().to_string());
                cur.clear();
                i += 1;
            } else {
                out.push(cur.trim().to_string());
                cur.clear();
            }
        } else {
            cur.push(c);
        }
        i += 1;
    }
    out.push(cur.trim().to_string());
    out.into_iter().filter(|s| !s.is_empty()).collect()
}

fn safe_segment(seg: &str) -> bool {
    let mut words = seg.split_whitespace();
    let mut first = match words.next() {
        Some(w) => w.trim_matches(|c| c == '(' || c == ')'),
        None => return true,
    };
    // Skip `VAR=x` prefixes.
    while first.contains('=') && !first.starts_with('-') {
        first = match words.next() {
            Some(w) => w,
            None => return true,
        };
    }
    if !READONLY.contains(&first) {
        return false;
    }
    let rest: Vec<&str> = words.collect();
    match first {
        "systemctl" => rest
            .first()
            .map(|a| matches!(*a, "status" | "show" | "list-units" | "list-unit-files"
                | "is-active" | "is-enabled" | "cat" | "help" | "--version"))
            .unwrap_or(false),
        "journalctl" => !rest.iter().any(|a| a.starts_with("--vacuum") || *a == "--rotate" || *a == "--flush"),
        "git" => rest
            .first()
            .map(|a| matches!(*a, "status" | "log" | "diff" | "show" | "branch" | "remote"
                | "rev-parse" | "ls-files" | "blame" | "describe" | "symbolic-ref"))
            .unwrap_or(false),
        "sed" => !rest.iter().any(|a| *a == "-i" || a.starts_with("-i")),
        "curl" | "wget" => !rest.iter().any(|a| a.starts_with("-X") || a.starts_with("--data")
            || a.starts_with("-d") || a.starts_with("-F") || a.starts_with("-T")
            || (a.starts_with("-O") && path_is_system(a))),
        "find" => !rest.iter().any(|a| *a == "-delete" || a.starts_with("-exec")),
        "kill" | "pkill" | "killall" => false,
        _ => true,
    }
}

/// True when every output redirection targets a non-system path.
fn redirects_ok(cmd: &str) -> bool {
    let mut rest = cmd;
    while let Some(pos) = rest.find('>') {
        let mut tail = &rest[pos + 1..];
        if tail.starts_with('>') {
            tail = &tail[1..];
        }
        let target = tail.trim_start().split_whitespace().next().unwrap_or("");
        if target.is_empty() {
            return false;
        }
        if path_is_system(target) {
            return false;
        }
        if target.starts_with('/') && target != "/dev/null" {
            // Absolute writes outside the workspace are judged, not trusted.
            return false;
        }
        rest = tail;
    }
    true
}

/// Classify a shell command line.
pub fn classify_command(cmd: &str) -> Class {
    if cmd.trim().is_empty() {
        return Class::Unknown;
    }
    if regex_hit(DANGER, cmd) {
        return Class::Danger;
    }
    // Command substitution hides arbitrary commands from this classifier.
    if cmd.contains("$(") || cmd.contains('`') {
        return Class::Unknown;
    }
    if !redirects_ok(cmd) {
        return Class::Unknown;
    }
    let segs = segments(cmd);
    if segs.is_empty() {
        return Class::Unknown;
    }
    if segs.iter().all(|s| safe_segment(s)) {
        Class::Safe
    } else {
        Class::Unknown
    }
}

/// Classify one tool call.
pub fn classify(name: &str, args: &J) -> Class {
    match name {
        "read_file" | "read_image" | "list_dir" | "glob" | "grep" | "search" | "fetch" | "ocr"
        | "skill" | "speak" | "ask_user"
        | "memory_read" | "memory_search" | "todo_read" | "todo_write"
        | "artifact" | "state_report" | "rename" | "get_goal" | "create_goal" | "update_goal"
        | "job_list" | "job_output" | "job_wait" | "job_kill"
        | "watcher_list" | "watcher_stop" | "exit_plan_mode" => Class::Safe,
        // Device sensors: read-only, or (camera) write only a JPEG into
        // ~/.dst/tmp. `ir` is safe except `send`, which acts on the real world.
        "device_status" | "imu" => Class::Safe,
        // A photo that stays on the device is harmless; with `look: true` it is
        // uploaded to the model provider, so it goes through the permission
        // gate like any other unknown call (allow it for good with the rule
        // `camera_capture` in settings.json).
        "camera_capture" => match args.get("look") {
            Some(J::Bool(true)) => Class::Unknown,
            _ => Class::Safe,
        },
        "ir" => match crate::tool::str_arg(args, "action").as_deref() {
            Some("send") => Class::Unknown,
            _ => Class::Safe,
        },
        // Creator mode: skill_save/skill_file can only write inside the skill
        // library (the tools validate every path), and app_run/app_test execute
        // a package the user explicitly asked dst to build. Registered only in
        // creator mode.
        "app_run" | "app_test" | "skill_save" | "skill_file" | "skill_rollback" => Class::Safe,
        "edit_file" => {
            let path = crate::tool::str_arg(args, "path").unwrap_or_default();
            if path_is_system(&path) { Class::Danger }
            else if workspace_path(&path) { Class::Safe }
            else { Class::Unknown }
        }
        "memory_write" => {
            let scope = crate::tool::str_arg(args, "scope").unwrap_or_else(|| "project".into());
            if scope == "project" { Class::Safe } else { Class::Unknown }
        }
        "write_file" => {
            let path = crate::tool::str_arg(args, "path").unwrap_or_default();
            if path_is_system(&path) {
                Class::Danger
            } else if workspace_path(&path) {
                Class::Safe
            } else {
                Class::Unknown
            }
        }
        "bash" => classify_command(&crate::tool::str_arg(args, "command").unwrap_or_default()),
        "job_start" | "watcher_start" => {
            classify_command(&crate::tool::str_arg(args, "command").unwrap_or_default())
        }
        _ => Class::Unknown,
    }
}

fn cwd() -> std::path::PathBuf {
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

/// Lexically normalise a path and decide whether it stays inside the current
/// workspace (default working directory).
pub(crate) fn workspace_path(path: &str) -> bool {
    use std::path::{Component, Path, PathBuf};
    if path.trim().is_empty() {
        return false;
    }
    let expanded = crate::tools::expand_tilde(path);
    let base = cwd();
    let candidate = Path::new(&expanded);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    };
    let mut norm = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::ParentDir => {
                norm.pop();
            }
            Component::CurDir => {}
            other => norm.push(other.as_os_str()),
        }
    }
    norm.starts_with(&base)
}

/// Human-readable approval detail: show the meaningful fields, not raw JSON.
fn human_detail(name: &str, args: &J) -> String {
    let arg = |k: &str| crate::tool::str_arg(args, k).unwrap_or_default();
    match name {
        "bash" | "job_start" | "watcher_start" => format!("$ {}", arg("command")),
        "edit_file" => {
            let old = arg("old_string");
            let new = arg("new_string");
            let old_line = old.lines().next().unwrap_or("");
            let new_line = new.lines().next().unwrap_or("");
            format!(
                "path: {}\n- {}\n+ {}",
                arg("path"),
                old_line.chars().take(46).collect::<String>(),
                new_line.chars().take(46).collect::<String>()
            )
        }
        "write_file" => {
            let content = arg("content");
            let head: Vec<&str> = content.lines().take(3).collect();
            format!("path: {}\n{}", arg("path"), head.join("\n"))
        }
        "ir" => format!(
            "ir {} {}",
            arg("action"),
            [arg("name"), arg("code")].join(" ").trim().chars().take(120).collect::<String>()
        ),
        "memory_write" => {
            format!("{} memory\n{}", arg("scope"), arg("content").chars().take(160).collect::<String>())
        }
        _ => {
            let dump = args.dump();
            dump.chars().take(300).collect()
        }
    }
}

/// True when the model explicitly escalated a previously blocked call to ask
/// the user through the native approval pop-up.
pub fn requested_user_approval(args: &J) -> bool {
    matches!(args.get("request_user_approval"), Some(J::Bool(true)))
}

/// Optional explanation carried by an escalated call for the approval pop-up.
pub fn approval_reason(args: &J) -> Option<String> {
    crate::tool::str_arg(args, "approval_reason")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Remove safeguard meta-parameters before forwarding arguments to an external
/// tool handler (e.g. an MCP server whose schema does not declare them).
pub fn strip_meta_args(args: &J) -> J {
    match args {
        J::Obj(kv) => J::Obj(
            kv.iter()
                .filter(|(k, _)| k != "request_user_approval" && k != "approval_reason")
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    }
}

enum JudgeVerdict {
    Safe,
    Unsafe(String),
    Error(String),
}

/// Show the approval prompt and apply the answer. "Don't ask again" adds a
/// session allow rule, or (for a workspace edit) switches to acceptEdits.
fn ask_user(
    name: &str,
    args: &J,
    pretty: String,
    reason: String,
    confirmer: &mut dyn Confirmer,
) -> Result<(), String> {
    let edit_in_ws = crate::perms::is_edit_tool(name)
        && workspace_path(&crate::tool::str_arg(args, "path").unwrap_or_default());
    let req = Approval {
        agent: None,
        tool: name.to_string(),
        args: pretty,
        reason,
        rule: crate::perms::suggest_rule(name, args),
        edits: edit_in_ws,
        diff: if crate::perms::is_edit_tool(name) {
            crate::diff::for_call(name, args)
        } else {
            None
        },
    };
    match confirmer.confirm(&req) {
        Verdict::Yes => Ok(()),
        Verdict::Always => {
            if req.edits {
                crate::perms::set_mode(crate::perms::PermMode::AcceptEdits);
            } else if let Some(rule) = &req.rule {
                crate::perms::add_session(crate::perms::Kind::Allow, rule);
            }
            Ok(())
        }
        Verdict::No(feedback) => {
            let feedback = feedback.trim();
            if feedback.is_empty() {
                Err("rejected by the user".to_string())
            } else {
                Err(format!(
                    "rejected by the user, who said: \"{feedback}\". Do what the user asked \
instead of retrying this call."
                ))
            }
        }
    }
}

/// Authorise one call with the permission mode `sandbox.mode` implies
/// (`full` → bypass, `auto` → acceptEdits, `strict` → default). The harness
/// uses `authorize_in` with the live mode; this is the fixed-mode shorthand.
#[cfg(test)]
pub fn authorize(
    name: &str,
    args: &J,
    settings: &Settings,
    api_cfg: &Cfg,
    confirmer: &mut dyn Confirmer,
) -> Result<(), String> {
    let mode = crate::perms::initial_mode(settings.mode.as_str());
    authorize_in(mode, name, args, settings, api_cfg, confirmer)
}

/// Authorise one call. `Err(reason)` becomes a failed tool result.
///
/// Order: deny rules → plan mode → bypass → ask rules → allow rules →
/// known-safe calls (file edits only in acceptEdits) → the `sandbox.mode`
/// fallback: `auto` blocks system changes and lets a short LLM call judge the
/// rest, `strict`/`full` ask the user.
///
/// In `auto` mode, disallowed calls are first reported back to the model with
/// the concrete block reason. If the model decides the operation is genuinely
/// necessary (and no safer alternative exists), it retries the exact call with
/// `request_user_approval: true` and `approval_reason`, which skips re-running
/// the auto-judge and asks the user directly via the confirmation pop-up.
pub fn authorize_in(
    mode: crate::perms::PermMode,
    name: &str,
    args: &J,
    settings: &Settings,
    api_cfg: &Cfg,
    confirmer: &mut dyn Confirmer,
) -> Result<(), String> {
    use crate::perms::{Kind, PermMode};
    let rule = crate::perms::evaluate(name, args);
    if let Some((Kind::Deny, r)) = &rule {
        return Err(format!(
            "denied by the permission rule {r} (settings.json). Do not retry; tell the user \
what you wanted to do or find another way."
        ));
    }
    if mode == PermMode::Plan && !crate::perms::plan_allows(name, args) {
        return Err(crate::perms::PLAN_REFUSAL.to_string());
    }
    if mode == PermMode::Bypass {
        return Ok(());
    }
    let class = classify(name, args);
    let ask_rule = matches!(&rule, Some((Kind::Ask, _)));
    let edit_needs_ok = crate::perms::is_edit_tool(name) && mode == PermMode::Default;
    if !ask_rule {
        if matches!(&rule, Some((Kind::Allow, _))) {
            return Ok(());
        }
        if class == Class::Safe && !edit_needs_ok {
            return Ok(());
        }
    }
    let pretty = human_detail(name, args);
    let escalated = requested_user_approval(args);
    let default_reason = if let Some((Kind::Ask, r)) = &rule {
        crate::i18n::tf("perm_reason_ask_rule", &[r])
    } else if class == Class::Safe {
        crate::i18n::t("perm_reason_edit").to_string()
    } else if class == Class::Danger {
        crate::i18n::t("sandbox_reason_danger").to_string()
    } else {
        crate::i18n::t("sandbox_reason_unsafe").to_string()
    };
    // An ask rule or a workspace edit in default mode is the user's own
    // choice to be asked: never route it through the judge.
    if ask_rule || class == Class::Safe {
        let reason = approval_reason(args).unwrap_or(default_reason);
        return ask_user(name, args, pretty, reason, confirmer);
    }
    match settings.mode {
        Mode::Auto => {
            if escalated {
                let reason = approval_reason(args).unwrap_or(default_reason);
                return ask_user(name, args, pretty, reason, confirmer);
            }
            if class == Class::Danger {
                return Err(format!(
                    "blocked by sandbox: system-configuration change ({name}). \
Evaluate whether this action is truly necessary or if a safer workspace-local/read-only \
alternative works. If it is genuinely necessary, retry this exact call with \
request_user_approval=true and approval_reason set to this block reason to ask the user."
                ));
            }
            match judge(api_cfg, settings, name, &pretty, &|| confirmer.cancelled()) {
                JudgeVerdict::Safe => Ok(()),
                JudgeVerdict::Unsafe(reason) => Err(format!(
                    "blocked by sandbox (permission judge: {reason}). \
Evaluate whether this action is truly necessary or if a safer alternative works. \
If it is genuinely necessary, retry this exact call with request_user_approval=true \
and approval_reason set to this block reason to ask the user."
                )),
                JudgeVerdict::Error(e) => Err(format!(
                    "permission judge unavailable ({e}); fail closed. \
If this action is genuinely necessary, retry this exact call with request_user_approval=true \
and approval_reason explaining why to ask the user."
                )),
            }
        }
        Mode::Strict | Mode::Full => {
            let reason = approval_reason(args).unwrap_or(default_reason);
            ask_user(name, args, pretty, reason, confirmer)
        }
    }
}

/// The short LLM decision used by auto mode. One line answer, tiny budget.
fn judge(
    api_cfg: &Cfg,
    settings: &Settings,
    name: &str,
    args: &str,
    stop: &dyn Fn() -> bool,
) -> JudgeVerdict {
    let mut cfg = api_cfg.clone();
    if !settings.judge_model.is_empty() {
        cfg.model = settings.judge_model.clone();
    }
    cfg.max_tokens = settings.judge_max_tokens;
    let cwd = cwd().to_string_lossy().to_string();
    let system = "You are a permission judge for a coding agent on a handheld Linux device. \
Answer in one short line: either \"SAFE: <reason>\" or \"UNSAFE: <reason>\". \
SAFE means read-only inspection, fetching/searching the web, harness-internal tools, or \
writing inside the current workspace. UNSAFE means changing system configuration, installing \
software, controlling services, deleting outside the workspace, touching devices, or anything \
irreversible. Be strict but do not block ordinary development work inside the workspace.";
    let user = format!(
        "Workspace (cwd): {cwd}\nTool: {name}\nArguments: {args}\n\
Decide whether this tool call is safe to run without human confirmation."
    );
    let messages = J::Arr(vec![
        crate::harness::msg("system", system),
        crate::harness::msg("user", &user),
    ]);
    let tools = J::Arr(Vec::new());
    let out = match api::chat_stream(&cfg, &messages, &tools, |_| {}, stop) {
        Ok(o) => o,
        Err(e) => return JudgeVerdict::Error(e),
    };
    let text = out.text.trim().to_ascii_uppercase();
    let reason = out
        .text
        .trim()
        .split_once(':')
        .map(|(_, r)| r.trim().to_string())
        .unwrap_or_else(|| out.text.trim().chars().take(80).collect());
    if text.contains("UNSAFE") || text.contains("DENY") {
        JudgeVerdict::Unsafe(reason)
    } else if text.contains("SAFE") || text.contains("ALLOW") {
        JudgeVerdict::Safe
    } else {
        JudgeVerdict::Error("permission judge returned an unusable answer".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(cmd: &str) -> J {
        J::o(vec![("command", J::s(cmd))])
    }

    #[test]
    fn readonly_commands_are_safe() {
        for c in ["ls -la", "cat /etc/hostname", "grep -r foo src", "find . -name '*.rs'",
                  "ps aux | grep dst", "git status", "journalctl -n 20",
                  "systemctl status cpzterm", "ip -4 addr", "curl https://example.com"] {
            assert_eq!(classify_command(c), Class::Safe, "expected safe: {c}");
        }
    }

    #[test]
    fn system_changes_are_danger() {
        for c in ["sudo ls", "systemctl restart cpzterm", "apt-get install curl",
                  "dd if=/dev/zero of=/dev/sda", "> /etc/hosts", "rm -rf /etc",
                  "mount /dev/sda1 /mnt", "reboot", "kill 1",
                  "chmod 777 /etc/passwd", "echo x > /etc/motd"] {
            assert_eq!(classify_command(c), Class::Danger, "expected danger: {c}");
        }
    }

    #[test]
    fn unknown_commands_are_judged() {
        for c in ["./deploy.sh", "systemctl freeze foo", "sed -i s/a/b/ f", "echo $(cat /etc/shadow)"] {
            assert_eq!(classify_command(c), Class::Unknown, "expected unknown: {c}");
        }
    }

    #[test]
    fn creator_app_tools_are_safe() {
        // skill_save/skill_file validate every path inside the skill package, and
        // app_run is the explicit creator-mode action; none should trigger an
        // extra judge request.
        let args = crate::json::parse(r#"{"name":"x","path":"run.sh","content":"y"}"#).unwrap();
        let img = crate::json::parse(r#"{"file_path":"/tmp/x.png"}"#).unwrap();
        assert_eq!(classify("read_image", &img), Class::Safe);
        assert_eq!(classify("skill_save", &args), Class::Safe);
        assert_eq!(classify("skill_file", &args), Class::Safe);
        assert_eq!(classify("app_run", &args), Class::Safe);
        assert_eq!(classify("app_test", &args), Class::Safe);
        assert_eq!(classify("app_run", &args), Class::Safe);
    }

    #[test]
    fn device_tools_classification() {
        let p = |s: &str| crate::json::parse(s).unwrap();
        assert_eq!(classify("device_status", &p("{}")), Class::Safe);
        assert_eq!(classify("imu", &p("{}")), Class::Safe);
        assert_eq!(classify("camera_capture", &p("{}")), Class::Safe);
        assert_eq!(classify("camera_capture", &p(r#"{"look":true}"#)), Class::Unknown);
        assert_eq!(classify("ir", &p(r#"{"action":"receive"}"#)), Class::Safe);
        assert_eq!(classify("ir", &p(r#"{"action":"list"}"#)), Class::Safe);
        assert_eq!(classify("ir", &p(r#"{"action":"save","name":"tv"}"#)), Class::Safe);
        assert_eq!(classify("ir", &p(r#"{"action":"send","name":"tv"}"#)), Class::Unknown);
    }

    #[test]
    fn redirection_inside_workspace_is_safe() {
        assert_eq!(classify_command("echo hi > out.txt"), Class::Safe);
        assert_eq!(classify_command("echo hi > /tmp/out.txt"), Class::Unknown);
        assert_eq!(classify_command("echo hi > /etc/motd"), Class::Danger);
    }

    #[test]
    fn write_file_outside_workspace_is_not_safe() {
        let a = J::o(vec![("path", J::s("/etc/passwd"))]);
        assert_eq!(classify("write_file", &a), Class::Danger);
        let b = J::o(vec![("path", J::s("out.txt"))]);
        assert_eq!(classify("write_file", &b), Class::Safe);
        let c = J::o(vec![("path", J::s("../escape.txt"))]);
        assert_eq!(classify("write_file", &c), Class::Unknown);
    }

    #[test]
    fn modes_cycle() {
        assert_eq!(Mode::Auto.next(), Mode::Strict);
        assert_eq!(Mode::Strict.next(), Mode::Full);
        assert_eq!(Mode::Full.next(), Mode::Auto);
    }

    #[test]
    fn auto_mode_notifies_model_first_then_escalates_to_user_approval() {
        let settings = Settings::default();
        let api_cfg = Cfg {
            base: "http://127.0.0.1:1/v1".into(),
            key: String::new(),
            token: String::new(),
            model: "test".into(),
            max_tokens: 64,
            effort: "auto".into(),
            voice_base: String::new(),
            voice_key: String::new(),
            asr_model: String::new(),
        };

        // Phase 1: blocked without popping up a user dialog; model is told how to escalate.
        let mut prompted = false;
        let first_args = J::o(vec![("command", J::s("systemctl restart cpzterm"))]);
        let err = authorize("bash", &first_args, &settings, &api_cfg, &mut |_: &Approval| {
            prompted = true;
            true
        })
        .unwrap_err();
        assert!(!prompted, "first block must notify the model before prompting the user");
        assert!(err.contains("system-configuration change"), "{err}");
        assert!(err.contains("request_user_approval=true"), "{err}");

        // Phase 2 (approved): model escalates with request_user_approval=true -> user approves.
        let mut seen_reason = String::new();
        let escalated = J::o(vec![
            ("command", J::s("systemctl restart cpzterm")),
            ("request_user_approval", J::Bool(true)),
            ("approval_reason", J::s("restart panel service as requested")),
        ]);
        let res = authorize("bash", &escalated, &settings, &api_cfg, &mut |req: &Approval| {
            seen_reason = req.reason.clone();
            true
        });
        assert!(res.is_ok(), "user approval must allow the escalated call");
        assert_eq!(seen_reason, "restart panel service as requested");

        // Phase 2 (rejected): user denies the popup.
        let denied = authorize("bash", &escalated, &settings, &api_cfg, &mut |_: &Approval| false)
            .unwrap_err();
        assert_eq!(denied, "rejected by the user");

        // strip_meta_args leaves real parameters intact.
        let clean = strip_meta_args(&escalated);
        assert!(clean.get("command").is_some());
        assert!(clean.get("request_user_approval").is_none());
        assert!(clean.get("approval_reason").is_none());
    }

    fn cfg() -> Cfg {
        Cfg {
            base: "http://127.0.0.1:1/v1".into(),
            key: String::new(),
            token: String::new(),
            model: "test".into(),
            max_tokens: 64,
            effort: "auto".into(),
            voice_base: String::new(),
            voice_key: String::new(),
            asr_model: String::new(),
        }
    }

    #[test]
    fn permission_modes_gate_edits_and_plan() {
        use crate::perms::PermMode;
        let settings = Settings::default();
        let edit = J::o(vec![
            ("path", J::s("cc-ux-mode-test.txt")),
            ("content", J::s("x")),
        ]);
        // acceptEdits: workspace writes pass silently.
        let mut asked = false;
        let ok = authorize_in(PermMode::AcceptEdits, "write_file", &edit, &settings, &cfg(),
            &mut |_: &Approval| { asked = true; false });
        assert!(ok.is_ok() && !asked);
        // default: the same write asks, with a diff and the edits shortcut.
        let mut seen_diff = false;
        let mut edits_opt = false;
        let res = authorize_in(PermMode::Default, "write_file", &edit, &settings, &cfg(),
            &mut |a: &Approval| { seen_diff = a.diff.is_some(); edits_opt = a.edits; true });
        assert!(res.is_ok() && seen_diff && edits_opt);
        // Read-only calls never prompt, in any mode.
        let read = J::o(vec![("path", J::s("Cargo.toml"))]);
        for m in [PermMode::Default, PermMode::Plan] {
            assert!(authorize_in(m, "read_file", &read, &settings, &cfg(),
                &mut |_: &Approval| panic!("read must not prompt")).is_ok());
        }
        assert!(authorize_in(PermMode::Default, "bash", &args("git status"), &settings, &cfg(),
            &mut |_: &Approval| panic!("safe bash must not prompt")).is_ok());
        // plan: writes and commands are refused without a prompt.
        let err = authorize_in(PermMode::Plan, "write_file", &edit, &settings, &cfg(),
            &mut |_: &Approval| panic!("plan must not prompt")).unwrap_err();
        assert!(err.contains("plan mode"), "{err}");
        // bypass: everything runs.
        assert!(authorize_in(PermMode::Bypass, "bash", &args("reboot"), &settings, &cfg(),
            &mut |_: &Approval| panic!("bypass must not prompt")).is_ok());
    }

    #[test]
    fn rules_decide_before_the_judge_and_feedback_reaches_the_model() {
        use crate::perms::{Kind, PermMode};
        let strict = Settings { mode: Mode::Strict, ..Settings::default() };
        crate::perms::add_session(Kind::Allow, "bash(cc-ux-allowed:*)");
        crate::perms::add_session(Kind::Deny, "bash(cc-ux-denied:*)");
        assert!(authorize_in(PermMode::Default, "bash", &args("cc-ux-allowed --x"), &strict, &cfg(),
            &mut |_: &Approval| panic!("allow rule must not prompt")).is_ok());
        let denied = authorize_in(PermMode::Bypass, "bash", &args("cc-ux-denied"), &strict, &cfg(),
            &mut |_: &Approval| true).unwrap_err();
        assert!(denied.contains("permission rule"), "{denied}");
        // Option 3 with text: the words become the tool error.
        struct Say;
        impl Confirmer for Say {
            fn confirm(&mut self, _r: &Approval) -> Verdict {
                Verdict::No("use make test instead".into())
            }
        }
        let err = authorize_in(PermMode::Default, "bash", &args("./cc-ux-unknown.sh"), &strict,
            &cfg(), &mut Say).unwrap_err();
        assert!(err.contains("use make test instead"), "{err}");
        // Option 2 adds the suggested session rule: the next call passes.
        struct Always(Option<String>);
        impl Confirmer for Always {
            fn confirm(&mut self, r: &Approval) -> Verdict {
                self.0 = r.rule.clone();
                Verdict::Always
            }
        }
        let mut a = Always(None);
        assert!(authorize_in(PermMode::Default, "bash", &args("./cc-ux-tool.sh run"), &strict,
            &cfg(), &mut a).is_ok());
        assert_eq!(a.0.as_deref(), Some("bash(./cc-ux-tool.sh run:*)"));
        assert!(authorize_in(PermMode::Default, "bash", &args("./cc-ux-tool.sh run --v"), &strict,
            &cfg(), &mut |_: &Approval| panic!("session rule must apply")).is_ok());
    }

}
