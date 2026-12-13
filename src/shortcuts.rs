//! Prompt shortcuts borrowed from Claude Code:
//!
//! * `!cmd` runs a shell command right away (no model round-trip); the command
//!   and its output are handed to the model with the next message.
//! * `#note` appends a bullet to an AGENTS.md memory file.
//! * `@path` completes a path relative to the working directory and attaches
//!   the file (bounded) to the message.

use std::io::Read;
use std::path::{Path, PathBuf};

/// `!cmd` → the command (trimmed). `!` alone is not a shortcut.
pub fn bash_command(line: &str) -> Option<&str> {
    let cmd = line.strip_prefix('!')?.trim();
    if cmd.is_empty() {
        None
    } else {
        Some(cmd)
    }
}

/// `#note` → the note. `#` alone (or only hashes) is not a shortcut.
pub fn memory_note(line: &str) -> Option<&str> {
    let note = line.strip_prefix('#')?.trim_start_matches('#').trim();
    if note.is_empty() {
        None
    } else {
        Some(note)
    }
}

/// Every `@path` token that starts a word.
pub fn at_refs(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in line.split_whitespace() {
        if let Some(rest) = word.strip_prefix('@') {
            let rest = rest.trim_end_matches([',', ';', ')', '!', '?', '"', '\'']);
            if !rest.is_empty() && !out.iter().any(|r: &String| r == rest) {
                out.push(rest.to_string());
            }
        }
    }
    out
}

/// The `@token` the cursor is at the end of: (index of `@`, text after it).
pub fn at_token(input: &[char], cursor: usize) -> Option<(usize, String)> {
    let cursor = cursor.min(input.len());
    let mut start = cursor;
    while start > 0 && !input[start - 1].is_whitespace() {
        start -= 1;
    }
    if input.get(start) != Some(&'@') {
        return None;
    }
    // Only while typing the token (cursor at its end).
    if cursor < input.len() && !input[cursor].is_whitespace() {
        return None;
    }
    Some((start, input[start + 1..cursor].iter().collect()))
}

fn resolve(partial: &str, cwd: &Path) -> PathBuf {
    let expanded = crate::tools::expand_tilde(partial);
    let p = Path::new(&expanded);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

/// Completions for the text after `@`: entries of the partial's directory
/// whose names start with the typed prefix (case-insensitive). Directories end
/// in `/`; hidden entries only when the prefix starts with `.`.
pub fn complete(partial: &str, cwd: &Path, limit: usize) -> Vec<String> {
    let (dir_part, prefix) = match partial.rfind('/') {
        Some(i) => (&partial[..=i], &partial[i + 1..]),
        None => ("", partial),
    };
    let dir = if dir_part.is_empty() { cwd.to_path_buf() } else { resolve(dir_part, cwd) };
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let lower = prefix.to_lowercase();
    let mut items: Vec<(bool, String)> = Vec::new();
    for entry in rd.flatten().take(2000) {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') && !prefix.starts_with('.') {
            continue;
        }
        if !name.to_lowercase().starts_with(&lower) {
            continue;
        }
        let is_dir = entry.path().is_dir();
        items.push((is_dir, name));
    }
    items.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
    items
        .into_iter()
        .take(limit)
        .map(|(d, n)| format!("{dir_part}{n}{}", if d { "/" } else { "" }))
        .collect()
}

/// Bounds for one attached file.
pub const ATTACH_MAX_BYTES: usize = 24_000;
pub const ATTACH_MAX_LINES: usize = 600;

/// Contents attached for `@` references: the text block appended to the
/// model message and one transcript note per reference.
pub fn attach(refs: &[String], cwd: &Path) -> (String, Vec<(String, bool)>) {
    let mut block = String::new();
    let mut notes = Vec::new();
    for r in refs.iter().take(8) {
        // Trailing sentence punctuation is not part of the path.
        let mut cand = r.clone();
        let mut path = resolve(&cand, cwd);
        while !path.exists() && cand.ends_with(['.', ':']) {
            cand.pop();
            path = resolve(&cand, cwd);
        }
        if path.is_dir() {
            let mut names: Vec<String> = std::fs::read_dir(&path)
                .map(|rd| {
                    rd.flatten()
                        .map(|e| {
                            let n = e.file_name().to_string_lossy().to_string();
                            if e.path().is_dir() { format!("{n}/") } else { n }
                        })
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            let total = names.len();
            names.truncate(200);
            block.push_str(&format!("\n\n<directory path=\"{cand}\" entries=\"{total}\">\n{}\n</directory>", names.join("\n")));
            notes.push((crate::i18n::tf("at_attached_dir", &[&cand, &total.to_string()]), false));
            continue;
        }
        let Ok(f) = std::fs::File::open(&path) else {
            continue; // not a path: an @mention in prose
        };
        let mut buf = Vec::new();
        let _ = f.take(ATTACH_MAX_BYTES as u64 + 1).read_to_end(&mut buf);
        if buf.contains(&0) {
            notes.push((crate::i18n::tf("at_binary", &[&cand]), true));
            continue;
        }
        let mut cut = buf.len() > ATTACH_MAX_BYTES;
        buf.truncate(ATTACH_MAX_BYTES);
        let text = String::from_utf8_lossy(&buf);
        let mut lines: Vec<&str> = text.lines().collect();
        if lines.len() > ATTACH_MAX_LINES {
            lines.truncate(ATTACH_MAX_LINES);
            cut = true;
        }
        let body = lines.join("\n");
        block.push_str(&format!(
            "\n\n<file path=\"{cand}\"{}>\n{body}\n</file>",
            if cut { " truncated=\"true\"" } else { "" }
        ));
        notes.push((
            crate::i18n::tf("at_attached", &[&cand, &lines.len().to_string()]),
            false,
        ));
    }
    (block, notes)
}

/// Result of a `!cmd` run.
pub struct ShellRun {
    pub output: String,
    pub code: Option<i32>,
    pub cancelled: bool,
    pub truncated: bool,
}

const SHELL_MAX_OUTPUT: usize = 64 * 1024;
const SHELL_TIMEOUT_S: u64 = 300;

/// Run `cmd` with `sh -c`, stderr merged into stdout. `poll` is called every
/// ~20 ms while it runs; returning true kills the command (Esc).
pub fn run_shell(cmd: &str, mut poll: impl FnMut() -> bool) -> ShellRun {
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};
    let child = Command::new("sh")
        .arg("-c")
        .arg(format!("exec 2>&1\n{cmd}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            return ShellRun { output: format!("sh: {e}"), code: None, cancelled: false, truncated: false }
        }
    };
    let buf = Arc::new(Mutex::new((Vec::<u8>::new(), false)));
    let reader = child.stdout.take().map(|mut out| {
        let buf = buf.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match out.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut g = buf.lock().unwrap_or_else(|e| e.into_inner());
                        let room = SHELL_MAX_OUTPUT.saturating_sub(g.0.len());
                        if n > room {
                            g.1 = true;
                        }
                        g.0.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
        })
    });
    let t0 = std::time::Instant::now();
    let mut cancelled = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(_) => break None,
        }
        if poll() || t0.elapsed().as_secs() >= SHELL_TIMEOUT_S {
            cancelled = true;
            let _ = child.kill();
            break child.wait().ok();
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    if let Some(r) = reader {
        let _ = r.join();
    }
    let g = buf.lock().unwrap_or_else(|e| e.into_inner());
    ShellRun {
        output: String::from_utf8_lossy(&g.0).to_string(),
        code: status.and_then(|s| s.code()),
        cancelled,
        truncated: g.1,
    }
}

/// Note handed to the model with the next message (Claude Code's bash mode
/// adds the same `<bash-input>/<bash-stdout>` pair to the conversation).
pub fn shell_context(cmd: &str, run: &ShellRun) -> String {
    const MAX: usize = 8_000;
    let mut out: String = run.output.chars().take(MAX).collect();
    if run.output.chars().count() > MAX || run.truncated {
        out.push_str("\n… [output truncated]");
    }
    let status = if run.cancelled {
        "interrupted".to_string()
    } else {
        run.code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())
    };
    format!(
        "The user ran a shell command themselves (not a request; just context):\n\
<bash-input>{cmd}</bash-input>\n<bash-stdout>{}</bash-stdout>\n<bash-exit>{status}</bash-exit>",
        out.trim_end()
    )
}

/// Prompt for `/init` (Claude Code's: inspect the workspace, write AGENTS.md).
pub const INIT_PROMPT: &str = "Please analyze this workspace and create an AGENTS.md file in \
the current directory (or refresh it if one exists), which will be given to future sessions \
of dst working here.\n\nWhat to add:\n1. Commands that will be commonly used: how to build, \
lint, run tests, and run a single test.\n2. High-level architecture and structure that takes \
reading several files to understand.\n\nUsage notes:\n- If there is already an AGENTS.md, \
suggest improvements to it and keep what is still true.\n- Do not repeat yourself and do not \
list every file or component that can be easily discovered.\n- Do not include generic \
development practices or made-up information.\n- Include the important parts of README.md, \
CLAUDE.md, .cursorrules or .github/copilot-instructions.md if they exist.\n- Keep it short: it \
is loaded into every prompt on a small device.\n- Start the file with:\n\n# AGENTS.md\n\nThis \
file provides guidance to dst (and other coding agents) when working with code in this \
repository.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bang_and_hash_parsing() {
        assert_eq!(bash_command("!ls -la"), Some("ls -la"));
        assert_eq!(bash_command("! git status "), Some("git status"));
        assert_eq!(bash_command("!"), None);
        assert_eq!(bash_command("ls"), None);
        assert_eq!(memory_note("#always use tabs"), Some("always use tabs"));
        assert_eq!(memory_note("# prefer rg"), Some("prefer rg"));
        assert_eq!(memory_note("## x"), Some("x"));
        assert_eq!(memory_note("#"), None);
        assert_eq!(memory_note("note #1"), None);
    }

    #[test]
    fn at_references_start_words() {
        assert_eq!(at_refs("look at @src/main.rs, then @README.md"), vec!["src/main.rs", "README.md"]);
        assert!(at_refs("mail me@example.com").is_empty());
        assert_eq!(at_refs("@a @a"), vec!["a"]);
        let input: Vec<char> = "see @src/ma".chars().collect();
        assert_eq!(at_token(&input, input.len()), Some((4, "src/ma".to_string())));
        assert_eq!(at_token(&input, 3), None);
        let bare: Vec<char> = "@".chars().collect();
        assert_eq!(at_token(&bare, 1), Some((0, String::new())));
    }

    #[test]
    fn completion_and_attachment() {
        let dir = std::env::temp_dir().join(format!("dst-at-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join("src/Makefile"), "all:\n").unwrap();
        std::fs::write(dir.join(".hidden"), "x").unwrap();
        assert_eq!(complete("s", &dir, 10), vec!["src/"]);
        assert_eq!(complete("src/ma", &dir, 10), vec!["src/main.rs", "src/Makefile"]);
        assert!(complete("", &dir, 10).iter().all(|c| !c.starts_with('.')));
        assert_eq!(complete(".h", &dir, 10), vec![".hidden"]);
        let (block, notes) = attach(&["src/main.rs.".to_string(), "nope".to_string()], &dir);
        assert!(block.contains("<file path=\"src/main.rs\">\nfn main() {}\n</file>"), "{block}");
        assert_eq!(notes.len(), 1);
        let (dblock, _) = attach(&["src".to_string()], &dir);
        assert!(dblock.contains("main.rs"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_runs_and_reports() {
        let run = run_shell("echo out; echo err >&2; exit 3", || false);
        assert_eq!(run.code, Some(3));
        assert!(run.output.contains("out") && run.output.contains("err"));
        let ctx = shell_context("echo out", &run);
        assert!(ctx.contains("<bash-input>echo out</bash-input>"));
        assert!(ctx.contains("<bash-exit>3</bash-exit>"));
        let killed = run_shell("sleep 5", || true);
        assert!(killed.cancelled);
    }
}
