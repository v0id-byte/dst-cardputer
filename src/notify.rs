//! Background-mode notification.
//!
//! On the Cardputer, the launcher app (`tools/cardputer/dst-app`) runs dst
//! inside `dtach` so it keeps working after the user goes back to the home
//! screen. The launcher has no notification API, so while nobody is attached
//! a short sound (`tui.notify_sound`) tells the user dst needs them: a turn
//! finished, an `ask_user` question or an approval prompt opened.
//!
//! The wrapper exports `DST_DTACH_SOCK`; without it dst is in the foreground
//! and never plays anything. "Attached" means some `dtach` process naming that
//! socket is running besides the dtach master (dst's own parent).

use std::sync::Mutex;

/// The stock launcher chime; `tui.notify_sound: ""` turns the sound off.
pub const DEFAULT_SOUND: &str =
    "aplay -q /usr/share/APPLaunch/share/audio/launch-wizard-notification.wav";

static SOUND: Mutex<Option<String>> = Mutex::new(None);

/// Apply `tui.notify_sound`.
pub fn set_sound(cmd: &str) {
    if let Ok(mut g) = SOUND.lock() {
        *g = Some(cmd.to_string());
    }
}

fn sound() -> String {
    SOUND
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| DEFAULT_SOUND.to_string())
}

/// The dtach socket this dst runs under (set by `dst-app`), if any.
fn dtach_sock() -> Option<String> {
    std::env::var("DST_DTACH_SOCK")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Does a `/proc/<pid>/cmdline` (NUL-separated argv) belong to a dtach
/// process using `sock`?
pub fn cmdline_is_dtach_for(cmdline: &str, sock: &str) -> bool {
    let mut args = cmdline.split('\0').filter(|a| !a.is_empty());
    let Some(argv0) = args.next() else {
        return false;
    };
    let base = argv0.rsplit('/').next().unwrap_or(argv0);
    base == "dtach" && args.any(|a| a == sock)
}

/// `PPid:` from a `/proc/<pid>/status` text.
pub fn status_ppid(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("PPid:"))
        .and_then(|v| v.trim().parse().ok())
}

/// Is this process a dtach *client* for `sock`? `master` is the dtach master
/// (dst's parent). The master daemonizes, so when it cannot be identified it
/// is recognised by having been re-parented to init (PPid 1); a client is
/// always the child of the launcher's pty.
pub fn is_dtach_client(pid: u32, cmdline: &str, status: &str, sock: &str, master: u32) -> bool {
    if !cmdline_is_dtach_for(cmdline, sock) || pid == master {
        return false;
    }
    match status_ppid(status) {
        Some(1) => false,
        // A client started the master itself (`dtach -A`): the master is its
        // child, never its parent, so any other dtach for the socket counts.
        Some(_) => true,
        None => false,
    }
}

/// Scan /proc for an attached dtach client.
fn client_attached(sock: &str) -> bool {
    let master = std::os::unix::process::parent_id();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        // No /proc (not Linux): assume attached, i.e. stay quiet.
        return true;
    };
    for ent in dir.flatten() {
        let name = ent.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let path = ent.path();
        let Ok(raw) = std::fs::read(path.join("cmdline")) else {
            continue;
        };
        let cmdline = String::from_utf8_lossy(&raw);
        if !cmdline_is_dtach_for(&cmdline, sock) {
            continue;
        }
        let status = std::fs::read_to_string(path.join("status")).unwrap_or_default();
        if is_dtach_client(pid, &cmdline, &status, sock, master) {
            return true;
        }
    }
    false
}

fn log(line: &str) {
    use std::io::Write as _;
    let path = crate::config::log_dir().join("notify.log");
    if let Ok(m) = std::fs::metadata(&path) {
        if m.len() > 64 * 1024 {
            let _ = std::fs::rename(&path, path.with_extension("log.1"));
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

/// dst needs the user (`why`: turn_end / ask / approval). Plays the sound
/// only in background mode with no client attached. Never blocks and never
/// fails visibly: the speaker may be busy (the recorder), so errors are logged.
pub fn need_user(why: &str) {
    let Some(sock) = dtach_sock() else {
        return;
    };
    let cmd = sound();
    if cmd.trim().is_empty() || client_attached(&sock) {
        return;
    }
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};
    let spawned = Command::new("sh")
        .arg("-c")
        .arg(&cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Own process group: a key-triggered signal to dst's group (Ctrl-C on
        // the pty) must not reach the player, nor the player's ours.
        .process_group(0)
        .spawn();
    match spawned {
        Ok(mut child) => {
            log(&format!("{why}: playing ({})", child.id()));
            // Reap it off-thread so no zombie is left behind.
            std::thread::spawn(move || match child.wait() {
                Ok(st) if !st.success() => log(&format!("sound command exited with {st}")),
                Err(e) => log(&format!("sound command wait failed: {e}")),
                _ => {}
            });
        }
        Err(e) => log(&format!("{why}: sound command failed to start: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOCK: &str = "/run/user/1000/dst.sock";

    fn cmd(args: &[&str]) -> String {
        let mut s = args.join("\0");
        s.push('\0');
        s
    }

    #[test]
    fn cmdline_matches_dtach_with_the_socket() {
        let c = cmd(&["dtach", "-A", SOCK, "-E", "-z", "-r", "winch", "dst"]);
        assert!(cmdline_is_dtach_for(&c, SOCK));
        let c = cmd(&["/usr/bin/dtach", "-A", SOCK, "dst"]);
        assert!(cmdline_is_dtach_for(&c, SOCK));
    }

    #[test]
    fn cmdline_rejects_other_processes() {
        assert!(!cmdline_is_dtach_for("", SOCK));
        assert!(!cmdline_is_dtach_for(&cmd(&["dtach", "-A", "/tmp/other.sock", "sh"]), SOCK));
        assert!(!cmdline_is_dtach_for(&cmd(&["dst"]), SOCK));
        // The socket path as a substring of another argument is not a match.
        assert!(!cmdline_is_dtach_for(&cmd(&["dtach", "-A", "/run/user/1000/dst.sock.old"]), SOCK));
        // An editor that has the socket path open is not dtach.
        assert!(!cmdline_is_dtach_for(&cmd(&["vi", SOCK]), SOCK));
        assert!(!cmdline_is_dtach_for(&cmd(&["notdtach", "-A", SOCK]), SOCK));
    }

    #[test]
    fn ppid_is_parsed_from_status() {
        let st = "Name:\tdtach\nUmask:\t0022\nState:\tS (sleeping)\nTgid:\t812\nNgid:\t0\nPid:\t812\nPPid:\t1\nTracerPid:\t0\n";
        assert_eq!(status_ppid(st), Some(1));
        assert_eq!(status_ppid("Name:\tdtach\nPPid:\t4021\n"), Some(4021));
        assert_eq!(status_ppid("Name:\tdtach\n"), None);
        assert_eq!(status_ppid(""), None);
    }

    #[test]
    fn client_vs_master() {
        let c = cmd(&["dtach", "-A", SOCK, "-E", "-z", "-r", "winch", "dst"]);
        // Detached: only the daemonized master is left (dst's parent, PPid 1).
        assert!(!is_dtach_client(812, &c, "PPid:\t1\n", SOCK, 812));
        // The master is recognised by PPid 1 even if dst's parent is unknown.
        assert!(!is_dtach_client(812, &c, "PPid:\t1\n", SOCK, 0));
        // A reattached client: child of the launcher's pty.
        assert!(is_dtach_client(990, &c, "PPid:\t455\n", SOCK, 812));
        // First launch: the client forked the master, so the master's parent
        // is the client; the client still counts as attached.
        assert!(is_dtach_client(700, &c, "PPid:\t455\n", SOCK, 701));
        assert!(!is_dtach_client(701, &c, "PPid:\t700\n", SOCK, 701));
        // Unreadable status: not counted.
        assert!(!is_dtach_client(990, &c, "", SOCK, 812));
        // Another dtach session is irrelevant.
        let other = cmd(&["dtach", "-A", "/tmp/x.sock", "sh"]);
        assert!(!is_dtach_client(991, &other, "PPid:\t455\n", SOCK, 812));
    }
}
