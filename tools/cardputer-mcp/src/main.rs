//! MCP server (stdio, newline-delimited JSON-RPC 2.0) that drives an M5Stack
//! Cardputer Zero over USB adb: screenshot, key presses, typing, shell, push.

#[allow(dead_code)]
#[path = "../../../src/json.rs"]
mod json;
mod keys;
mod png;

use json::J;
use std::io::{BufRead, Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The node the launcher opens (through its by-path alias). Writing an event to
/// an evdev node injects it into that device, so every reader sees it.
const KEYBOARD: &str = "/dev/input/cardputer-zero-internal";
const DEFAULT_OUTPUT: usize = 16_000;

// ------------------------------------------------------------------- adb

struct Out {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
}

/// Keeps the first and last halves of a stream, so memory stays bounded.
fn drain(mut r: impl Read + Send + 'static, max: usize) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let (mut head, mut tail, mut dropped) = (Vec::new(), Vec::new(), 0usize);
        let mut buf = [0u8; 8192];
        while let Ok(n @ 1..) = r.read(&mut buf) {
            let take = (max / 2).saturating_sub(head.len()).min(n);
            head.extend_from_slice(&buf[..take]);
            tail.extend_from_slice(&buf[take..n]);
            if tail.len() > max / 2 {
                let cut = tail.len() - max / 2;
                tail.drain(..cut);
                dropped += cut;
            }
        }
        if dropped > 0 {
            head.extend_from_slice(format!("\n[... {dropped} bytes dropped ...]\n").as_bytes());
        }
        head.extend(tail);
        head
    })
}

fn adb_bin() -> String {
    std::env::var("ADB").unwrap_or_else(|_| "adb".into())
}

fn run(args: &[&str], input: Option<&str>, timeout: Duration, max: usize) -> Result<Out, String> {
    let mut child = Command::new(adb_bin())
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e} (set ADB to its full path)", adb_bin()))?;
    let out = drain(child.stdout.take().unwrap(), max);
    let err = drain(child.stderr.take().unwrap(), max);
    if let (Some(text), Some(mut pipe)) = (input, child.stdin.take()) {
        let text = text.to_string();
        std::thread::spawn(move || pipe.write_all(text.as_bytes()));
    }
    let start = Instant::now();
    let (status, timed_out) = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break (s, false);
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            break (child.wait().map_err(|e| e.to_string())?, true);
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Ok(Out {
        code: status.code(),
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
        timed_out,
    })
}

/// `CARDPUTER_SERIAL`, else the only online device that says it is a Cardputer.
fn serial() -> Result<String, String> {
    if let Ok(s) = std::env::var("CARDPUTER_SERIAL") {
        if !s.is_empty() {
            return Ok(s);
        }
    }
    let out = run(&["devices", "-l"], None, Duration::from_secs(15), 8000)?;
    pick_serial(&String::from_utf8_lossy(&out.stdout))
}

fn pick_serial(listing: &str) -> Result<String, String> {
    let found: Vec<&str> = listing
        .lines()
        .skip(1)
        .filter(|l| l.split_whitespace().nth(1) == Some("device"))
        .filter(|l| l.to_ascii_lowercase().contains("cardputer"))
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    match found.as_slice() {
        [one] => Ok(one.to_string()),
        [] => Err("no online Cardputer in `adb devices -l` (plugged in? or set CARDPUTER_SERIAL)".into()),
        many => Err(format!("several Cardputers ({}); set CARDPUTER_SERIAL", many.join(", "))),
    }
}

/// Run a shell script on the device, fed on stdin.
fn device_sh(script: &str, timeout_s: u64, max: usize) -> Result<Out, String> {
    let serial = serial()?;
    let remote = format!("timeout -k 2 {timeout_s} sh");
    run(
        &["-s", &serial, "shell", "-T", &remote],
        Some(script),
        Duration::from_secs(timeout_s + 10),
        max,
    )
}

fn check(out: Out) -> Result<Vec<u8>, String> {
    if out.timed_out || out.code != Some(0) {
        return Err(format!(
            "adb failed (exit {:?}{}): {}",
            out.code,
            if out.timed_out { ", timed out" } else { "" },
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

// ----------------------------------------------------------------- tools

fn text(t: impl Into<String>) -> J {
    J::o(vec![("type", J::s("text")), ("text", J::Str(t.into()))])
}

fn num(args: &J, key: &str, default: u64, min: u64, max: u64) -> u64 {
    args.get(key)
        .and_then(J::as_num)
        .map_or(default, |n| n as u64)
        .clamp(min, max)
}

fn string<'a>(args: &'a J, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(J::as_str)
        .ok_or_else(|| format!("missing string argument {key:?}"))
}

fn screenshot(args: &J) -> Result<Vec<J>, String> {
    let scale = num(args, "scale", 3, 1, 4) as usize;
    let serial = serial()?;
    // Three lines of geometry, then the pixels, in one round trip.
    let cmd = "cd /sys/class/graphics/fb0 && cat virtual_size bits_per_pixel stride && cat /dev/fb0";
    let data = check(run(&["-s", &serial, "exec-out", cmd], None, Duration::from_secs(20), 1 << 24)?)?;
    let mut parts = data.splitn(4, |&b| b == b'\n');
    let mut line = || String::from_utf8_lossy(parts.next().unwrap_or_default()).into_owned();
    let (size, bpp, stride) = (line(), line(), line());
    let fb = parts.next().unwrap_or_default();
    let (w, h) = size.trim().split_once(',').ok_or("cannot read the framebuffer size")?;
    let parse = |s: &str| s.trim().parse::<usize>().map_err(|_| format!("bad framebuffer value {s:?}"));
    let (w, h, stride) = (parse(w)?, parse(h)?, parse(&stride)?);
    if bpp.trim() != "16" || stride < w * 2 || fb.len() < stride * h {
        return Err(format!("unexpected framebuffer: {w}x{h}, {} bpp, {} bytes", bpp.trim(), fb.len()));
    }
    let png = png::from_rgb565(fb, w, h, stride, scale);
    let blank = fb[..stride * h].iter().all(|&b| b == 0);
    let mut content = vec![J::o(vec![
        ("type", J::s("image")),
        ("data", J::Str(png::base64(&png))),
        ("mimeType", J::s("image/png")),
    ])];
    content.push(text(format!(
        "{w}x{h} screen shown at {scale}x{}",
        if blank { ". All black: the display is probably asleep; press \"shift\" to wake it." } else { "" }
    )));
    if let Some(path) = args.get("save_to").and_then(J::as_str) {
        std::fs::write(path, &png).map_err(|e| format!("cannot save {path}: {e}"))?;
    }
    Ok(content)
}

fn play(strokes: &[keys::Stroke], hold_ms: u64, gap_ms: u64) -> Result<(), String> {
    // Small batches keep one adb call well inside its timeout.
    for batch in strokes.chunks(32) {
        let budget = 30 + batch.len() as u64 * (hold_ms + gap_ms) / 1000;
        check(device_sh(&keys::script(KEYBOARD, batch, hold_ms, gap_ms), budget, 4000)?)?;
    }
    Ok(())
}

fn press_keys(args: &J) -> Result<Vec<J>, String> {
    let names: Vec<&str> = match args.get("keys") {
        Some(J::Str(s)) => vec![s],
        Some(J::Arr(a)) => a.iter().filter_map(J::as_str).collect(),
        _ => vec![],
    };
    if names.is_empty() {
        return Err("\"keys\" must be a non-empty array of key names".into());
    }
    let repeat = num(args, "repeat", 1, 1, 50) as usize;
    let hold = num(args, "hold_ms", 100, 10, 15_000);
    let gap = num(args, "gap_ms", 60, 0, 5_000);
    let one = names.iter().map(|n| keys::parse_combo(n)).collect::<Result<Vec<_>, _>>()?;
    if one.len() * repeat > 200 || (hold + gap) * (one.len() * repeat) as u64 > 120_000 {
        return Err("too much in one call (max 200 presses, 120 s)".into());
    }
    let mut all = Vec::new();
    for _ in 0..repeat {
        all.extend(names.iter().map(|n| keys::parse_combo(n).unwrap()));
    }
    play(&all, hold, gap)?;
    Ok(vec![text(format!("pressed {} x{repeat}, held {hold} ms each", names.join(" ")))])
}

fn type_text(args: &J) -> Result<Vec<J>, String> {
    let s = string(args, "text")?;
    if s.chars().count() > 1000 {
        return Err("max 1000 characters per call".into());
    }
    let strokes = keys::text_strokes(s)?;
    play(&strokes, 15, num(args, "delay_ms", 25, 0, 1000))?;
    Ok(vec![text(format!("typed {} characters", strokes.len()))])
}

fn shell(args: &J) -> Result<Vec<J>, String> {
    let command = string(args, "command")?;
    let timeout = num(args, "timeout_s", 30, 1, 600);
    let max = num(args, "max_output", DEFAULT_OUTPUT as u64, 500, 100_000) as usize;
    let out = device_sh(command, timeout, max)?;
    let mut report = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.stderr.is_empty() {
        report += "\n[stderr]\n";
        report += &String::from_utf8_lossy(&out.stderr);
    }
    let timed_out = out.timed_out || out.code == Some(124);
    report += &format!(
        "\n[exit {}{}]",
        out.code.map_or("killed".into(), |c| c.to_string()),
        if timed_out { format!(", timed out after {timeout} s") } else { String::new() }
    );
    Ok(vec![text(report)])
}

fn push_file(args: &J) -> Result<Vec<J>, String> {
    let local = string(args, "local_path")?;
    let remote = string(args, "remote_path")?;
    check_remote(remote)?;
    if !std::path::Path::new(local).is_file() {
        return Err(format!("{local} is not a file"));
    }
    let serial = serial()?;
    let out = run(&["-s", &serial, "push", local, remote], None, Duration::from_secs(300), 4000)?;
    check(out)?;
    if let Some(mode) = args.get("mode").and_then(J::as_str) {
        if mode.is_empty() || !mode.chars().all(|c| ('0'..='7').contains(&c)) {
            return Err("pushed, but \"mode\" must be octal such as 755".into());
        }
        let quoted = remote.replace('\'', "'\\''");
        check(device_sh(&format!("chmod {mode} '{quoted}'"), 20, 2000)?)?;
    }
    Ok(vec![text(format!("pushed {local} to {remote}"))])
}

/// Keep pushes away from boot files and kernel interfaces.
fn check_remote(remote: &str) -> Result<(), String> {
    let parts: Vec<&str> = remote.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if !remote.starts_with('/') || parts.contains(&"..") {
        return Err("remote_path must be absolute, without \"..\"".into());
    }
    if matches!(parts.first(), Some(&("boot" | "dev" | "proc" | "sys"))) {
        return Err(format!("refusing to write under /{}", parts[0]));
    }
    Ok(())
}

fn device_info() -> Result<Vec<J>, String> {
    let script = r#"
echo "model: $(tr -d '\0' </proc/device-tree/model)"
echo "kernel: $(uname -srm)"
. /etc/os-release; echo "os: $PRETTY_NAME"
echo "uptime: $(uptime -p)"
free -m | awk '/^Mem/ {print "memory: " $7 " MB available of " $2}'
df -h / | awk 'NR==2 {print "disk: " $4 " free of " $2}'
for p in /sys/class/power_supply/*; do [ -r $p/capacity ] && echo "battery: $(cat $p/capacity)% $(cat $p/status 2>/dev/null)"; done
echo "screen: $(cat /sys/class/graphics/fb0/virtual_size) $(cat /sys/class/graphics/fb0/bits_per_pixel)bpp"
echo "keyboard: $(readlink -f /dev/input/cardputer-zero-internal)"
echo "dst: $(dpkg-query -W -f='${Version}' dst-cardputer 2>/dev/null || echo 'no package')"
echo "processes:"; ps -eo pid,tty,etime,comm | grep -E 'APPLaunch|M5Card|dst|dtach' | grep -v grep
"#;
    let out = check(device_sh(script, 30, 8000)?)?;
    Ok(vec![text(format!("serial: {}\n{}", serial()?, String::from_utf8_lossy(&out)))])
}

// ------------------------------------------------------------------- MCP

const TOOLS: &str = r#"[
{"name":"screenshot","description":"PNG of the Cardputer Zero's 320x170 screen, upscaled.","inputSchema":{"type":"object","properties":{"scale":{"type":"integer","minimum":1,"maximum":4,"description":"default 3"},"save_to":{"type":"string","description":"also write the PNG to this Mac path"}}}},
{"name":"press_keys","description":"Press keys on the device keyboard, one after another. Each item is a key or combo: letters, digits, symbols, esc, tab, enter, space, backspace, up, down, left, right, pageup, pagedown, home, end, delete, insert, f1-f12; modifiers ctrl, shift, alt, fn, sym joined with + (ctrl+space, shift+tab, fn+z = left, sym+q = ~). hold_ms: hold Tab (e.g. 1200) is dst push-to-talk; hold esc 3500 returns to the launcher home. A sleeping screen needs one press to wake; the lock screen says which keys unlock it.","inputSchema":{"type":"object","properties":{"keys":{"type":"array","items":{"type":"string"}},"hold_ms":{"type":"integer","description":"how long each key stays down, default 100 (the lock screen ignores very short taps), max 15000"},"repeat":{"type":"integer","description":"repeat the whole sequence, default 1"},"gap_ms":{"type":"integer","description":"pause between presses, default 60"}},"required":["keys"]}},
{"name":"type_text","description":"Type ASCII text as key presses (newline = Enter, which submits in most apps).","inputSchema":{"type":"object","properties":{"text":{"type":"string"},"delay_ms":{"type":"integer","description":"pause between characters, default 25"}},"required":["text"]}},
{"name":"shell","description":"Run a shell command on the device as ROOT, with a timeout and bounded output. This is the user's real device: no reboot, flashing, system configuration or package changes, and do not read secrets such as ~/.dst/config.yml.","inputSchema":{"type":"object","properties":{"command":{"type":"string"},"timeout_s":{"type":"integer","description":"default 30, max 600"},"max_output":{"type":"integer","description":"bytes kept per stream (head and tail), default 16000"}},"required":["command"]}},
{"name":"push_file","description":"Copy a file from this Mac to the device (not under /boot, /dev, /proc, /sys).","inputSchema":{"type":"object","properties":{"local_path":{"type":"string"},"remote_path":{"type":"string"},"mode":{"type":"string","description":"optional chmod, e.g. 755"}},"required":["local_path","remote_path"]}},
{"name":"device_info","description":"Model, OS, memory, disk, battery, screen, dst version and UI processes.","inputSchema":{"type":"object","properties":{}}}
]"#;

fn call(name: &str, args: &J) -> Result<Vec<J>, String> {
    match name {
        "screenshot" => screenshot(args),
        "press_keys" => press_keys(args),
        "type_text" => type_text(args),
        "shell" => shell(args),
        "push_file" => push_file(args),
        "device_info" => device_info(),
        other => Err(format!("unknown tool {other:?}")),
    }
}

/// The response to one JSON-RPC message, or `None` for a notification.
fn handle(line: &str) -> Option<J> {
    let reply = |id: J, key: &str, body: J| J::o(vec![("jsonrpc", J::s("2.0")), ("id", id), (key, body)]);
    let fail = |id: J, code: f64, msg: &str| {
        reply(id, "error", J::o(vec![("code", J::Num(code)), ("message", J::s(msg))]))
    };
    let Some(msg) = json::parse(line) else {
        return Some(fail(J::Null, -32700.0, "parse error"));
    };
    let id = msg.get("id")?.clone();
    let method = msg.get("method").and_then(J::as_str)?;
    let params = msg.get("params").cloned().unwrap_or(J::Null);
    let result = match method {
        "initialize" => J::o(vec![
            (
                "protocolVersion",
                J::s(params.get("protocolVersion").and_then(J::as_str).unwrap_or("2025-06-18")),
            ),
            ("capabilities", J::o(vec![("tools", J::o(vec![]))])),
            (
                "serverInfo",
                J::o(vec![("name", J::s("cardputer")), ("version", J::s(env!("CARGO_PKG_VERSION")))]),
            ),
        ]),
        "ping" => J::o(vec![]),
        "tools/list" => J::o(vec![("tools", json::parse(TOOLS).expect("TOOLS is valid JSON"))]),
        "tools/call" => {
            let name = params.get("name").and_then(J::as_str).unwrap_or("");
            let empty = J::o(vec![]);
            let (content, is_error) = match call(name, params.get("arguments").unwrap_or(&empty)) {
                Ok(c) => (c, false),
                Err(e) => (vec![text(e)], true),
            };
            J::o(vec![("content", J::Arr(content)), ("isError", J::Bool(is_error))])
        }
        _ => return Some(fail(id, -32601.0, "method not found")),
    };
    Some(reply(id, "result", result))
}

fn main() {
    let stdout = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = handle(&line) {
            let mut out = stdout.lock();
            if writeln!(out, "{}", response.dump()).and_then(|_| out.flush()).is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_online_cardputer() {
        let l = "List of devices attached\nCardputerZero-0000aaaa device usb:1 transport_id:54\n4152343186:5555 offline transport_id:45\n";
        assert_eq!(pick_serial(l).unwrap(), "CardputerZero-0000aaaa");
        assert!(pick_serial("List of devices attached\nemulator-1 device\n").is_err());
    }

    #[test]
    fn protocol() {
        let list = handle(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).unwrap().dump();
        assert!(list.contains("press_keys") && list.contains("device_info"));
        assert!(handle(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        assert!(handle("{").unwrap().dump().contains("-32700"));
    }

    #[test]
    fn remote_paths() {
        assert!(check_remote("/tmp/x").is_ok());
        for p in ["tmp/x", "/boot/firmware/config.txt", "//dev/fb0", "/tmp/../boot/x"] {
            assert!(check_remote(p).is_err(), "{p}");
        }
    }
}
