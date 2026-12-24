//! Cardputer Zero hardware: battery / network / proxy status line, and the
//! `device_status`, `camera_capture`, `ir` and `imu` tools.
//!
//! Everything here is sysfs, `/proc` and a few existing binaries (`ir-ctl`,
//! `rpicam-still`, `nmcli`, `ip`); no crates. Each tool registers only when its
//! hardware is present (see [`tool_defs`]), so dst on a Mac or a plain Linux
//! box does not advertise tools that can only fail. Parsers are pure functions
//! over strings so they are unit-tested with fixtures.

use crate::json::J;
use crate::tool::{obj, str_arg, Access, Fail, Param, ToolDef};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const POWER_SUPPLY: &str = "/sys/class/power_supply";
const IIO_ROOT: &str = "/sys/bus/iio/devices";
const RC_ROOT: &str = "/sys/class/rc";
const NET_ROOT: &str = "/sys/class/net";
const MIHOMO_PORT: u16 = 9090;

fn read_trim(p: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

fn read_f64(p: impl AsRef<Path>) -> Option<f64> {
    read_trim(p).and_then(|s| s.parse::<f64>().ok())
}

fn r1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0 + 0.0
}

fn r2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0 + 0.0
}

fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
    path.split(':')
        .map(|d| Path::new(d).join(bin))
        .find(|p| p.is_file())
}

// ---------------------------------------------------------------- battery

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Battery {
    pub name: String,
    pub capacity: u32,
    pub status: String,
    pub health: String,
    pub voltage_mv: Option<i64>,
    pub current_ma: Option<i64>,
    pub temp_c: Option<f64>,
    pub time_to_empty_s: Option<i64>,
    pub time_to_full_s: Option<i64>,
}

/// Parse a power_supply `uevent` into a battery (None when it is not a
/// battery or reports no capacity).
pub fn parse_battery(text: &str) -> Option<Battery> {
    let kv: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim(), v.trim()))
        .collect();
    let get = |k: &str| kv.iter().find(|(a, _)| *a == k).map(|(_, v)| *v);
    if get("POWER_SUPPLY_TYPE") != Some("Battery") {
        return None;
    }
    let capacity = get("POWER_SUPPLY_CAPACITY")?.parse::<u32>().ok()?.min(100);
    let int = |k: &str| get(k).and_then(|v| v.parse::<i64>().ok());
    Some(Battery {
        name: get("POWER_SUPPLY_NAME").unwrap_or("battery").to_string(),
        capacity,
        status: get("POWER_SUPPLY_STATUS").unwrap_or("Unknown").to_string(),
        health: get("POWER_SUPPLY_HEALTH").unwrap_or("").to_string(),
        voltage_mv: int("POWER_SUPPLY_VOLTAGE_NOW").map(|v| v / 1000),
        current_ma: int("POWER_SUPPLY_CURRENT_NOW").map(|v| v / 1000),
        // tenths of a degree Celsius
        temp_c: int("POWER_SUPPLY_TEMP").map(|v| v as f64 / 10.0),
        time_to_empty_s: int("POWER_SUPPLY_TIME_TO_EMPTY_NOW").filter(|v| *v > 0),
        time_to_full_s: int("POWER_SUPPLY_TIME_TO_FULL_NOW").filter(|v| *v > 0),
    })
}

fn read_battery() -> Option<Battery> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(POWER_SUPPLY)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    dirs.sort();
    dirs.iter()
        .filter_map(|d| std::fs::read_to_string(d.join("uevent")).ok())
        .find_map(|t| parse_battery(&t))
}

/// `86%` or `86%+` while charging.
pub fn battery_short(b: &Battery) -> String {
    let plus = if b.status == "Charging" { "+" } else { "" };
    format!("{}%{plus}", b.capacity)
}

fn fmt_duration(secs: i64) -> String {
    let m = secs / 60;
    if m >= 60 {
        format!("{}h{:02}m", m / 60, m % 60)
    } else {
        format!("{m}m")
    }
}

// ------------------------------------------------------------ small probes

/// Run a command through `sh -c` with a wall-clock budget; empty on failure.
fn run_bounded(cmd: &str, ms: u64) -> String {
    crate::hwinfo::run_bounded(cmd, ms)
}

/// Split an `nmcli -t` line on unescaped colons (`\:` and `\\` are literal).
pub fn split_nmcli(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut esc = false;
    for ch in line.chars() {
        if esc {
            cur.push(ch);
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if ch == ':' {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    out.push(cur);
    out
}

/// Active Wi-Fi from `nmcli -t -f ACTIVE,SSID,SIGNAL,FREQ dev wifi list`:
/// (ssid, signal percent, frequency text).
pub fn parse_wifi_active(text: &str) -> Option<(String, u32, String)> {
    text.lines().find_map(|l| {
        let f = split_nmcli(l);
        if f.len() >= 3 && f[0] == "yes" {
            Some((
                f[1].clone(),
                f[2].parse().unwrap_or(0),
                f.get(3).cloned().unwrap_or_default(),
            ))
        } else {
            None
        }
    })
}

/// `ip -o -4 addr show` lines -> (interface, address/prefix), loopback skipped.
pub fn parse_ip_o(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let t: Vec<&str> = l.split_whitespace().collect();
            let i = t.iter().position(|x| *x == "inet" || *x == "inet6")?;
            let dev = t.get(1)?.trim_end_matches(':').to_string();
            if dev == "lo" {
                return None;
            }
            Some((dev, t.get(i + 1)?.to_string()))
        })
        .collect()
}

fn mem_kb(meminfo: &str, key: &str) -> Option<u64> {
    meminfo.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k == key {
            v.split_whitespace().next()?.parse().ok()
        } else {
            None
        }
    })
}

fn pct_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Minimal loopback HTTP/1.0 GET (std only). Body of a 200 response.
fn http_get_local(port: u16, path: &str, ms: u64) -> Option<String> {
    use std::net::{SocketAddr, TcpStream};
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(ms)).ok()?;
    let d = Some(Duration::from_millis(ms));
    s.set_read_timeout(d).ok()?;
    s.set_write_timeout(d).ok()?;
    write!(s, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").ok()?;
    let mut buf = Vec::new();
    s.take(256 * 1024).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).to_string();
    let (head, body) = text.split_once("\r\n\r\n")?;
    if !head.lines().next()?.contains(" 200") {
        return None;
    }
    Some(body.to_string())
}

/// `now` field of a mihomo `/proxies/<name>` response.
pub fn parse_mihomo_now(body: &str) -> Option<String> {
    crate::json::parse(body)?
        .get("now")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

/// Follow selector -> url-test -> node starting at `PROXY` (mihomo REST API on
/// loopback). Returns the chain of names; empty when mihomo is unreachable.
fn proxy_chain() -> Vec<String> {
    let mut chain = Vec::new();
    let mut name = "PROXY".to_string();
    for _ in 0..4 {
        let path = format!("/proxies/{}", pct_encode(&name));
        let Some(body) = http_get_local(MIHOMO_PORT, &path, 300) else {
            break;
        };
        match parse_mihomo_now(&body) {
            Some(next) => {
                chain.push(next.clone());
                name = next;
            }
            None => break,
        }
    }
    chain
}

/// Short display name of a proxy node: drop flag emoji and the `| detail`
/// suffix, limit to `max` terminal cells.
pub fn short_node(name: &str, max: usize) -> String {
    let no_emoji: String = name
        .chars()
        .filter(|c| !(('\u{1F000}'..='\u{1FAFF}').contains(c) || ('\u{2600}'..='\u{27BF}').contains(c)))
        .collect();
    let head = no_emoji
        .split(['|', '[', '('])
        .next()
        .unwrap_or("")
        .trim();
    let mut out = String::new();
    let mut w = 0usize;
    for c in head.chars() {
        let cw = if (c as u32) >= 0x2E80 { 2 } else { 1 };
        if w + cw > max {
            break;
        }
        out.push(c);
        w += cw;
    }
    out
}

/// (name, operstate is up, is wireless) for every non-loopback interface.
fn net_interfaces() -> Vec<(String, bool, bool)> {
    let Ok(rd) = std::fs::read_dir(NET_ROOT) else {
        return Vec::new();
    };
    let mut v: Vec<(String, bool, bool)> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n != "lo")
        .map(|n| {
            let dir = Path::new(NET_ROOT).join(&n);
            let up = read_trim(dir.join("operstate")).as_deref() == Some("up");
            let wl = dir.join("wireless").exists() || n.starts_with("wl");
            (n, up, wl)
        })
        .collect();
    v.sort();
    v
}

/// `W` wifi up, `E` wired up, `WE` both, `--` neither.
pub fn net_indicator(ifs: &[(String, bool, bool)]) -> String {
    let wifi = ifs.iter().any(|(_, up, wl)| *up && *wl);
    let eth = ifs.iter().any(|(n, up, wl)| {
        *up && !*wl && (n.starts_with("eth") || n.starts_with("en") || n.starts_with("usb"))
    });
    match (wifi, eth) {
        (true, true) => "WE",
        (true, false) => "W",
        (false, true) => "E",
        _ => "--",
    }
    .to_string()
}

// ------------------------------------------------------------ status line

static STATUS_HW: AtomicBool = AtomicBool::new(true);

/// Apply `tui.status_hw`.
pub fn set_status_hw(on: bool) {
    STATUS_HW.store(on, Ordering::Relaxed);
}

struct Cache {
    text: Option<String>,
    at: Option<Instant>,
    busy: bool,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache { text: None, at: None, busy: false });
const REFRESH: Duration = Duration::from_secs(20);

fn compute_status() -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(b) = read_battery() {
        parts.push(battery_short(&b));
    }
    let ifs = net_interfaces();
    if !ifs.is_empty() {
        parts.push(net_indicator(&ifs));
    }
    if let Some(n) = proxy_chain().last() {
        let s = short_node(n, 10);
        if !s.is_empty() {
            parts.push(s);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// Cached one-line hardware status (`86%+ W JP-01`). Never blocks: a stale
/// cache triggers a background refresh and the previous text is returned.
/// None when disabled, not yet computed, or nothing is available.
pub fn status_text() -> Option<String> {
    if !STATUS_HW.load(Ordering::Relaxed) {
        return None;
    }
    let mut c = CACHE.lock().ok()?;
    let stale = c.at.map_or(true, |t| t.elapsed() >= REFRESH);
    if stale && !c.busy {
        c.busy = true;
        std::thread::spawn(|| {
            let t = compute_status();
            if let Ok(mut c) = CACHE.lock() {
                c.text = t;
                c.at = Some(Instant::now());
                c.busy = false;
            }
        });
    }
    c.text.clone()
}

// -------------------------------------------------------- device_status

fn collect_status() -> J {
    let mut kv: Vec<(&str, J)> = Vec::new();
    if let Some(b) = read_battery() {
        let mut v = vec![
            ("percent", J::Num(b.capacity as f64)),
            ("status", J::s(&b.status)),
            ("health", J::s(&b.health)),
        ];
        if let Some(x) = b.voltage_mv {
            v.push(("voltage_mv", J::Num(x as f64)));
        }
        if let Some(x) = b.current_ma {
            v.push(("current_ma", J::Num(x as f64)));
        }
        if let Some(x) = b.temp_c {
            v.push(("temp_c", J::Num(x)));
        }
        if let Some(x) = b.time_to_empty_s {
            v.push(("time_to_empty_s", J::Num(x as f64)));
        }
        if let Some(x) = b.time_to_full_s {
            v.push(("time_to_full_s", J::Num(x as f64)));
        }
        kv.push(("battery", obj(v)));
    }
    // network
    let ifs = net_interfaces();
    let mut addrs = parse_ip_o(&run_bounded("ip -o -4 addr show", 1500));
    addrs.extend(parse_ip_o(&run_bounded("ip -o -6 addr show scope global", 1500)));
    let mut ifj = Vec::new();
    for (name, up, wl) in &ifs {
        let mine: Vec<J> = addrs
            .iter()
            .filter(|(d, _)| d == name)
            .map(|(_, a)| J::s(a))
            .collect();
        ifj.push(obj(vec![
            ("name", J::s(name)),
            ("up", J::Bool(*up)),
            ("wireless", J::Bool(*wl)),
            ("addresses", J::Arr(mine)),
        ]));
    }
    let mut net = vec![("interfaces", J::Arr(ifj))];
    if let Some((ssid, sig, freq)) = parse_wifi_active(&run_bounded(
        "nmcli -t -f ACTIVE,SSID,SIGNAL,FREQ dev wifi list --rescan no",
        2000,
    )) {
        net.push((
            "wifi",
            obj(vec![
                ("ssid", J::s(&ssid)),
                ("signal_pct", J::Num(sig as f64)),
                ("freq", J::s(&freq)),
            ]),
        ));
    }
    if !ifs.is_empty() {
        kv.push(("network", obj(net)));
    }
    let chain = proxy_chain();
    if !chain.is_empty() {
        kv.push((
            "proxy",
            obj(vec![
                ("node", J::s(chain.last().unwrap())),
                ("chain", J::Arr(chain.iter().map(|s| J::s(s)).collect())),
            ]),
        ));
    }
    let mut sys: Vec<(&str, J)> = Vec::new();
    if let Some(t) = read_f64("/sys/class/thermal/thermal_zone0/temp") {
        sys.push(("cpu_temp_c", J::Num(r1(t / 1000.0))));
    }
    if let Ok(m) = std::fs::read_to_string("/proc/meminfo") {
        let g = |k| mem_kb(&m, k).unwrap_or(0) / 1024;
        sys.push(("mem_total_mb", J::Num(g("MemTotal") as f64)));
        sys.push(("mem_available_mb", J::Num(g("MemAvailable") as f64)));
        sys.push(("swap_total_mb", J::Num(g("SwapTotal") as f64)));
        sys.push(("swap_used_mb", J::Num((g("SwapTotal").saturating_sub(g("SwapFree"))) as f64)));
    }
    if let Some(u) = read_trim("/proc/uptime").and_then(|s| s.split_whitespace().next().and_then(|x| x.parse::<f64>().ok())) {
        sys.push(("uptime_s", J::Num(u.floor())));
    }
    if let Some(l) = read_trim("/proc/loadavg") {
        sys.push(("load", J::s(l.split_whitespace().take(3).collect::<Vec<_>>().join(" ").as_str())));
    }
    kv.push(("system", obj(sys)));
    obj(kv)
}

fn status_exec(_a: &J) -> Result<J, Fail> {
    Ok(collect_status())
}

fn num_of(v: &J, k: &str) -> Option<f64> {
    v.get(k).and_then(|x| x.as_num())
}

fn status_render(_a: &J, v: &J) -> String {
    let mut out: Vec<String> = Vec::new();
    if let Some(b) = v.get("battery") {
        let mut s = format!(
            "battery: {}% {}",
            num_of(b, "percent").unwrap_or(0.0),
            b.get("status").and_then(|x| x.as_str()).unwrap_or("?")
        );
        if let Some(x) = num_of(b, "voltage_mv") {
            s += &format!(", {x} mV");
        }
        if let Some(x) = num_of(b, "current_ma") {
            s += &format!(", {x} mA");
        }
        if let Some(x) = num_of(b, "temp_c") {
            s += &format!(", {x} C");
        }
        if let Some(x) = num_of(b, "time_to_full_s") {
            s += &format!(", full in {}", fmt_duration(x as i64));
        }
        if let Some(x) = num_of(b, "time_to_empty_s") {
            s += &format!(", empty in {}", fmt_duration(x as i64));
        }
        out.push(s);
    }
    if let Some(n) = v.get("network") {
        if let Some(a) = n.get("interfaces").and_then(|x| x.as_arr()) {
            for i in a {
                let addrs: Vec<&str> = i
                    .get("addresses")
                    .and_then(|x| x.as_arr())
                    .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                    .unwrap_or_default();
                out.push(format!(
                    "net {}: {}{}",
                    i.get("name").and_then(|x| x.as_str()).unwrap_or("?"),
                    if matches!(i.get("up"), Some(J::Bool(true))) { "up" } else { "down" },
                    if addrs.is_empty() { String::new() } else { format!(" {}", addrs.join(" ")) }
                ));
            }
        }
        if let Some(w) = n.get("wifi") {
            out.push(format!(
                "wifi: {} signal {}% {}",
                w.get("ssid").and_then(|x| x.as_str()).unwrap_or("?"),
                num_of(w, "signal_pct").unwrap_or(0.0),
                w.get("freq").and_then(|x| x.as_str()).unwrap_or("")
            ));
        }
    }
    match v.get("proxy") {
        Some(p) => {
            let chain: Vec<&str> = p
                .get("chain")
                .and_then(|x| x.as_arr())
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            out.push(format!("proxy (mihomo): {}", chain.join(" > ")));
        }
        None => out.push("proxy: mihomo not reachable on 127.0.0.1:9090".into()),
    }
    if let Some(s) = v.get("system") {
        if let Some(t) = num_of(s, "cpu_temp_c") {
            out.push(format!("cpu temp: {t} C"));
        }
        if let Some(t) = num_of(s, "mem_total_mb") {
            out.push(format!(
                "memory: {} MB available of {t} MB; swap {} / {} MB used",
                num_of(s, "mem_available_mb").unwrap_or(0.0),
                num_of(s, "swap_used_mb").unwrap_or(0.0),
                num_of(s, "swap_total_mb").unwrap_or(0.0)
            ));
        }
        if let Some(u) = num_of(s, "uptime_s") {
            out.push(format!(
                "uptime: {}, load {}",
                fmt_duration(u as i64),
                s.get("load").and_then(|x| x.as_str()).unwrap_or("?")
            ));
        }
    }
    out.join("\n")
}

// ------------------------------------------------------------------- IMU

/// First IIO device exposing accelerometer axes.
fn find_imu(root: &Path) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name().map_or(false, |n| n.to_string_lossy().starts_with("iio:device"))
        })
        .collect();
    dirs.sort();
    dirs.into_iter().find(|d| d.join("in_accel_x_raw").exists())
}

/// IIO conversion: (raw + offset) * scale.
pub fn iio_scaled(raw: f64, scale: f64, offset: f64) -> f64 {
    (raw + offset) * scale
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Imu {
    /// m/s^2
    pub a: [f64; 3],
    /// deg/s
    pub g: [f64; 3],
    /// die temperature, degrees C
    pub temp: Option<f64>,
}

fn read_imu(dir: &Path) -> Option<Imu> {
    let a_scale = read_f64(dir.join("in_accel_scale")).unwrap_or(1.0);
    let g_scale = read_f64(dir.join("in_anglvel_scale")).unwrap_or(1.0);
    let mut imu = Imu::default();
    for (i, ax) in ["x", "y", "z"].iter().enumerate() {
        imu.a[i] = iio_scaled(read_f64(dir.join(format!("in_accel_{ax}_raw")))?, a_scale, 0.0);
        if let Some(raw) = read_f64(dir.join(format!("in_anglvel_{ax}_raw"))) {
            // IIO angular rate is rad/s.
            imu.g[i] = iio_scaled(raw, g_scale, 0.0).to_degrees();
        }
    }
    if let Some(raw) = read_f64(dir.join("in_temp_raw")) {
        let off = read_f64(dir.join("in_temp_offset")).unwrap_or(0.0);
        let sc = read_f64(dir.join("in_temp_scale")).unwrap_or(1.0);
        // IIO temperature is milli-degrees Celsius.
        imu.temp = Some(iio_scaled(raw, sc, off) / 1000.0);
    }
    Some(imu)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Orientation {
    pub pitch: f64,
    pub roll: f64,
    pub tilt: f64,
    pub label: String,
}

/// Orientation from the gravity vector. Assumes +x right, +y towards the top
/// edge and +z out of the screen (the BMI270 as mounted on the Cardputer
/// Zero); the label names edges rather than guessing handedness.
pub fn orientation(ax: f64, ay: f64, az: f64) -> Orientation {
    let n = (ax * ax + ay * ay + az * az).sqrt();
    if n < 1.0 {
        return Orientation { pitch: 0.0, roll: 0.0, tilt: 0.0, label: "free fall / no gravity".into() };
    }
    let pitch = (-ax).atan2((ay * ay + az * az).sqrt()).to_degrees();
    let roll = ay.atan2(az).to_degrees();
    let tilt = (az / n).clamp(-1.0, 1.0).acos().to_degrees();
    // The accelerometer reads the reaction to gravity: it points "up".
    let up_edge = if ax.abs() >= ay.abs() {
        if ax > 0.0 { "right" } else { "left" }
    } else if ay > 0.0 {
        "top"
    } else {
        "bottom"
    };
    let label = if tilt < 20.0 {
        "face up".to_string()
    } else if tilt > 160.0 {
        "face down".to_string()
    } else if (70.0..=110.0).contains(&tilt) {
        match up_edge {
            "top" => "upright (top edge up)".into(),
            "bottom" => "upside down (bottom edge up)".into(),
            e => format!("standing on its {} edge", if e == "right" { "left" } else { "right" }),
        }
    } else {
        format!(
            "{} tilted {:.0} degrees ({up_edge} edge raised)",
            if az > 0.0 { "face up," } else { "face down," },
            if az > 0.0 { tilt } else { 180.0 - tilt }
        )
    };
    Orientation { pitch, roll, tilt, label }
}

struct Steps {
    count: Option<u64>,
    note: &'static str,
}

fn read_steps(dir: &Path) -> Steps {
    let input = dir.join("in_steps_input");
    let en = dir.join("in_steps_en");
    if !input.exists() {
        return Steps { count: None, note: "step counter not exposed by this driver" };
    }
    if read_trim(&en).as_deref() == Some("0") && std::fs::write(&en, "1").is_err() {
        return Steps { count: None, note: "step counter is disabled and enabling it needs root" };
    }
    match read_f64(&input) {
        Some(n) => Steps { count: Some(n as u64), note: "" },
        None => Steps { count: None, note: "step counter unreadable" },
    }
}

#[derive(Default)]
struct Stat {
    min: f64,
    max: f64,
    sum: f64,
    n: u32,
}

impl Stat {
    fn push(&mut self, x: f64) {
        if self.n == 0 || x < self.min {
            self.min = x;
        }
        if self.n == 0 || x > self.max {
            self.max = x;
        }
        self.sum += x;
        self.n += 1;
    }
    fn json(&self) -> J {
        obj(vec![
            ("min", J::Num(r2(self.min))),
            ("max", J::Num(r2(self.max))),
            ("mean", J::Num(r2(self.sum / self.n.max(1) as f64))),
        ])
    }
}

fn imu_exec(a: &J) -> Result<J, Fail> {
    let dir = find_imu(Path::new(IIO_ROOT)).ok_or_else(|| Fail::new("no IMU (IIO accelerometer) found"))?;
    let samples = crate::tool::num_arg(a, "samples").unwrap_or(1.0) as u32;
    let interval = crate::tool::num_arg(a, "interval_ms").unwrap_or(20.0) as u64;
    if (samples.saturating_sub(1)) as u64 * interval > 10_000 {
        return Err(Fail::new("burst too long: (samples-1) * interval_ms must be <= 10000"));
    }
    let mut stats: Vec<(String, Stat)> = Vec::new();
    let mut last = Imu::default();
    for i in 0..samples.max(1) {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(interval));
        }
        last = read_imu(&dir).ok_or_else(|| Fail::new("IMU read failed"))?;
        let mut put = |k: &str, x: f64| {
            if let Some(s) = stats.iter_mut().find(|(n, _)| n == k) {
                s.1.push(x);
            } else {
                let mut s = Stat::default();
                s.push(x);
                stats.push((k.to_string(), s));
            }
        };
        for (j, ax) in ["x", "y", "z"].iter().enumerate() {
            put(&format!("accel_{ax}"), last.a[j]);
            put(&format!("gyro_{ax}"), last.g[j]);
        }
    }
    let o = orientation(last.a[0], last.a[1], last.a[2]);
    let steps = read_steps(&dir);
    let mut kv = vec![
        ("accel_ms2", J::Arr(last.a.iter().map(|x| J::Num(r2(*x))).collect())),
        ("gyro_dps", J::Arr(last.g.iter().map(|x| J::Num(r2(*x))).collect())),
        ("orientation", J::s(&o.label)),
        ("pitch_deg", J::Num(r1(o.pitch))),
        ("roll_deg", J::Num(r1(o.roll))),
        ("tilt_deg", J::Num(r1(o.tilt))),
    ];
    if let Some(t) = last.temp {
        kv.push(("temp_c", J::Num(r1(t))));
    }
    match steps.count {
        Some(n) => kv.push(("steps", J::Num(n as f64))),
        None => kv.push(("steps_unavailable", J::s(steps.note))),
    }
    if samples > 1 {
        kv.push(("samples", J::Num(samples as f64)));
        kv.push((
            "stats",
            J::Obj(stats.iter().map(|(k, s)| (k.clone(), s.json())).collect()),
        ));
    }
    Ok(obj(kv))
}

fn vec3(v: Option<&J>) -> String {
    v.and_then(|x| x.as_arr())
        .map(|a| a.iter().filter_map(|x| x.as_num()).map(|x| format!("{x}")).collect::<Vec<_>>().join(", "))
        .unwrap_or_default()
}

fn imu_render(_a: &J, v: &J) -> String {
    let mut s = format!(
        "accel (m/s^2) x,y,z: {}\ngyro (deg/s) x,y,z: {}\norientation: {} (pitch {} deg, roll {} deg, tilt from flat {} deg)",
        vec3(v.get("accel_ms2")),
        vec3(v.get("gyro_dps")),
        v.get("orientation").and_then(|x| x.as_str()).unwrap_or("?"),
        num_of(v, "pitch_deg").unwrap_or(0.0),
        num_of(v, "roll_deg").unwrap_or(0.0),
        num_of(v, "tilt_deg").unwrap_or(0.0),
    );
    if let Some(t) = num_of(v, "temp_c") {
        s += &format!("\nsensor temperature: {t} C");
    }
    match num_of(v, "steps") {
        Some(n) => s += &format!("\nsteps: {n}"),
        None => {
            s += &format!(
                "\nsteps: unavailable ({})",
                v.get("steps_unavailable").and_then(|x| x.as_str()).unwrap_or("?")
            )
        }
    }
    if let Some(J::Obj(st)) = v.get("stats") {
        s += &format!("\nburst of {} samples (min / max / mean):", num_of(v, "samples").unwrap_or(0.0));
        for (k, x) in st {
            s += &format!(
                "\n  {k}: {} / {} / {}",
                num_of(x, "min").unwrap_or(0.0),
                num_of(x, "max").unwrap_or(0.0),
                num_of(x, "mean").unwrap_or(0.0)
            );
        }
    }
    s
}

// ---------------------------------------------------------------- camera

fn camera_bin() -> Option<PathBuf> {
    which("rpicam-still").or_else(|| which("libcamera-still"))
}

/// Map rpicam stderr to a short actionable message.
pub fn camera_error(stderr: &str) -> String {
    let low = stderr.to_ascii_lowercase();
    if low.contains("no cameras available") {
        "no camera detected (check the ribbon cable / camera overlay)".into()
    } else if low.contains("failed to acquire camera")
        || low.contains("device or resource busy")
        || low.contains("pipeline handler in use")
    {
        "camera is busy: another process (rpicam, libcamera, a video call) is using it".into()
    } else {
        let tail: String = stderr
            .lines()
            .filter(|l| !l.trim().is_empty())
            .last()
            .unwrap_or("capture failed")
            .chars()
            .take(160)
            .collect();
        format!("capture failed: {tail}")
    }
}

/// Run a command with a wall-clock limit; (success, stderr).
fn run_limited(cmd: &mut Command, limit: Duration) -> Result<(bool, String), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {:?}: {e}", cmd.get_program()))?;
    let pipe = child.stderr.take();
    let h = pipe.map(|p| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = p.take(32 * 1024).read_to_end(&mut b);
            String::from_utf8_lossy(&b).to_string()
        })
    });
    let t0 = Instant::now();
    let ok = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.success(),
            Ok(None) => {}
            Err(e) => return Err(e.to_string()),
        }
        if t0.elapsed() >= limit || crate::tool::cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("timed out after {} s", limit.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Ok((ok, h.and_then(|h| h.join().ok()).unwrap_or_default()))
}

fn prune_captures(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut v: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .map(|n| {
                    let n = n.to_string_lossy();
                    n.starts_with("camera-") && n.ends_with(".jpg")
                })
                .unwrap_or(false)
        })
        .collect();
    v.sort();
    let drop = v.len().saturating_sub(keep);
    for p in v.into_iter().take(drop) {
        let _ = std::fs::remove_file(p);
    }
}

fn camera_exec(a: &J) -> Result<J, Fail> {
    let bin = camera_bin().ok_or_else(|| Fail::new("rpicam-still is not installed"))?;
    let w = crate::tool::num_arg(a, "width").unwrap_or(1280.0) as u32;
    let h = crate::tool::num_arg(a, "height").unwrap_or(960.0) as u32;
    let look = matches!(a.get("look"), Some(J::Bool(true)));
    let dir = crate::config::tmp_dir();
    std::fs::create_dir_all(&dir).map_err(|e| Fail::new(format!("{}: {e}", dir.display())))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = dir.join(format!("camera-{stamp}.jpg"));
    let mut cmd = Command::new(bin);
    // The Cardputer Zero's IMX219 is mounted upside down relative to how the
    // device is held, so every capture is rotated 180° (hflip + vflip).
    cmd.args(["-n", "-t", "500", "-q", "85", "--rotation", "180", "--width"])
        .arg(w.to_string())
        .arg("--height")
        .arg(h.to_string())
        .arg("-o")
        .arg(&path);
    let ev = crate::tool::num_arg(a, "ev").unwrap_or(0.0).clamp(-4.0, 4.0).round() as i32;
    if ev != 0 {
        cmd.arg("--ev").arg(ev.to_string());
    }
    if let Some(m) = crate::tool::str_arg(a, "metering") {
        if matches!(m.as_str(), "centre" | "spot" | "average") {
            cmd.arg("--metering").arg(m);
        }
    }
    let (ok, err) = run_limited(&mut cmd, Duration::from_secs(20)).map_err(Fail::new)?;
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if !ok || size == 0 {
        let _ = std::fs::remove_file(&path);
        return Err(Fail::new(camera_error(&err)));
    }
    prune_captures(&dir, 6);
    let p = path.display().to_string();
    let mut kv = vec![
        ("path", J::s(&p)),
        ("width", J::Num(w as f64)),
        ("height", J::Num(h as f64)),
        ("bytes", J::Num(size as f64)),
        ("look", J::Bool(look)),
    ];
    if look {
        // Same contract as read_image: the harness turns `data_url` into an
        // image block for exactly one request.
        let att = crate::vision::Attachment::load(&p).map_err(Fail::new)?;
        kv.push(("data_url", J::s(&att.data_url())));
    }
    Ok(obj(kv))
}

fn camera_render(_a: &J, v: &J) -> String {
    let p = crate::config::home_shorten(v.get("path").and_then(|x| x.as_str()).unwrap_or(""));
    let kb = (num_of(v, "bytes").unwrap_or(0.0) as u64 / 1024).max(1);
    let base = format!(
        "captured {}x{} JPEG ({kb} KB) to {p}. Files in ~/.dst/tmp are pruned automatically (newest 6 kept).",
        num_of(v, "width").unwrap_or(0.0),
        num_of(v, "height").unwrap_or(0.0)
    );
    if matches!(v.get("look"), Some(J::Bool(true))) {
        format!("{base} The photo is attached to this tool result; describe or answer from what you can see.")
    } else {
        format!("{base} Use read_image on that path (or call again with look=true) to see it.")
    }
}

// -------------------------------------------------------------------- IR

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IrRole {
    Tx,
    Rx,
}

/// Find the lirc device node for a role from `/sys/class/rc`: the receiver
/// exposes a decoder `protocols` file, the bit-banged transmitter does not.
pub fn find_lirc(rc_root: &Path, role: IrRole) -> Option<PathBuf> {
    let mut rcs: Vec<PathBuf> = std::fs::read_dir(rc_root)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    rcs.sort();
    for rc in rcs {
        let Ok(rd) = std::fs::read_dir(&rc) else { continue };
        let lirc = rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .find(|n| n.starts_with("lirc"));
        let Some(node) = lirc else { continue };
        let uev = read_trim(rc.join("uevent")).unwrap_or_default();
        let is_tx = uev.contains("-tx") || uev.contains("_tx") || !rc.join("protocols").exists();
        if (role == IrRole::Tx) == is_tx {
            return Some(Path::new("/dev").join(node));
        }
    }
    None
}

/// Parse `ir-ctl -r` output (`+9000 -4500 ...`, or mode2 `pulse N`/`space N`)
/// into alternating pulse/space durations in microseconds, starting with a pulse.
pub fn parse_ir_timings(text: &str) -> Vec<u32> {
    let mut v: Vec<(bool, u32)> = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        let toks: Vec<&str> = line.split_whitespace().collect();
        let mut i = 0;
        while i < toks.len() {
            let t = toks[i];
            if let Some(n) = t.strip_prefix('+').and_then(|x| x.parse::<u32>().ok()) {
                v.push((true, n));
            } else if let Some(n) = t.strip_prefix('-').and_then(|x| x.parse::<u32>().ok()) {
                v.push((false, n));
            } else if (t == "pulse" || t == "space") && i + 1 < toks.len() {
                if let Ok(n) = toks[i + 1].parse::<u32>() {
                    v.push((t == "pulse", n));
                    i += 1;
                }
            }
            i += 1;
        }
    }
    // Normalise to strictly alternating, pulse first.
    let mut out: Vec<u32> = Vec::new();
    let mut want_pulse = true;
    for (p, n) in v {
        if p == want_pulse {
            out.push(n);
            want_pulse = !want_pulse;
        } else if let Some(l) = out.last_mut() {
            *l += n; // two same-kind entries in a row merge
        }
    }
    out
}

fn near(v: u32, target: u32, pct: u32) -> bool {
    let d = (v as i64 - target as i64).unsigned_abs() as u32;
    d * 100 <= target * pct
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decoded {
    pub protocol: &'static str,
    /// `proto:0x...` as understood by `ir-ctl -S`.
    pub code: String,
    pub repeat: bool,
}

fn decode_nec(t: &[u32]) -> Option<Decoded> {
    if t.len() < 3 || !near(t[0], 9000, 30) {
        return None;
    }
    if near(t[1], 2250, 30) {
        return Some(Decoded { protocol: "nec", code: String::new(), repeat: true });
    }
    if !near(t[1], 4500, 30) || t.len() < 2 + 64 {
        return None;
    }
    let mut bytes = [0u8; 4];
    for i in 0..32 {
        let (p, s) = (t[2 + 2 * i], t[3 + 2 * i]);
        if !near(p, 560, 45) {
            return None;
        }
        let bit = if near(s, 1690, 35) {
            1
        } else if near(s, 560, 45) {
            0
        } else {
            return None;
        };
        bytes[i / 8] |= bit << (i % 8);
    }
    let [a, na, c, nc] = bytes;
    let (protocol, code) = if c == !nc && a == !na {
        ("nec", format!("nec:0x{a:02x}{c:02x}"))
    } else if c == !nc {
        ("necx", format!("necx:0x{a:02x}{na:02x}{c:02x}"))
    } else {
        ("nec32", format!("nec32:0x{a:02x}{na:02x}{c:02x}{nc:02x}"))
    };
    Some(Decoded { protocol, code, repeat: false })
}

fn decode_sony(t: &[u32]) -> Option<Decoded> {
    if t.len() < 2 || !near(t[0], 2400, 25) || !near(t[1], 600, 40) {
        return None;
    }
    let mut bits: u32 = 0;
    let mut n = 0u32;
    let mut i = 2;
    while i < t.len() && n < 20 {
        let bit = if near(t[i], 1200, 30) {
            1
        } else if near(t[i], 600, 35) {
            0
        } else {
            break;
        };
        bits |= bit << n;
        n += 1;
        i += 1;
        if i < t.len() {
            if !near(t[i], 600, 40) {
                break; // frame gap
            }
            i += 1;
        }
    }
    let cmd = bits & 0x7f;
    match n {
        12 => Some(Decoded {
            protocol: "sony12",
            code: format!("sony12:0x{:x}", ((bits >> 7) & 0x1f) << 16 | cmd),
            repeat: false,
        }),
        15 => Some(Decoded {
            protocol: "sony15",
            code: format!("sony15:0x{:x}", ((bits >> 7) & 0xff) << 16 | cmd),
            repeat: false,
        }),
        20 => Some(Decoded {
            protocol: "sony20",
            code: format!(
                "sony20:0x{:x}",
                ((bits >> 7) & 0x1f) << 16 | ((bits >> 12) & 0xff) << 8 | cmd
            ),
            repeat: false,
        }),
        _ => None,
    }
}

/// Decode a captured frame (NEC family and Sony SIRC). Other protocols come
/// back as raw timings that can still be saved and replayed.
pub fn decode_ir(t: &[u32]) -> Option<Decoded> {
    decode_nec(t).or_else(|| decode_sony(t))
}

/// `raw:+9000 -4500 ...` replayable form of a timing list.
pub fn raw_code(t: &[u32]) -> String {
    let body: Vec<String> = t
        .iter()
        .enumerate()
        .map(|(i, n)| format!("{}{n}", if i % 2 == 0 { '+' } else { '-' }))
        .collect();
    format!("raw:{}", body.join(" "))
}

const MAX_RAW_EDGES: usize = 1024;
const MAX_RAW_US: u64 = 2_000_000;

/// A validated, sendable code.
#[derive(Debug, Clone, PartialEq)]
pub enum IrCode {
    Scan(String),
    Raw(Vec<u32>),
}

pub fn parse_ir_code(s: &str) -> Result<IrCode, String> {
    let s = s.trim();
    if let Some(body) = s.strip_prefix("raw:") {
        let mut t = parse_ir_timings(body);
        if t.len() % 2 == 0 && !t.is_empty() {
            t.pop(); // a trailing space carries no information
        }
        if t.len() < 3 {
            return Err("raw code needs at least a pulse, a space and a pulse (+N -N +N ...)".into());
        }
        if t.len() > MAX_RAW_EDGES {
            return Err(format!("raw code has {} edges (max {MAX_RAW_EDGES})", t.len()));
        }
        if t.iter().any(|n| *n == 0 || *n > 200_000) || t.iter().map(|n| *n as u64).sum::<u64>() > MAX_RAW_US {
            return Err("raw code has an implausible duration (each edge <= 200 ms, total <= 2 s)".into());
        }
        return Ok(IrCode::Raw(t));
    }
    let (proto, val) = s.split_once(':').ok_or("expected protocol:0xSCANCODE (e.g. nec:0x00ff) or raw:+9000 -4500 ...")?;
    let hex = val.trim().strip_prefix("0x").or_else(|| val.trim().strip_prefix("0X")).ok_or("scancode must be hex like 0x1a2b")?;
    let proto_ok = !proto.is_empty() && proto.len() <= 16 && proto.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !proto_ok || hex.is_empty() || hex.len() > 8 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("expected protocol:0xSCANCODE with a lowercase protocol name and up to 8 hex digits".into());
    }
    Ok(IrCode::Scan(format!("{proto}:0x{}", hex.to_ascii_lowercase())))
}

fn ir_codes_path() -> PathBuf {
    crate::config::home().join("ir-codes.json")
}

fn ir_last_path() -> PathBuf {
    crate::config::tmp_dir().join("ir-last.txt")
}

fn load_codes() -> Vec<(String, String)> {
    let Some(text) = std::fs::read_to_string(ir_codes_path()).ok() else { return Vec::new() };
    match crate::json::parse(&text) {
        Some(J::Obj(kv)) => kv
            .into_iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
            .collect(),
        _ => Vec::new(),
    }
}

fn clean_name(s: &str) -> Result<String, String> {
    let n = s.trim().to_lowercase();
    if n.is_empty() || n.chars().count() > 40 || n.chars().any(|c| c.is_control()) {
        return Err("name must be 1-40 printable characters (e.g. \"tv power\")".into());
    }
    Ok(n)
}

fn store_code(name: &str, code: &str) -> Result<(), String> {
    let mut all = load_codes();
    all.retain(|(k, _)| k != name);
    all.push((name.to_string(), code.to_string()));
    all.sort();
    let json = J::Obj(all.into_iter().map(|(k, v)| (k, J::s(&v))).collect()).dump();
    let path = ir_codes_path();
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
}

fn timings_summary(t: &[u32]) -> String {
    if t.is_empty() {
        return String::new();
    }
    let total: u64 = t.iter().map(|n| *n as u64).sum();
    let head: Vec<String> = t.iter().take(6).map(|n| n.to_string()).collect();
    format!("{} edges, {:.1} ms, starts {} us", t.len(), total as f64 / 1000.0, head.join("/"))
}

fn ir_receive(a: &J) -> Result<J, Fail> {
    let rx = find_lirc(Path::new(RC_ROOT), IrRole::Rx).ok_or_else(|| Fail::new("no IR receiver (lirc) device found"))?;
    let secs = crate::tool::num_arg(a, "seconds").unwrap_or(5.0) as u64;
    let name = match str_arg(a, "name").filter(|n| !n.trim().is_empty()) {
        Some(n) => Some(clean_name(&n).map_err(Fail::new)?),
        None => None,
    };
    let mut child = Command::new("ir-ctl")
        .arg("-d")
        .arg(&rx)
        .args(["-r", "-1", "-t", "150000"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Fail::new(format!("ir-ctl: {e}")))?;
    let (tx, rxc) = std::sync::mpsc::channel::<String>();
    if let Some(so) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = so.take(256 * 1024).read_to_string(&mut s);
            let _ = tx.send(s);
        });
    }
    let err_h = child.stderr.take().map(|p| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = p.take(8 * 1024).read_to_string(&mut s);
            s
        })
    });
    // One-shot mode exits by itself after the first complete message; kill it
    // at the deadline otherwise.
    let t0 = Instant::now();
    let mut exited_ok = false;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                exited_ok = st.success();
                break;
            }
            Ok(None) => {}
            Err(_) => break,
        }
        if t0.elapsed() >= Duration::from_secs(secs) || crate::tool::cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let out = rxc.recv_timeout(Duration::from_millis(500)).unwrap_or_default();
    let err = err_h.and_then(|h| h.join().ok()).unwrap_or_default();
    let t = parse_ir_timings(&out);
    if t.is_empty() {
        if !exited_ok && !err.trim().is_empty() {
            return Err(Fail::new(format!("ir-ctl: {}", err.lines().next().unwrap_or("failed").trim())));
        }
        return Ok(obj(vec![
            ("received", J::Bool(false)),
            ("seconds", J::Num(secs as f64)),
        ]));
    }
    let dec = decode_ir(&t);
    let code = match &dec {
        Some(d) if !d.repeat => d.code.clone(),
        _ => raw_code(&t),
    };
    let _ = std::fs::create_dir_all(crate::config::tmp_dir());
    let _ = std::fs::write(ir_last_path(), &code);
    let mut kv = vec![
        ("received", J::Bool(true)),
        ("timings", J::s(&timings_summary(&t))),
        ("protocol", J::s(dec.as_ref().map(|d| d.protocol).unwrap_or("unknown"))),
        ("repeat", J::Bool(dec.as_ref().map(|d| d.repeat).unwrap_or(false))),
        ("code", J::s(&code)),
    ];
    if let Some(n) = name {
        store_code(&n, &code).map_err(Fail::new)?;
        kv.push(("saved_as", J::s(&n)));
    }
    Ok(obj(kv))
}

fn ir_send(a: &J) -> Result<J, Fail> {
    let tx = find_lirc(Path::new(RC_ROOT), IrRole::Tx).ok_or_else(|| Fail::new("no IR transmitter (lirc) device found"))?;
    let (code_text, from_name) = match (str_arg(a, "code").filter(|c| !c.trim().is_empty()), str_arg(a, "name").filter(|c| !c.trim().is_empty())) {
        (Some(c), _) => (c, None),
        (None, Some(n)) => {
            let n = clean_name(&n).map_err(Fail::new)?;
            let c = load_codes()
                .into_iter()
                .find(|(k, _)| *k == n)
                .map(|(_, v)| v)
                .ok_or_else(|| Fail::new(format!("no saved IR code named '{n}' (action=list shows them)")))?;
            (c, Some(n))
        }
        (None, None) => return Err(Fail::new("send needs 'code' (nec:0x... or raw:...) or the 'name' of a saved code")),
    };
    let code = parse_ir_code(&code_text).map_err(Fail::new)?;
    let mut cmd = Command::new("ir-ctl");
    cmd.arg("-d").arg(&tx);
    let mut tmp = None;
    match &code {
        IrCode::Scan(s) => {
            cmd.arg("-S").arg(s);
        }
        IrCode::Raw(t) => {
            let p = crate::config::tmp_dir().join(format!("ir-send-{}.txt", std::process::id()));
            let _ = std::fs::create_dir_all(crate::config::tmp_dir());
            let body: String = t
                .iter()
                .enumerate()
                .map(|(i, n)| format!("{}{n}\n", if i % 2 == 0 { '+' } else { '-' }))
                .collect();
            std::fs::write(&p, body).map_err(|e| Fail::new(format!("{}: {e}", p.display())))?;
            cmd.args(["-c", "38000", "-s"]).arg(&p);
            tmp = Some(p);
        }
    }
    let res = run_limited(&mut cmd, Duration::from_secs(8));
    if let Some(p) = tmp {
        let _ = std::fs::remove_file(p);
    }
    let (ok, err) = res.map_err(Fail::new)?;
    if !ok {
        return Err(Fail::new(format!("ir-ctl send failed: {}", err.lines().next().unwrap_or("unknown error").trim())));
    }
    let mut kv = vec![("sent", J::Bool(true)), ("code", J::s(&code_text.chars().take(80).collect::<String>()))];
    if let Some(n) = from_name {
        kv.push(("name", J::s(&n)));
    }
    Ok(obj(kv))
}

fn ir_exec(a: &J) -> Result<J, Fail> {
    match str_arg(a, "action").as_deref() {
        Some("receive") => ir_receive(a),
        Some("send") => ir_send(a),
        Some("list") => {
            let codes = load_codes();
            Ok(obj(vec![(
                "codes",
                J::Obj(codes.into_iter().map(|(k, v)| (k, J::s(&v))).collect()),
            )]))
        }
        Some("save") => {
            let name = clean_name(&str_arg(a, "name").unwrap_or_default()).map_err(Fail::new)?;
            let code = match str_arg(a, "code").filter(|c| !c.trim().is_empty()) {
                Some(c) => c,
                None => std::fs::read_to_string(ir_last_path())
                    .map_err(|_| Fail::new("no code given and nothing was received yet (use action=receive first)"))?
                    .trim()
                    .to_string(),
            };
            parse_ir_code(&code).map_err(Fail::new)?;
            store_code(&name, &code).map_err(Fail::new)?;
            Ok(obj(vec![("saved_as", J::s(&name)), ("code", J::s(&code.chars().take(80).collect::<String>()))]))
        }
        _ => Err(Fail::new("action must be one of receive, send, save, list")),
    }
}

fn ir_render(_a: &J, v: &J) -> String {
    if matches!(v.get("sent"), Some(J::Bool(true))) {
        return format!(
            "sent IR {}{}",
            v.get("name").and_then(|x| x.as_str()).map(|n| format!("'{n}' ")).unwrap_or_default(),
            v.get("code").and_then(|x| x.as_str()).unwrap_or("")
        );
    }
    if let Some(J::Obj(c)) = v.get("codes") {
        if c.is_empty() {
            return "no saved IR codes".into();
        }
        return c
            .iter()
            .map(|(k, x)| {
                let s = x.as_str().unwrap_or("");
                let short: String = s.chars().take(40).collect();
                format!("{k}: {short}{}", if s.chars().count() > 40 { "..." } else { "" })
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if let Some(n) = v.get("saved_as").and_then(|x| x.as_str()) {
        if v.get("received").is_none() {
            return format!("saved IR code as '{n}'");
        }
    }
    if matches!(v.get("received"), Some(J::Bool(false))) {
        return format!(
            "no IR signal received in {} s (point the remote at the receiver and press a button)",
            num_of(v, "seconds").unwrap_or(0.0)
        );
    }
    let code = v.get("code").and_then(|x| x.as_str()).unwrap_or("");
    let shown: String = code.chars().take(120).collect();
    let mut s = format!(
        "received IR: protocol {}{}, {}\ncode: {shown}{}",
        v.get("protocol").and_then(|x| x.as_str()).unwrap_or("unknown"),
        if matches!(v.get("repeat"), Some(J::Bool(true))) { " (repeat frame)" } else { "" },
        v.get("timings").and_then(|x| x.as_str()).unwrap_or(""),
        if code.chars().count() > 120 { "..." } else { "" }
    );
    if let Some(n) = v.get("saved_as").and_then(|x| x.as_str()) {
        s += &format!("\nsaved as '{n}' in ~/.dst/ir-codes.json");
    } else {
        s += "\nuse action=save with a name to keep it";
    }
    s
}

// ----------------------------------------------------------- registration

fn hw_access(key: &'static str) -> fn(&J) -> Access {
    match key {
        "camera" => |_| Access::Write("hw:camera".into()),
        "ir" => |_| Access::Write("hw:ir".into()),
        _ => |_| Access::Read("hw:imu".into()),
    }
}

fn has_status_sources() -> bool {
    cfg!(target_os = "linux")
        && (Path::new("/proc/uptime").exists())
        && (Path::new("/sys/class/thermal/thermal_zone0").exists()
            || Path::new(POWER_SUPPLY).exists())
}

/// Hardware tools for the hardware that is actually here.
pub fn tool_defs() -> Vec<ToolDef> {
    let mut v = Vec::new();
    if has_status_sources() {
        v.push(ToolDef {
            name: "device_status",
            description: "Report this device's live state: battery (percent, charging, voltage, \
current, time left), network (interfaces, IPs, Wi-Fi SSID and signal), the proxy node mihomo is \
using, CPU temperature, memory/swap and uptime. Read-only; use it for \"how much battery is left\", \
\"am I online\", \"which proxy node\", \"is it overheating\".",
            params: vec![],
            concurrency_safe: true,
            access: None,
            timeout_ms: 8_000,
            execute: status_exec,
            schema_override: None,
            dynamic: None,
            render: status_render,
            present: |_| "device_status".into(),
            post: None,
        });
    }
    if camera_bin().is_some() {
        v.push(ToolDef {
            name: "camera_capture",
            description: "Take a photo with the device camera (IMX219) and save it as a JPEG under \
~/.dst/tmp (the newest 6 are kept). Pass look=true to also attach the photo to this tool result so \
you can see it in the same turn; otherwise only the path is returned and read_image can open it \
later. Fails cleanly when the camera is missing or busy. The camera is a privacy-sensitive sensor: \
only capture when the user asked to look at something.",
            params: vec![
                Param::opt("width", "integer", "Image width in pixels.").range(160, 1920).default_int(1280),
                Param::opt("height", "integer", "Image height in pixels.").range(120, 1440).default_int(960),
                Param::opt("look", "boolean", "Attach the photo so you can see it this turn (needs an image-capable model).")
                    .default_bool(false),
                Param::opt(
                    "ev",
                    "integer",
                    "Exposure compensation in stops. Raise it (e.g. 1-2) when the subject is backlit and came \
out too dark; lower it when highlights are blown.",
                )
                .range(-4, 4)
                .default_int(0),
                Param::one_of_opt(
                    "metering",
                    "Metering mode: centre (default, centre-weighted), spot (expose for the centre spot, \
good for a backlit face), average (whole frame).",
                    &["centre", "spot", "average"],
                ),
            ],
            concurrency_safe: false,
            access: Some(hw_access("camera")),
            timeout_ms: 25_000,
            execute: camera_exec,
            schema_override: None,
            dynamic: None,
            render: camera_render,
            present: |a| {
                format!(
                    "camera_capture{}",
                    if matches!(a.get("look"), Some(J::Bool(true))) { " (look)" } else { "" }
                )
            },
            post: None,
        });
    }
    let rc = Path::new(RC_ROOT);
    if which("ir-ctl").is_some()
        && (find_lirc(rc, IrRole::Rx).is_some() || find_lirc(rc, IrRole::Tx).is_some())
    {
        v.push(ToolDef {
            name: "ir",
            description: "Infrared remote control. action=receive listens up to `seconds` for ONE \
button press and returns the decoded code (nec/necx/nec32/sony12/15/20 as `proto:0xSCANCODE`) or \
replayable raw timings (`raw:+9000 -4500 ...`); pass `name` to learn it straight into \
~/.dst/ir-codes.json (\"learn the TV power button\"). action=send transmits `code` or a saved \
`name` (\"turn the TV off\") - it changes the real world, so it is permission-gated. \
action=save stores `name` -> `code` (default: the last received code). action=list shows saved codes.",
            params: vec![
                Param::one_of("action", "What to do.", &["receive", "send", "save", "list"]),
                Param::opt("seconds", "integer", "receive: how long to listen.").range(1, 30).default_int(5),
                Param::opt("name", "string", "Saved-code name, e.g. \"tv power\" (receive: learn into it; send: use it; save: store as)."),
                Param::opt("code", "string", "send/save: `protocol:0xSCANCODE` (e.g. nec:0x00ff) or `raw:+9000 -4500 +560 ...`."),
                Param::safeguard_approval(),
                Param::safeguard_reason(),
            ],
            concurrency_safe: false,
            access: Some(hw_access("ir")),
            timeout_ms: 40_000,
            execute: ir_exec,
            schema_override: None,
            dynamic: None,
            render: ir_render,
            present: |a| {
                let act = str_arg(a, "action").unwrap_or_default();
                let tail = str_arg(a, "name").or_else(|| str_arg(a, "code")).unwrap_or_default();
                format!("ir {act} {}", tail.chars().take(24).collect::<String>()).trim().to_string()
            },
            post: None,
        });
    }
    if find_imu(Path::new(IIO_ROOT)).is_some() {
        v.push(ToolDef {
            name: "imu",
            description: "Read the IMU (BMI270): acceleration in m/s^2, rotation in deg/s, sensor \
temperature, pitch/roll and a plain orientation (\"face up\", \"standing on its left edge\", ...), \
and the step counter when it is enabled. For motion or shake detection pass samples>1 to get \
min/max/mean over a short burst. There is no compass on this unit.",
            params: vec![
                Param::opt("samples", "integer", "Readings to take (1 = single reading).").range(1, 200).default_int(1),
                Param::opt("interval_ms", "integer", "Delay between burst readings.").range(5, 1000).default_int(20),
            ],
            concurrency_safe: true,
            access: Some(hw_access("imu")),
            timeout_ms: 15_000,
            execute: imu_exec,
            schema_override: None,
            dynamic: None,
            render: imu_render,
            present: |a| {
                match crate::tool::num_arg(a, "samples") {
                    Some(n) if n > 1.0 => format!("imu x{n}"),
                    _ => "imu".into(),
                }
            },
            post: None,
        });
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const UEVENT: &str = "DEVTYPE=power_supply\nPOWER_SUPPLY_NAME=bq27220-0\nPOWER_SUPPLY_TYPE=Battery\n\
POWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_HEALTH=Good\nPOWER_SUPPLY_VOLTAGE_NOW=4008000\n\
POWER_SUPPLY_CURRENT_NOW=550000\nPOWER_SUPPLY_CAPACITY=81\nPOWER_SUPPLY_TEMP=427\n\
POWER_SUPPLY_TIME_TO_FULL_NOW=1620\nPOWER_SUPPLY_TYPE=Battery\n";

    #[test]
    fn battery_uevent_parses() {
        let b = parse_battery(UEVENT).unwrap();
        assert_eq!(b.capacity, 81);
        assert_eq!(b.status, "Charging");
        assert_eq!(b.voltage_mv, Some(4008));
        assert_eq!(b.current_ma, Some(550));
        assert_eq!(b.temp_c, Some(42.7));
        assert_eq!(b.time_to_full_s, Some(1620));
        assert_eq!(b.time_to_empty_s, None);
        assert_eq!(battery_short(&b), "81%+");
        let d = parse_battery(&UEVENT.replace("Charging", "Discharging")).unwrap();
        assert_eq!(battery_short(&d), "81%");
    }

    #[test]
    fn non_battery_supply_is_ignored() {
        assert!(parse_battery("POWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=1\n").is_none());
        assert!(parse_battery("POWER_SUPPLY_TYPE=Battery\n").is_none());
    }

    #[test]
    fn iio_scaling_matches_the_device_numbers() {
        // in_accel_z_raw=1858, scale 0.002394 -> 4.448 m/s^2
        assert!((iio_scaled(1858.0, 0.002394, 0.0) - 4.4481).abs() < 1e-3);
        // temp: (13309 + 11776) * 1.953125 / 1000 = 48.99 C
        assert!((iio_scaled(13309.0, 1.953125, 11776.0) / 1000.0 - 48.994).abs() < 1e-2);
        // gyro 1065 raw-ish: rad/s -> deg/s
        assert!((iio_scaled(100.0, 0.001065, 0.0).to_degrees() - 6.1017).abs() < 1e-2);
    }

    #[test]
    fn orientation_labels() {
        assert_eq!(orientation(0.1, 0.2, 9.8).label, "face up");
        assert_eq!(orientation(0.0, 0.0, -9.8).label, "face down");
        assert_eq!(orientation(0.0, 9.8, 0.3).label, "upright (top edge up)");
        assert_eq!(orientation(9.8, 0.0, 0.3).label, "standing on its left edge");
        assert_eq!(orientation(-9.8, 0.0, 0.3).label, "standing on its right edge");
        let o = orientation(-8.3, 0.46, 4.45);
        assert!(o.label.contains("left edge raised"), "{}", o.label);
        assert!(o.tilt > 55.0 && o.tilt < 65.0);
    }

    #[test]
    fn nmcli_and_ip_parsers() {
        assert_eq!(split_nmcli(r"yes:my\:net:70:5180 MHz"), vec!["yes", "my:net", "70", "5180 MHz"]);
        let w = parse_wifi_active("no:other:30:2412 MHz\nyes:xianer927:70:5180 MHz\n").unwrap();
        assert_eq!(w, ("xianer927".to_string(), 70, "5180 MHz".to_string()));
        assert!(parse_wifi_active("no:a:1:2\n").is_none());
        let ip = "1: lo    inet 127.0.0.1/8 scope host lo\n3: wlan0    inet 192.168.1.50/24 brd 192.168.1.255 scope global wlan0\n";
        assert_eq!(parse_ip_o(ip), vec![("wlan0".to_string(), "192.168.1.50/24".to_string())]);
    }

    #[test]
    fn mihomo_json_and_names() {
        assert_eq!(parse_mihomo_now(r#"{"all":["a"],"now":"AUTO","type":"Selector"}"#).as_deref(), Some("AUTO"));
        assert_eq!(parse_mihomo_now(r#"{"name":"node","type":"Vless"}"#), None);
        assert_eq!(short_node("\u{1F1EF}\u{1F1F5} JP-01 | IEPL", 10), "JP-01");
        assert_eq!(short_node("node-alpha", 5), "node-");
        assert_eq!(pct_encode("AUTO"), "AUTO");
        assert_eq!(pct_encode("日"), "%E6%97%A5");
    }

    #[test]
    fn net_indicator_cases() {
        let w = |up| ("wlan0".to_string(), up, true);
        let e = |up| ("eth0".to_string(), up, false);
        assert_eq!(net_indicator(&[w(true), e(false)]), "W");
        assert_eq!(net_indicator(&[w(true), e(true)]), "WE");
        assert_eq!(net_indicator(&[w(false), e(true)]), "E");
        assert_eq!(net_indicator(&[w(false), e(false)]), "--");
    }

    #[test]
    fn camera_errors_are_friendly() {
        assert!(camera_error("ERROR: *** no cameras available ***").contains("no camera"));
        assert!(camera_error("ERROR: failed to acquire camera /base/...").contains("busy"));
        assert!(camera_error("boom\nlast line").contains("last line"));
    }

    fn nec_frame(a: u8, na: u8, c: u8, nc: u8) -> Vec<u32> {
        let mut t = vec![9000, 4500];
        for byte in [a, na, c, nc] {
            for i in 0..8 {
                t.push(560);
                t.push(if (byte >> i) & 1 == 1 { 1690 } else { 560 });
            }
        }
        t.push(560);
        t
    }

    #[test]
    fn ir_ctl_output_parses_and_decodes_nec() {
        let t = nec_frame(0x00, 0xff, 0x1a, 0xe5);
        let text = format!(
            "{}\n# carrier 38000Hz\n",
            t.iter()
                .enumerate()
                .map(|(i, n)| format!("{}{n}", if i % 2 == 0 { '+' } else { '-' }))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let parsed = parse_ir_timings(&text);
        assert_eq!(parsed, t);
        let d = decode_ir(&parsed).unwrap();
        assert_eq!(d.code, "nec:0x001a");
        assert!(!d.repeat);
        // extended and 32-bit variants
        assert_eq!(decode_ir(&nec_frame(0x12, 0x34, 0x56, 0xa9)).unwrap().code, "necx:0x123456");
        assert_eq!(decode_ir(&nec_frame(0x12, 0x34, 0x56, 0x78)).unwrap().code, "nec32:0x12345678");
        // repeat frame
        let r = decode_ir(&[9000, 2250, 560]).unwrap();
        assert!(r.repeat);
    }

    #[test]
    fn mode2_format_and_merge() {
        let text = "pulse 9000\nspace 4500\npulse 560\ntimeout 150000\nspace 560\npulse 560\n";
        assert_eq!(parse_ir_timings(text), vec![9000, 4500, 560, 560, 560]);
        assert!(parse_ir_timings("nothing here").is_empty());
    }

    #[test]
    fn sony_decodes() {
        // sony12: command 0x15, address 0x01
        let bits: u32 = 0x15 | (0x01 << 7);
        let mut t = vec![2400, 600];
        for i in 0..12 {
            t.push(if (bits >> i) & 1 == 1 { 1200 } else { 600 });
            if i < 11 {
                t.push(600);
            }
        }
        assert_eq!(decode_ir(&t).unwrap().code, "sony12:0x10015");
    }

    #[test]
    fn ir_code_validation() {
        assert_eq!(parse_ir_code("nec:0x00FF").unwrap(), IrCode::Scan("nec:0x00ff".into()));
        assert!(parse_ir_code("nec:00ff").is_err());
        assert!(parse_ir_code("nec:0x123456789").is_err());
        assert!(parse_ir_code("NEC;rm:0x1").is_err());
        assert!(parse_ir_code("rc6_mce:0x800f040c").is_ok());
        match parse_ir_code("raw:+9000 -4500 +560 -560 +560 -1000").unwrap() {
            IrCode::Raw(t) => assert_eq!(t, vec![9000, 4500, 560, 560, 560]),
            _ => panic!(),
        }
        assert!(parse_ir_code("raw:+9000").is_err());
        assert!(parse_ir_code("raw:+9000 -4500 +300000").is_err());
        assert_eq!(raw_code(&[9000, 4500, 560]), "raw:+9000 -4500 +560");
        assert_eq!(clean_name("  TV Power ").unwrap(), "tv power");
        assert!(clean_name("").is_err());
    }

    #[test]
    fn status_toggle_disables_the_line() {
        set_status_hw(false);
        assert!(status_text().is_none());
        set_status_hw(true);
    }
}
