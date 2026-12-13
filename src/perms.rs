//! Claude-Code-style permissions: modes, persistent rules and plan mode.
//!
//! * **Modes** (cycled with Shift+Tab): `default` asks before file edits and
//!   non-safe calls, `acceptEdits` lets workspace file edits through, `plan`
//!   allows read-only tools only until the user approves a plan
//!   (`exit_plan_mode`), and `bypass` runs everything (only reachable when
//!   `sandbox.mode: full`).
//! * **Rules** in `~/.dst/settings.json` (and `./.dst/settings.json`, read
//!   only) use Claude Code's syntax: `bash(git status:*)`, `bash(ls:*)`,
//!   `edit_file(/home/me/proj/**)`, `fetch(domain:github.com)`, a bare tool
//!   name, or `mcp__server`. Lists are `allow`, `ask`, `deny`; deny wins, then
//!   ask, then allow. "Yes, don't ask again" adds a session rule; `/permissions`
//!   lists the rules and can persist a session rule to the user file.
//!
//! The judge/strict/full behaviour of `sandbox.mode` stays the fallback for
//! calls no rule covers; see `sandbox::authorize`.

use crate::json::J;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;

// ------------------------------------------------------------------ modes

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PermMode {
    Default,
    AcceptEdits,
    Plan,
    Bypass,
}

impl PermMode {
    pub fn as_str(self) -> &'static str {
        match self {
            PermMode::Default => "default",
            PermMode::AcceptEdits => "acceptEdits",
            PermMode::Plan => "plan",
            PermMode::Bypass => "bypass",
        }
    }

    pub fn parse(s: &str) -> Option<PermMode> {
        match s.trim().to_ascii_lowercase().replace(['-', '_'], "").as_str() {
            "default" | "normal" | "ask" => Some(PermMode::Default),
            "acceptedits" | "edits" | "auto" => Some(PermMode::AcceptEdits),
            "plan" => Some(PermMode::Plan),
            "bypass" | "bypasspermissions" | "full" => Some(PermMode::Bypass),
            _ => None,
        }
    }

    fn code(self) -> u8 {
        self as u8
    }

    fn from_code(c: u8) -> PermMode {
        match c {
            1 => PermMode::AcceptEdits,
            2 => PermMode::Plan,
            3 => PermMode::Bypass,
            _ => PermMode::Default,
        }
    }

    /// Shift+Tab order: default → acceptEdits → plan → (bypass) → default.
    pub fn next(self, bypass_ok: bool) -> PermMode {
        match self {
            PermMode::Default => PermMode::AcceptEdits,
            PermMode::AcceptEdits => PermMode::Plan,
            PermMode::Plan if bypass_ok => PermMode::Bypass,
            PermMode::Plan | PermMode::Bypass => PermMode::Default,
        }
    }
}

static MODE: AtomicU8 = AtomicU8::new(1);
static BYPASS_OK: AtomicBool = AtomicBool::new(false);
/// Mode the model was last told about (see `take_mode_note`).
static ANNOUNCED: AtomicU8 = AtomicU8::new(255);

pub fn mode() -> PermMode {
    PermMode::from_code(MODE.load(Ordering::Relaxed))
}

pub fn set_mode(m: PermMode) {
    let m = if m == PermMode::Bypass && !BYPASS_OK.load(Ordering::Relaxed) {
        PermMode::Default
    } else {
        m
    };
    MODE.store(m.code(), Ordering::Relaxed);
}

/// Shift+Tab: advance and return the new mode.
pub fn cycle() -> PermMode {
    let next = mode().next(BYPASS_OK.load(Ordering::Relaxed));
    set_mode(next);
    next
}

/// Mode a session starts in for a `sandbox.mode` value: `full` → bypass,
/// `auto` → acceptEdits (auto never asked for workspace writes),
/// `strict` → default.
pub fn initial_mode(sandbox_mode: &str) -> PermMode {
    match crate::sandbox::Mode::parse(sandbox_mode).unwrap_or(crate::sandbox::Mode::Auto) {
        crate::sandbox::Mode::Full => PermMode::Bypass,
        crate::sandbox::Mode::Auto => PermMode::AcceptEdits,
        crate::sandbox::Mode::Strict => PermMode::Default,
    }
}

/// Startup (and after `/config` changes the sandbox mode): load the rules and
/// pick the starting mode. `permissions.defaultMode` in settings.json wins
/// over the `sandbox.mode` mapping.
pub fn init(sandbox_mode: &str) {
    BYPASS_OK.store(
        crate::sandbox::Mode::parse(sandbox_mode) == Some(crate::sandbox::Mode::Full),
        Ordering::Relaxed,
    );
    reload();
    let configured = STORE
        .lock()
        .ok()
        .and_then(|s| s.as_ref().and_then(|s| s.default_mode));
    set_mode(configured.unwrap_or_else(|| initial_mode(sandbox_mode)));
    // The starting mode needs no note (the system prompt covers it); any
    // later change, Shift+Tab before the first message included, gets one.
    // Plan mode stays unannounced so the first message carries its note.
    if mode() != PermMode::Plan {
        let _ = ANNOUNCED.compare_exchange(255, mode().code(), Ordering::Relaxed, Ordering::Relaxed);
    }
}

/// One-line note for the model when the mode changed since it was last told,
/// prepended to the next user message (keeps the system prompt cache-stable).
pub fn take_mode_note() -> Option<String> {
    let m = mode();
    let prev = ANNOUNCED.swap(m.code(), Ordering::Relaxed);
    if prev == m.code() || (prev == 255 && m != PermMode::Plan) {
        return None;
    }
    Some(match m {
        PermMode::Plan => "[permission mode: plan — research with read-only tools only, then \
call exit_plan_mode with your plan; do not edit files or run commands until it is approved]"
            .to_string(),
        PermMode::AcceptEdits => {
            "[permission mode: acceptEdits — workspace file edits run without asking]".to_string()
        }
        PermMode::Default => {
            "[permission mode: default — file edits and non-safe commands ask the user first]"
                .to_string()
        }
        PermMode::Bypass => "[permission mode: bypass — every tool call runs]".to_string(),
    })
}

/// Compact status badge: (text, SGR). `default` shows nothing, like Claude Code.
pub fn badge(m: PermMode) -> Option<(&'static str, &'static str)> {
    match m {
        PermMode::Default => None,
        // Glyphs present in the panel fonts (Terminus + CJK fallback).
        PermMode::AcceptEdits => Some(("\u{25b8}\u{25b8} edits", "\x1b[1;35m")),
        PermMode::Plan => Some(("\u{2225} plan", "\x1b[1;36m")),
        PermMode::Bypass => Some(("!! bypass", "\x1b[1;31m")),
    }
}

// ------------------------------------------------------------------ plan mode

/// Tools that never change anything outside the harness: these are the only
/// calls plan mode lets through.
const PLAN_SAFE: &[&str] = &[
    "read_file", "read_image", "list_dir", "glob", "grep", "search", "fetch", "ocr",
    "skill", "ask_user", "memory_read", "memory_search", "todo_read", "todo_write",
    "artifact", "state_report", "rename", "get_goal", "job_list", "job_output", "job_wait",
    "watcher_list", "speak", "exit_plan_mode",
];

/// Plan mode allows read-only tools and read-only shell commands only.
pub fn plan_allows(name: &str, args: &J) -> bool {
    if PLAN_SAFE.contains(&name) {
        return true;
    }
    if name == "bash" {
        let cmd = crate::tool::str_arg(args, "command").unwrap_or_default();
        return crate::sandbox::classify_command(&cmd) == crate::sandbox::Class::Safe
            && !writes_by_redirect(&cmd);
    }
    false
}

/// A `>`/`>>` redirection to anything other than /dev/null or an fd dup.
fn writes_by_redirect(cmd: &str) -> bool {
    let mut rest = cmd;
    while let Some(pos) = rest.find('>') {
        let mut tail = &rest[pos + 1..];
        if let Some(t) = tail.strip_prefix('>') {
            tail = t;
        }
        let target = tail.trim_start();
        if !(target.starts_with('&') || target.starts_with("/dev/null")) {
            return true;
        }
        rest = tail;
    }
    false
}

pub const PLAN_REFUSAL: &str = "refused: plan mode is on, so only read-only tools may run. \
Finish researching, then call exit_plan_mode with your plan; once the user approves it you \
can edit files and run commands.";

pub fn is_edit_tool(name: &str) -> bool {
    matches!(name, "write_file" | "edit_file")
}

// ------------------------------------------------------------------ rules

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Allow,
    Ask,
    Deny,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Allow => "allow",
            Kind::Ask => "ask",
            Kind::Deny => "deny",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    User,
    Project,
    Session,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::User => "user",
            Source::Project => "project",
            Source::Session => "session",
        }
    }
}

/// One parsed rule: a tool selector plus an optional specifier.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Rule {
    pub tool: String,
    pub spec: Option<String>,
}

impl Rule {
    pub fn parse(s: &str) -> Option<Rule> {
        let s = s.trim();
        if s.is_empty() {
            return None;
        }
        match s.find('(') {
            Some(open) => {
                if !s.ends_with(')') {
                    return None;
                }
                let tool = canonical_tool(&s[..open]);
                let spec = s[open + 1..s.len() - 1].trim();
                if tool.is_empty() {
                    return None;
                }
                let spec = if spec.is_empty() || spec == "*" {
                    None
                } else {
                    Some(spec.to_string())
                };
                Some(Rule { tool, spec })
            }
            None => {
                let tool = canonical_tool(s);
                if tool.is_empty() || tool.contains(char::is_whitespace) {
                    None
                } else {
                    Some(Rule { tool, spec: None })
                }
            }
        }
    }

    pub fn display(&self) -> String {
        match &self.spec {
            Some(sp) => format!("{}({sp})", self.tool),
            None => self.tool.clone(),
        }
    }

    /// Does this rule select the tool `name` at all (ignoring the specifier)?
    fn covers_tool(&self, name: &str) -> bool {
        let t = self.tool.as_str();
        match t {
            "bash" => matches!(name, "bash" | "job_start" | "watcher_start"),
            // Like Claude Code's Edit rule: one rule covers every file writer.
            "edit_file" => is_edit_tool(name),
            _ => {
                if t == name {
                    return true;
                }
                // `mcp__server` selects every tool of that server;
                // `mcp__server__*` the same.
                if t.starts_with("mcp__") {
                    let base = t.trim_end_matches("__*").trim_end_matches('*');
                    let base = base.trim_end_matches("__");
                    return name.starts_with(&format!("{base}__"));
                }
                false
            }
        }
    }

    /// Match a single (already segmented) call. For bash, `cmd` is one
    /// pipeline segment.
    fn matches_subject(&self, name: &str, subject: Option<&str>) -> bool {
        let Some(spec) = &self.spec else {
            return true;
        };
        let Some(subject) = subject else {
            return false;
        };
        match self.tool.as_str() {
            "bash" => bash_spec_matches(spec, subject),
            "edit_file" | "read_file" | "list_dir" | "write_file" => {
                path_matches(spec, subject)
            }
            "fetch" => url_matches(spec, subject),
            _ => {
                let _ = name;
                glob_match(spec, subject)
            }
        }
    }
}

fn canonical_tool(s: &str) -> String {
    let t = s.trim().to_string();
    match t.to_ascii_lowercase().as_str() {
        "bash" | "shell" => "bash".into(),
        "edit" | "edit_file" | "write" | "write_file" | "multiedit" => "edit_file".into(),
        "read" | "read_file" => "read_file".into(),
        "fetch" | "webfetch" => "fetch".into(),
        "search" | "websearch" => "search".into(),
        _ => t,
    }
}

/// `git status:*` = prefix at a word boundary, `npm run *` = glob, anything
/// else = the exact command.
fn bash_spec_matches(spec: &str, cmd: &str) -> bool {
    let cmd = cmd.trim();
    if let Some(prefix) = spec.strip_suffix(":*") {
        let prefix = prefix.trim();
        return cmd == prefix
            || (cmd.starts_with(prefix)
                && cmd[prefix.len()..].starts_with(char::is_whitespace));
    }
    if spec.contains('*') {
        return wildcard(spec, cmd);
    }
    cmd == spec.trim()
}

/// `*` matches any run of characters (including spaces and `/`).
fn wildcard(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && p[pi] != '*' && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Path glob: `**` crosses directories, `*` and `?` stay inside one segment.
pub fn glob_match(pat: &str, text: &str) -> bool {
    fn rec(p: &[char], t: &[char]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        if p.len() >= 2 && p[0] == '*' && p[1] == '*' {
            // `**/` may also match zero directories.
            let rest = if p.len() >= 3 && p[2] == '/' { &p[3..] } else { &p[2..] };
            if rec(rest, t) {
                return true;
            }
            return (0..t.len()).any(|i| rec(&p[2..], &t[i + 1..]) || rec(rest, &t[i + 1..]));
        }
        match p[0] {
            '*' => {
                for i in 0..=t.len() {
                    if i > 0 && t[i - 1] == '/' {
                        break;
                    }
                    if rec(&p[1..], &t[i..]) {
                        return true;
                    }
                }
                false
            }
            '?' => !t.is_empty() && t[0] != '/' && rec(&p[1..], &t[1..]),
            c => !t.is_empty() && t[0] == c && rec(&p[1..], &t[1..]),
        }
    }
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    rec(&p, &t)
}

/// Lexically normalised absolute path (relative paths resolve against cwd).
pub fn abs_path(path: &str) -> String {
    use std::path::{Component, Path, PathBuf};
    let expanded = crate::tools::expand_tilde(path);
    let candidate = Path::new(&expanded);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(candidate)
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
    norm.display().to_string()
}

fn path_matches(spec: &str, path: &str) -> bool {
    let pat = abs_path(spec);
    // Keep a trailing `/**` that abs_path normalised away.
    let pat = if spec.ends_with("/**") && !pat.ends_with("/**") {
        format!("{}/**", pat.trim_end_matches('/'))
    } else {
        pat
    };
    let target = abs_path(path);
    if !pat.contains(['*', '?']) {
        return target == pat || target.starts_with(&format!("{}/", pat.trim_end_matches('/')));
    }
    glob_match(&pat, &target)
}

fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = rest.split(['/', '?', '#']).next()?;
    let host = host.rsplit('@').next()?;
    let host = host.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

fn url_matches(spec: &str, url: &str) -> bool {
    if let Some(domain) = spec.strip_prefix("domain:") {
        let domain = domain.trim().trim_start_matches("*.").to_ascii_lowercase();
        return match url_host(url) {
            Some(h) => h == domain || h.ends_with(&format!(".{domain}")),
            None => false,
        };
    }
    wildcard(spec, url)
}

/// The string a rule specifier is matched against, per tool.
fn subject(name: &str, args: &J) -> Option<String> {
    let key = match name {
        "bash" | "job_start" | "watcher_start" => "command",
        "write_file" | "edit_file" | "read_file" | "list_dir" | "read_image" => "path",
        "glob" | "grep" => "path",
        "fetch" => "url",
        "search" => "query",
        _ => return None,
    };
    crate::tool::str_arg(args, key)
}

/// Rule set from the settings files plus session rules.
#[derive(Default, Clone)]
pub struct Store {
    pub rules: Vec<(Kind, Rule, Source)>,
    pub default_mode: Option<PermMode>,
}

impl Store {
    pub fn add(&mut self, kind: Kind, rule: Rule, source: Source) {
        if !self.rules.iter().any(|(k, r, _)| *k == kind && *r == rule) {
            self.rules.push((kind, rule, source));
        }
    }

    /// Load the `permissions` block of one settings.json document.
    pub fn load_doc(&mut self, doc: &J, source: Source) {
        let Some(p) = doc.get("permissions") else { return };
        for (key, kind) in [("allow", Kind::Allow), ("ask", Kind::Ask), ("deny", Kind::Deny)] {
            if let Some(list) = p.get(key).and_then(|v| v.as_arr()) {
                for item in list {
                    if let Some(rule) = item.as_str().and_then(Rule::parse) {
                        self.add(kind, rule, source);
                    }
                }
            }
        }
        if let Some(m) = p.get("defaultMode").and_then(|v| v.as_str()).and_then(PermMode::parse) {
            self.default_mode = Some(m);
        }
    }

    fn any_rule(&self, kind: Kind, name: &str, subj: Option<&str>) -> Option<&Rule> {
        self.rules
            .iter()
            .filter(|(k, r, _)| *k == kind && r.covers_tool(name))
            .map(|(_, r, _)| r)
            .find(|r| r.matches_subject(name, subj))
    }

    /// Strongest rule decision for one call: deny > ask > allow. Shell
    /// commands are split into pipeline segments: any denied/asked segment
    /// decides, and an allow needs every segment covered (by a rule or by
    /// being a read-only command).
    pub fn evaluate(&self, name: &str, args: &J) -> Option<(Kind, String)> {
        let subj = subject(name, args);
        let is_shell = matches!(name, "bash" | "job_start" | "watcher_start");
        if is_shell {
            let cmd = subj.clone().unwrap_or_default();
            let mut segs = crate::sandbox::segments(&cmd);
            if segs.is_empty() {
                segs.push(cmd.clone());
            }
            for kind in [Kind::Deny, Kind::Ask] {
                // The whole line too, so `bash(sudo:*)` catches `sudo a | b`.
                let hit = std::iter::once(cmd.as_str())
                    .chain(segs.iter().map(|s| s.as_str()))
                    .find_map(|s| self.any_rule(kind, name, Some(s)));
                if let Some(r) = hit {
                    return Some((kind, r.display()));
                }
            }
            // Hidden commands defeat prefix rules.
            if cmd.contains("$(") || cmd.contains('`') {
                return None;
            }
            // Allow is judged per segment only: a whole-line prefix match
            // would let `npm test && rm -rf ~` through on `bash(npm test:*)`.
            // An exact compound rule (`bash(a && b)`) still matches the line.
            if segs.len() > 1 {
                if let Some(r) = self
                    .rules
                    .iter()
                    .filter(|(k, r, _)| *k == Kind::Allow && r.covers_tool(name))
                    .map(|(_, r, _)| r)
                    .find(|r| r.spec.as_deref().map(|sp| sp.trim() == cmd.trim()).unwrap_or(false))
                {
                    return Some((Kind::Allow, r.display()));
                }
            }
            let mut matched: Option<String> = None;
            for seg in &segs {
                match self.any_rule(Kind::Allow, name, Some(seg)) {
                    Some(r) => {
                        matched.get_or_insert_with(|| r.display());
                    }
                    None if crate::sandbox::classify_command(seg) == crate::sandbox::Class::Safe => {}
                    None => return None,
                }
            }
            return matched.map(|m| (Kind::Allow, m));
        }
        for kind in [Kind::Deny, Kind::Ask, Kind::Allow] {
            if let Some(r) = self.any_rule(kind, name, subj.as_deref()) {
                return Some((kind, r.display()));
            }
        }
        None
    }
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

pub fn settings_path() -> std::path::PathBuf {
    crate::config::home().join("settings.json")
}

pub fn project_settings_path() -> std::path::PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| ".".into())
        .join(".dst")
        .join("settings.json")
}

/// Re-read both settings files, keeping the session rules.
pub fn reload() {
    let mut store = Store::default();
    if let Ok(g) = STORE.lock() {
        if let Some(old) = g.as_ref() {
            for (k, r, s) in &old.rules {
                if *s == Source::Session {
                    store.add(*k, r.clone(), *s);
                }
            }
        }
    }
    for (path, source) in [(settings_path(), Source::User), (project_settings_path(), Source::Project)] {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Some(doc) = crate::json::parse(&text) {
                store.load_doc(&doc, source);
            }
        }
    }
    if let Ok(mut g) = STORE.lock() {
        *g = Some(store);
    }
}

fn with_store<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    let mut g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        *g = Some(Store::default());
    }
    f(g.as_mut().unwrap())
}

pub fn evaluate(name: &str, args: &J) -> Option<(Kind, String)> {
    with_store(|s| s.evaluate(name, args))
}

pub fn list() -> Vec<(Kind, String, Source)> {
    with_store(|s| s.rules.iter().map(|(k, r, src)| (*k, r.display(), *src)).collect())
}

/// "Yes, don't ask again": session-scoped allow rule.
pub fn add_session(kind: Kind, rule: &str) -> bool {
    match Rule::parse(rule) {
        Some(r) => {
            with_store(|s| s.add(kind, r, Source::Session));
            true
        }
        None => false,
    }
}

/// Remove one rule from memory and, for persisted user rules, from the file.
pub fn remove(kind: Kind, rule: &str, source: Source) -> Result<(), String> {
    with_store(|s| {
        s.rules
            .retain(|(k, r, src)| !(*k == kind && *src == source && r.display() == rule))
    });
    if source == Source::User {
        edit_user_file(|perm| {
            if let Some(J::Arr(items)) = perm_list_mut(perm, kind) {
                items.retain(|v| v.as_str().and_then(Rule::parse).map(|r| r.display()).as_deref() != Some(rule));
            }
        })?;
    }
    Ok(())
}

/// Write a rule into `~/.dst/settings.json` (and drop its session copy).
pub fn persist(kind: Kind, rule: &str) -> Result<(), String> {
    let parsed = Rule::parse(rule).ok_or_else(|| format!("invalid rule: {rule}"))?;
    let shown = parsed.display();
    edit_user_file(|perm| {
        if let Some(J::Arr(items)) = perm_list_mut(perm, kind) {
            if !items.iter().any(|v| v.as_str() == Some(shown.as_str())) {
                items.push(J::s(&shown));
            }
        }
    })?;
    with_store(|s| {
        s.rules.retain(|(k, r, src)| !(*k == kind && *r == parsed && *src == Source::Session));
        s.add(kind, parsed, Source::User);
    });
    Ok(())
}

fn perm_list_mut(perm: &mut J, kind: Kind) -> Option<&mut J> {
    if perm.get(kind.as_str()).and_then(|v| v.as_arr()).is_none() {
        perm.set(kind.as_str(), J::Arr(Vec::new()));
    }
    match perm {
        J::Obj(kv) => kv.iter_mut().find(|(k, _)| k == kind.as_str()).map(|(_, v)| v),
        _ => None,
    }
}

/// Read-modify-write the user settings file, preserving other keys.
fn edit_user_file(f: impl FnOnce(&mut J)) -> Result<(), String> {
    let path = settings_path();
    let mut doc = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| crate::json::parse(&t))
        .filter(|d| matches!(d, J::Obj(_)))
        .unwrap_or_else(|| J::Obj(Vec::new()));
    if !matches!(doc.get("permissions"), Some(J::Obj(_))) {
        doc.set("permissions", J::Obj(Vec::new()));
    }
    if let J::Obj(kv) = &mut doc {
        if let Some((_, perm)) = kv.iter_mut().find(|(k, _)| k == "permissions") {
            f(perm);
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut text = pretty(&doc, 0);
    text.push('\n');
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Indented JSON so the settings file stays hand-editable.
fn pretty(v: &J, depth: usize) -> String {
    let pad = "  ".repeat(depth + 1);
    let end = "  ".repeat(depth);
    match v {
        J::Obj(kv) if !kv.is_empty() => {
            let items: Vec<String> = kv
                .iter()
                .map(|(k, v)| format!("{pad}{}: {}", J::s(k).dump(), pretty(v, depth + 1)))
                .collect();
            format!("{{\n{}\n{end}}}", items.join(",\n"))
        }
        J::Arr(a) if !a.is_empty() => {
            let items: Vec<String> = a.iter().map(|v| format!("{pad}{}", pretty(v, depth + 1))).collect();
            format!("[\n{}\n{end}]", items.join(",\n"))
        }
        other => other.dump(),
    }
}

/// The rule "Yes, don't ask again" would add for this call.
pub fn suggest_rule(name: &str, args: &J) -> Option<String> {
    let subj = subject(name, args);
    match name {
        "bash" | "job_start" | "watcher_start" => {
            let cmd = subj?;
            let cmd = cmd.trim();
            if cmd.is_empty() || cmd.contains("$(") || cmd.contains('`') {
                return None;
            }
            let segs = crate::sandbox::segments(cmd);
            // Compound lines get an exact rule; Claude Code does the same.
            if segs.len() > 1 {
                return Some(format!("bash({cmd})"));
            }
            let mut words = cmd.split_whitespace();
            let first = words.next()?;
            let second = words.next();
            let prefix = match second {
                Some(w) if w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                    && !w.starts_with('-') =>
                {
                    format!("{first} {w}")
                }
                _ => first.to_string(),
            };
            Some(format!("bash({prefix}:*)"))
        }
        "write_file" | "edit_file" => {
            let p = abs_path(&subj?);
            let dir = std::path::Path::new(&p)
                .parent()
                .map(|d| d.display().to_string())
                .unwrap_or_else(|| "/".into());
            Some(format!("edit_file({}/**)", crate::config::home_shorten(dir.trim_end_matches('/'))))
        }
        "fetch" => url_host(&subj?).map(|h| format!("fetch(domain:{h})")),
        n if n.starts_with("mcp__") => Some(n.to_string()),
        n => Some(n.to_string()),
    }
}

// ------------------------------------------------------------------ exit_plan_mode

/// The model's way out of plan mode; the approval itself happens in the
/// permission gate (`harness::UiHost::allow`), which shows the plan and
/// switches the mode before this body runs.
pub fn tool_defs() -> Vec<crate::tool::ToolDef> {
    use crate::tool::{Param, ToolDef};
    vec![ToolDef {
        name: "exit_plan_mode",
        description: "Plan mode only: present your implementation plan to the user for approval. \
Call it once your read-only research is done, with a concise numbered Markdown plan. If the \
user approves, the permission mode switches and you continue with the implementation in the \
same turn; if they keep planning, revise the plan with their feedback and call it again.",
        params: vec![Param::req(
            "plan",
            "string",
            "The plan in Markdown: goal, numbered steps, files to change, how you will verify.",
        )],
        concurrency_safe: false,
        access: None,
        timeout_ms: 600_000,
        execute: |_a| {
            Ok(crate::tool::obj(vec![("mode", J::s(mode().as_str()))]))
        },
        render: |_a, v| {
            let m = v.get("mode").and_then(|m| m.as_str()).unwrap_or("default");
            if m == "plan" {
                "Plan mode is still on: keep researching with read-only tools.".to_string()
            } else {
                format!(
                    "The user approved the plan. Permission mode is now {m}. Start implementing \
the plan now (create a todo list first if it has several steps)."
                )
            }
        },
        present: |_a| "plan ready for review".to_string(),
        post: None,
        schema_override: None,
        dynamic: None,
    }]
}

/// How the user answered the plan review.
pub enum PlanVerdict {
    /// Approve and switch to acceptEdits.
    ApproveAuto,
    /// Approve and switch to default (ask before each edit).
    ApproveAsk,
    /// Stay in plan mode; the text is the user's feedback (may be empty).
    Keep(String),
    /// No interactive screen to show the plan on.
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash(cmd: &str) -> J {
        J::o(vec![("command", J::s(cmd))])
    }

    fn store(allow: &[&str], ask: &[&str], deny: &[&str]) -> Store {
        let mut s = Store::default();
        for (list, kind) in [(allow, Kind::Allow), (ask, Kind::Ask), (deny, Kind::Deny)] {
            for r in list {
                s.add(kind, Rule::parse(r).expect(r), Source::User);
            }
        }
        s
    }

    #[test]
    fn parses_claude_code_rule_syntax() {
        assert_eq!(
            Rule::parse("Bash(git status:*)"),
            Some(Rule { tool: "bash".into(), spec: Some("git status:*".into()) })
        );
        assert_eq!(Rule::parse("Edit(src/**)").unwrap().tool, "edit_file");
        assert_eq!(Rule::parse("fetch").unwrap(), Rule { tool: "fetch".into(), spec: None });
        assert_eq!(Rule::parse("bash(*)").unwrap().spec, None);
        assert!(Rule::parse("bash(oops").is_none());
        assert!(Rule::parse("").is_none());
        assert_eq!(Rule::parse("bash(ls:*)").unwrap().display(), "bash(ls:*)");
    }

    #[test]
    fn bash_prefix_rules_respect_word_boundaries() {
        let s = store(&["bash(git status:*)", "bash(npm run *)", "bash(make)"], &[], &[]);
        assert_eq!(s.evaluate("bash", &bash("git status -s")).map(|x| x.0), Some(Kind::Allow));
        assert_eq!(s.evaluate("bash", &bash("git status")).map(|x| x.0), Some(Kind::Allow));
        assert_eq!(s.evaluate("bash", &bash("git statusx")), None);
        assert_eq!(s.evaluate("bash", &bash("npm run build")).map(|x| x.0), Some(Kind::Allow));
        assert_eq!(s.evaluate("bash", &bash("make")).map(|x| x.0), Some(Kind::Allow));
        assert_eq!(s.evaluate("bash", &bash("make install")), None);
    }

    #[test]
    fn compound_commands_need_every_segment() {
        let s = store(&["bash(npm test:*)"], &[], &[]);
        // `ls` is read-only, so the allow rule covers the rest.
        assert_eq!(s.evaluate("bash", &bash("npm test && ls")).map(|x| x.0), Some(Kind::Allow));
        assert_eq!(s.evaluate("bash", &bash("npm test && rm -rf build")), None);
        assert_eq!(s.evaluate("bash", &bash("npm test $(rm x)")), None);
    }

    #[test]
    fn deny_wins_over_allow_and_ask() {
        let s = store(&["bash", "bash(git:*)"], &["bash(git push:*)"], &["bash(git push --force:*)"]);
        assert_eq!(s.evaluate("bash", &bash("git push --force origin")).map(|x| x.0), Some(Kind::Deny));
        assert_eq!(s.evaluate("bash", &bash("git push origin")).map(|x| x.0), Some(Kind::Ask));
        assert_eq!(s.evaluate("bash", &bash("git log")).map(|x| x.0), Some(Kind::Allow));
        // A denied segment anywhere in a pipeline denies the line.
        let d = store(&["bash"], &[], &["bash(rm:*)"]);
        assert_eq!(d.evaluate("bash", &bash("ls; rm -rf x")).map(|x| x.0), Some(Kind::Deny));
    }

    #[test]
    fn path_globs() {
        assert!(glob_match("/a/**", "/a/b/c.rs"));
        assert!(glob_match("/a/**/*.rs", "/a/c.rs"));
        assert!(glob_match("/a/**/*.rs", "/a/b/c/d.rs"));
        assert!(!glob_match("/a/*.rs", "/a/b/c.rs"));
        assert!(glob_match("/a/?.rs", "/a/x.rs"));
        assert!(!glob_match("/a/**", "/b/a"));
        let s = store(&["edit_file(/home/soren/proj/**)"], &[], &["edit_file(/home/soren/proj/.env)"]);
        let at = |p: &str| J::o(vec![("path", J::s(p))]);
        assert_eq!(s.evaluate("edit_file", &at("/home/soren/proj/src/a.rs")).map(|x| x.0), Some(Kind::Allow));
        assert_eq!(s.evaluate("write_file", &at("/home/soren/proj/x/../b.rs")).map(|x| x.0), Some(Kind::Allow));
        assert_eq!(s.evaluate("edit_file", &at("/home/soren/proj/.env")).map(|x| x.0), Some(Kind::Deny));
        assert_eq!(s.evaluate("edit_file", &at("/home/soren/other/a.rs")), None);
        // A plain directory rule covers everything below it.
        let d = store(&["edit_file(/tmp/w)"], &[], &[]);
        assert_eq!(d.evaluate("edit_file", &at("/tmp/w/a/b")).map(|x| x.0), Some(Kind::Allow));
        assert_eq!(d.evaluate("edit_file", &at("/tmp/wx")), None);
    }

    #[test]
    fn domain_rules() {
        let s = store(&["fetch(domain:github.com)"], &[], &["fetch(domain:evil.example)"]);
        let url = |u: &str| J::o(vec![("url", J::s(u))]);
        assert_eq!(s.evaluate("fetch", &url("https://github.com/a/b")).map(|x| x.0), Some(Kind::Allow));
        assert_eq!(s.evaluate("fetch", &url("https://api.github.com/x")).map(|x| x.0), Some(Kind::Allow));
        assert_eq!(s.evaluate("fetch", &url("https://notgithub.com/")), None);
        assert_eq!(s.evaluate("fetch", &url("https://user@github.com:443/x")).map(|x| x.0), Some(Kind::Allow));
        assert_eq!(s.evaluate("fetch", &url("http://a.evil.example/x")).map(|x| x.0), Some(Kind::Deny));
    }

    #[test]
    fn bare_and_mcp_rules() {
        let s = store(&["mcp__github", "speak"], &[], &[]);
        assert_eq!(s.evaluate("mcp__github__create_issue", &J::Obj(vec![])).map(|x| x.0), Some(Kind::Allow));
        assert_eq!(s.evaluate("mcp__gitlab__x", &J::Obj(vec![])), None);
        assert_eq!(s.evaluate("speak", &J::Obj(vec![])).map(|x| x.0), Some(Kind::Allow));
        // A specifier on a tool without a subject never matches.
        let t = store(&["speak(hello)"], &[], &[]);
        assert_eq!(t.evaluate("speak", &J::Obj(vec![])), None);
    }

    #[test]
    fn settings_document_loads_lists_and_mode() {
        let doc = crate::json::parse(
            r#"{"permissions":{"allow":["Bash(ls:*)"],"deny":["fetch(domain:x.com)"],"ask":[],"defaultMode":"plan"},"other":1}"#,
        )
        .unwrap();
        let mut s = Store::default();
        s.load_doc(&doc, Source::User);
        assert_eq!(s.rules.len(), 2);
        assert_eq!(s.default_mode, Some(PermMode::Plan));
        let text = pretty(&doc, 0);
        assert!(text.contains("\"allow\": [\n      \"Bash(ls:*)\"\n    ]"), "{text}");
        assert!(crate::json::parse(&text).is_some());
    }

    #[test]
    fn mode_cycle_order() {
        assert_eq!(PermMode::Default.next(false), PermMode::AcceptEdits);
        assert_eq!(PermMode::AcceptEdits.next(false), PermMode::Plan);
        assert_eq!(PermMode::Plan.next(false), PermMode::Default);
        assert_eq!(PermMode::Plan.next(true), PermMode::Bypass);
        assert_eq!(PermMode::Bypass.next(true), PermMode::Default);
        assert_eq!(initial_mode("auto"), PermMode::AcceptEdits);
        assert_eq!(initial_mode("strict"), PermMode::Default);
        assert_eq!(initial_mode("full"), PermMode::Bypass);
        assert_eq!(PermMode::parse("acceptEdits"), Some(PermMode::AcceptEdits));
        assert_eq!(PermMode::parse("bypassPermissions"), Some(PermMode::Bypass));
    }

    #[test]
    fn plan_mode_allows_only_reads() {
        assert!(plan_allows("read_file", &J::Obj(vec![])));
        assert!(plan_allows("exit_plan_mode", &J::Obj(vec![])));
        assert!(plan_allows("bash", &bash("git log --oneline | head")));
        assert!(plan_allows("bash", &bash("ls -la src")));
        assert!(!plan_allows("bash", &bash("echo hi > notes.txt")));
        assert!(!plan_allows("bash", &bash("make")));
        assert!(!plan_allows("write_file", &J::Obj(vec![])));
        assert!(!plan_allows("edit_file", &J::Obj(vec![])));
        assert!(!plan_allows("memory_write", &J::Obj(vec![])));
        assert!(!plan_allows("mcp__x__y", &J::Obj(vec![])));
    }

    #[test]
    fn suggested_rules() {
        assert_eq!(suggest_rule("bash", &bash("git push origin main")).as_deref(), Some("bash(git push:*)"));
        assert_eq!(suggest_rule("bash", &bash("./deploy.sh --fast")).as_deref(), Some("bash(./deploy.sh:*)"));
        assert_eq!(suggest_rule("bash", &bash("make -j4")).as_deref(), Some("bash(make:*)"));
        assert_eq!(suggest_rule("bash", &bash("a && b")).as_deref(), Some("bash(a && b)"));
        let f = J::o(vec![("url", J::s("https://docs.rs/x"))]);
        assert_eq!(suggest_rule("fetch", &f).as_deref(), Some("fetch(domain:docs.rs)"));
        let e = J::o(vec![("path", J::s("/opt/p/src/a.rs"))]);
        assert_eq!(suggest_rule("edit_file", &e).as_deref(), Some("edit_file(/opt/p/src/**)"));
        // The suggestion round-trips through the matcher.
        let mut s = Store::default();
        s.add(Kind::Allow, Rule::parse("edit_file(/opt/p/src/**)").unwrap(), Source::Session);
        assert_eq!(s.evaluate("edit_file", &e).map(|x| x.0), Some(Kind::Allow));
    }
}
