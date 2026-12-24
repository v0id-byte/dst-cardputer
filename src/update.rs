//! Self-update from this fork's GitHub releases and the CardputerZero store.
//!
//! Both sources are asked for their newest version; the higher semantic version
//! wins, and only if it is higher than the running one. A source that fails does
//! not hide the other.
//!
//!   * GitHub: `releases/latest` of the fork, tag `vX.Y.Z`, with `SHA256SUMS`
//!     beside `dst-cardputer_X.Y.Z_arm64.deb` and `dst-linux-<arch>`
//!     (tools/cardputer/make-release.sh builds that set).
//!   * Store (aarch64 only): the store's apt `Packages` index, China mirror
//!     first. It is a few hundred KB, against 2 MB for the web registry.
//!
//! The .deb install is updated with `apt-get` (never behind dpkg's back), other
//! installs by replacing the binary. Root comes from `sudo -n` only. Nothing is
//! installed without a matching SHA-256.
//!
//! The automatic check runs once per device boot, on a background thread, and
//! only *offers* an update; `/update` does the same on demand. No crates:
//! transfers go through `curl`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// The fork's repository (`DST_UPDATE_BASE` overrides, for tests/mirrors).
const GITHUB: &str = "https://github.com/v0id-byte/dst-cardputer";
/// Store apt roots (`DST_STORE_BASE` overrides).
const STORES: [&str; 2] = [
    "https://cardputer-zero-repo.oss-cn-shenzhen.aliyuncs.com/packages",
    "https://cardputerzero.github.io/packages",
];
const INDEX: &str = "dists/stable/main/binary-arm64/Packages";
const PACKAGE: &str = "dst-cardputer";
/// Where the .deb puts the binary (tools/cardputer/build-deb.sh).
const PACKAGE_EXE: &str = "/usr/lib/dst-cardputer/dst";

pub const USER_AGENT: &str = "dst-updater";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    GitHub,
    Store,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::GitHub => "GitHub",
            Source::Store => "AppStore",
        }
    }
}

#[derive(Clone, Debug)]
pub struct UpdateInfo {
    pub source: Source,
    pub version: String,
    /// Local file name of the download; `.deb` or a bare binary.
    pub asset: String,
    pub url: String,
    pub sha256: String,
}

/// What a check found. `answered` counts the sources that could be read.
#[derive(Default, Debug)]
pub struct Report {
    pub update: Option<UpdateInfo>,
    pub answered: usize,
    pub errors: Vec<String>,
}

#[derive(Debug)]
pub enum InstallError {
    /// Root is required and `sudo -n` is not available.
    NeedRoot,
    Other(String),
}

impl From<String> for InstallError {
    fn from(s: String) -> Self {
        InstallError::Other(s)
    }
}

/// Where to look and what is installed.
struct Env {
    current: String,
    github: String,
    stores: Vec<String>,
    packaged: bool,
    arch: &'static str,
}

fn env_base(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
}

/// The running binary's path. Linux appends " (deleted)" once it is replaced.
fn exe_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate the running binary: {e}"))?;
    Ok(match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(s) => PathBuf::from(s),
        None => exe,
    })
}

impl Env {
    fn detect() -> Env {
        let test = env_base("DST_UPDATE_BASE");
        let stores = match (env_base("DST_STORE_BASE"), &test) {
            (Some(s), _) => vec![s],
            (None, Some(t)) => vec![format!("{t}/store")],
            (None, None) => STORES.iter().map(|s| s.to_string()).collect(),
        };
        Env {
            current: env!("CARGO_PKG_VERSION").to_string(),
            github: test.unwrap_or_else(|| GITHUB.to_string()),
            stores,
            packaged: exe_path().map(|p| p == Path::new(PACKAGE_EXE)).unwrap_or(false),
            arch: std::env::consts::ARCH,
        }
    }
}

/// Release asset for a bare-binary install (None: unsupported platform).
pub fn asset_name() -> Option<&'static str> {
    binary_asset(std::env::consts::ARCH)
}

fn binary_asset(arch: &str) -> Option<&'static str> {
    match arch {
        "aarch64" => Some("dst-linux-aarch64"),
        "x86_64" => Some("dst-linux-x86_64"),
        _ => None,
    }
}

fn deb_name(version: &str) -> String {
    format!("{PACKAGE}_{version}_arm64.deb")
}

fn run_curl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("curl")
        .args(["-fsSL", "--connect-timeout", "10", "-A", USER_AGENT])
        .args(args)
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("curl failed: {}", err.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn fetch(url: &str) -> Result<String, String> {
    run_curl(&["--max-time", "30", url])
}

/// Comparable form of `1.2.3`, `v1.2`, `1.2.3-rc1` or a Debian `1.2.3-1`:
/// the three numbers, then false for a pre-release.
fn version_key(text: &str) -> Option<([u64; 3], bool)> {
    let text = text.trim();
    let text = text.strip_prefix('v').unwrap_or(text);
    let cut = text.find(['-', '+', '~']).unwrap_or(text.len());
    let (core, suffix) = text.split_at(cut);
    let mut key = [0u64; 3];
    let mut parts = core.split('.');
    for (i, slot) in key.iter_mut().enumerate() {
        match parts.next() {
            Some(p) => *slot = p.parse().ok()?,
            None if i > 0 => break,
            None => return None,
        }
    }
    if parts.next().is_some() {
        return None;
    }
    let tail = suffix.get(1..).unwrap_or("").to_ascii_lowercase();
    let pre = ["alpha", "beta", "rc", "pre", "dev"].iter().any(|p| tail.starts_with(p));
    Some((key, !pre))
}

/// True when `candidate` is a strictly higher version than `current`.
pub fn newer(candidate: &str, current: &str) -> bool {
    match (version_key(candidate), version_key(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// Short hex prefix for UI display (8 chars).
pub fn short_sha(sha: &str) -> &str {
    let end = sha
        .char_indices()
        .nth(8)
        .map(|(i, _)| i)
        .unwrap_or(sha.len());
    &sha[..end]
}

/// `SHA256SUMS` text -> map of file name -> hex digest.
pub fn parse_sha256sums(text: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(sha) = fields.next() else { continue };
        let Some(name) = fields.next() else { continue };
        let name = name.trim_start_matches('*');
        if sha.len() == 64 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
            out.insert(name.to_string(), sha.to_ascii_lowercase());
        }
    }
    out
}

fn hex_lower(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// SHA-256 of a file, computed in-process (no external sha256sum dependency).
pub fn file_sha256(path: &Path) -> Option<String> {
    let data = std::fs::read(path).ok()?;
    Some(hex_lower(&crate::dsh_login::sha256(&data)))
}

/// SHA-256 of the running binary, if readable.
pub fn current_sha256() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    file_sha256(&exe)
}

/// The fork's latest release, if it is newer. No release at all is not an error.
fn check_github(env: &Env) -> Result<Option<UpdateInfo>, String> {
    let b = &env.github;
    let landed = run_curl(&[
        "--max-time", "30", "-o", "/dev/null", "-w", "%{url_effective}",
        &format!("{b}/releases/latest"),
    ])?;
    // Without releases GitHub redirects to the release list, not to a tag.
    let Some((_, tag)) = landed.trim().rsplit_once("/releases/tag/") else {
        return Ok(None);
    };
    if !newer(tag, &env.current) {
        return Ok(None);
    }
    // `newer` parsed the core; keep odd characters out of URLs and the screen.
    if !tag.chars().all(|c| c.is_ascii_alphanumeric() || ".-_+~".contains(c)) {
        return Err(format!("bad release tag {tag}"));
    }
    let version = tag.strip_prefix('v').unwrap_or(tag).to_string();
    let asset = if env.packaged {
        deb_name(&version)
    } else {
        match binary_asset(env.arch) {
            Some(a) => a.to_string(),
            None => return Ok(None),
        }
    };
    let sums = fetch(&format!("{b}/releases/download/{tag}/SHA256SUMS"))?;
    let sha256 = parse_sha256sums(&sums)
        .remove(&asset)
        .ok_or_else(|| format!("{tag} SHA256SUMS has no {asset}"))?;
    Ok(Some(UpdateInfo {
        source: Source::GitHub,
        url: format!("{b}/releases/download/{tag}/{asset}"),
        version,
        asset,
        sha256,
    }))
}

/// Newest `dst-cardputer` entry of an apt `Packages` index:
/// (version, Filename, SHA256; the last two empty when missing).
fn parse_packages(text: &str) -> Option<(String, String, String)> {
    let mut best: Option<(String, String, String)> = None;
    for stanza in text.replace('\r', "").split("\n\n") {
        let field = |name: &str| {
            stanza
                .lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
                .map(str::trim)
                .unwrap_or("")
        };
        if field("Package") != PACKAGE || field("Architecture") != "arm64" {
            continue;
        }
        let version = field("Version");
        let higher = match &best {
            Some((b, _, _)) => newer(version, b),
            None => version_key(version).is_some(),
        };
        if higher {
            best = Some((version.into(), field("Filename").into(), field("SHA256").into()));
        }
    }
    best
}

/// The store's newest package, if it is newer. The first mirror that answers
/// is authoritative.
fn check_store(env: &Env) -> Result<Option<UpdateInfo>, String> {
    let mut last = String::new();
    for base in &env.stores {
        let text = match fetch(&format!("{base}/{INDEX}")) {
            Ok(t) => t,
            Err(e) => {
                last = e;
                continue;
            }
        };
        let Some((version, file, sha)) = parse_packages(&text) else {
            return Ok(None);
        };
        if !newer(&version, &env.current) {
            return Ok(None);
        }
        if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("store index has no SHA256 for {version}"));
        }
        if file.is_empty() || !version.chars().all(|c| c.is_ascii_alphanumeric() || ".-+~".contains(c)) {
            return Err("bad store index entry".into());
        }
        // Pages lists absolute release URLs, the mirror paths under itself.
        let url = if file.starts_with("https://") {
            file
        } else {
            format!("{base}/{file}")
        };
        return Ok(Some(UpdateInfo {
            source: Source::Store,
            asset: deb_name(&version),
            version,
            url,
            sha256: sha.to_ascii_lowercase(),
        }));
    }
    Err(last)
}

fn check_with(env: &Env) -> Report {
    let mut report = Report::default();
    let mut found = vec![(Source::GitHub, check_github(env))];
    if env.arch == "aarch64" {
        found.push((Source::Store, check_store(env)));
    }
    // A package install takes the store's build when both have the same version.
    if env.packaged {
        found.reverse();
    }
    for (source, result) in found {
        match result {
            Ok(info) => {
                report.answered += 1;
                if let Some(info) = info {
                    let best = report.update.as_ref().map(|u| u.version.as_str());
                    if best.map(|b| newer(&info.version, b)).unwrap_or(true) {
                        report.update = Some(info);
                    }
                }
            }
            Err(e) => report.errors.push(format!("{}: {e}", source.as_str())),
        }
    }
    report
}

/// Ask both sources now.
pub fn check() -> Report {
    check_with(&Env::detect())
}

/// `[]` when already root, `["sudo", "-n"]` when that works without a password.
fn root_prefix() -> Option<Vec<&'static str>> {
    let uid = Command::new("id").arg("-u").output().ok()?;
    if uid.stdout.starts_with(b"0\n") {
        return Some(Vec::new());
    }
    let ok = Command::new("sudo")
        .args(["-n", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    ok.then(|| vec!["sudo", "-n"])
}

/// Run a command (no stdin, so nothing can prompt); the error is its last line.
fn run(prefix: &[&str], args: &[&std::ffi::OsStr]) -> Result<(), String> {
    let mut all: Vec<&std::ffi::OsStr> = prefix.iter().map(|s| s.as_ref()).collect();
    all.extend_from_slice(args);
    let out = Command::new(all[0])
        .args(&all[1..])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", all[0].to_string_lossy()))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let line = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("failed");
    Err(format!("{}: {}", args[0].to_string_lossy(), line.trim()))
}

/// Download, verify and install; returns the path to restart.
pub fn install(info: &UpdateInfo, status: impl FnMut(&str)) -> Result<PathBuf, InstallError> {
    let exe = exe_path()?;
    let work = crate::config::tmp_dir().join(format!("update.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    let result = install_in(info, &exe, &work, status);
    let _ = std::fs::remove_dir_all(&work);
    result.map(|()| exe)
}

fn install_in(
    info: &UpdateInfo,
    exe: &Path,
    work: &Path,
    mut status: impl FnMut(&str),
) -> Result<(), InstallError> {
    let packaged = exe == Path::new(PACKAGE_EXE);
    // Ask for root before spending a download on it.
    let apt_root = if packaged {
        Some(root_prefix().ok_or(InstallError::NeedRoot)?)
    } else {
        None
    };
    let file = work.join(&info.asset);

    status("downloading");
    let out = file.to_str().ok_or_else(|| "bad download path".to_string())?;
    run_curl(&["--max-time", "300", "-o", out, &info.url])
        .map_err(|e| format!("download failed: {e}"))?;

    status("verifying");
    let got = file_sha256(&file).ok_or_else(|| "cannot hash the download".to_string())?;
    if !got.eq_ignore_ascii_case(&info.sha256) {
        return Err(InstallError::Other(format!(
            "checksum mismatch: expected {}, got {}",
            short_sha(&info.sha256),
            short_sha(&got)
        )));
    }

    status("installing");
    if let Some(root) = apt_root {
        // apt refuses downgrades with -y; --no-remove keeps it to this package.
        run(
            &root,
            &["apt-get".as_ref(), "install".as_ref(), "-y".as_ref(), "--no-remove".as_ref(), file.as_os_str()],
        )?;
        return Ok(());
    }
    // A bare binary install: take the program out of a store .deb if need be.
    let binary = if info.asset.ends_with(".deb") {
        let dir = work.join("deb");
        run(&[], &["dpkg-deb".as_ref(), "-x".as_ref(), file.as_os_str(), dir.as_os_str()])?;
        dir.join(PACKAGE_EXE.trim_start_matches('/'))
    } else {
        file
    };
    replace_binary(&binary, exe)
}

/// Put `new` over `exe` atomically: copy beside it, then rename.
fn replace_binary(new: &Path, exe: &Path) -> Result<(), InstallError> {
    use std::os::unix::fs::PermissionsExt;
    let mut name = exe.as_os_str().to_os_string();
    name.push(format!(".update.{}", std::process::id()));
    let tmp = PathBuf::from(name);
    std::fs::set_permissions(new, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("{}: {e}", new.display()))?;
    match std::fs::copy(new, &tmp).and_then(|_| std::fs::rename(&tmp, exe)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let root = root_prefix().ok_or(InstallError::NeedRoot)?;
            run(
                &root,
                &["install".as_ref(), "-m".as_ref(), "755".as_ref(), new.as_os_str(), tmp.as_os_str()],
            )?;
            run(&root, &["mv".as_ref(), "-f".as_ref(), tmp.as_os_str(), exe.as_os_str()])?;
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(InstallError::Other(format!("cannot replace {}: {e}", exe.display())))
        }
    }
}

/// Replace this process with the freshly installed binary (same argv).
pub fn restart_now(exe: &Path) -> ! {
    crate::stty_tty(&["sane", "min", "1", "time", "0"]);
    use std::os::unix::process::CommandExt;
    let err = Command::new(exe).args(std::env::args_os().skip(1)).exec();
    eprintln!("dst: updated, but could not restart {}: {err}", exe.display());
    std::process::exit(1);
}

/// Should self-update run in this process? Debug builds (developer checkouts)
/// do not know which release they correspond to; `DST_UPDATE_FORCE=1` enables
/// the flow for tests.
pub fn enabled() -> bool {
    if std::env::var("DST_NO_UPDATE_CHECK").map(|v| v == "1").unwrap_or(false) {
        return false;
    }
    !cfg!(debug_assertions)
        || std::env::var("DST_UPDATE_FORCE")
            .map(|v| v == "1")
            .unwrap_or(false)
}

static PENDING: Mutex<Option<UpdateInfo>> = Mutex::new(None);
/// The last automatic check reached no source; retry when the app is reopened.
static RETRY: AtomicBool = AtomicBool::new(false);

/// Identifies this boot. Without a Linux boot id, fall back to once a day.
fn boot_id() -> String {
    match std::fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        Ok(id) if !id.trim().is_empty() => id.trim().to_string(),
        _ => {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("day-{}", secs / 86_400)
        }
    }
}

fn marker() -> PathBuf {
    crate::config::home().join("update-boot")
}

fn checked(marker: &Path, boot: &str) -> bool {
    std::fs::read_to_string(marker).map(|s| s.trim() == boot).unwrap_or(false)
}

/// This boot's check is done (nothing new, or the user has seen the offer).
pub fn mark_checked() {
    let _ = std::fs::write(marker(), boot_id());
}

/// The once-per-boot background check; the TUI loop collects any offer.
pub fn spawn_check() {
    if !enabled() || checked(&marker(), &boot_id()) {
        return;
    }
    std::thread::spawn(|| {
        let report = check();
        if let Some(info) = report.update {
            if let Ok(mut slot) = PENDING.lock() {
                *slot = Some(info);
            }
        } else if report.answered > 0 {
            mark_checked();
        } else {
            RETRY.store(true, Ordering::SeqCst);
        }
    });
}

/// A terminal (re)attached: an offline first check gets another try.
pub fn reopened() {
    if RETRY.swap(false, Ordering::SeqCst) {
        spawn_check();
    }
}

/// Take the background check's offer, if one is waiting.
pub fn take_offer() -> Option<UpdateInfo> {
    PENDING.lock().ok().and_then(|mut slot| slot.take())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// HTTP mock: path -> body; a body starting `->` is a redirect; else 404.
    fn serve(routes: Vec<(&str, String)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let routes: HashMap<String, String> =
            routes.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        let me = base.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("");
                let (head, body) = match routes.get(path) {
                    Some(b) => match b.strip_prefix("->") {
                        Some(to) => (format!("302 Found\r\nLocation: {me}{to}"), String::new()),
                        None => ("200 OK".to_string(), b.clone()),
                    },
                    None => ("404 Not Found".to_string(), String::new()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        base
    }

    const SHA: &str = "aa9540cea10bca8f58d94103970b039a3b91e87778dc73d97bf7a77752314338";

    fn github(version: &str) -> String {
        let sums = format!("{SHA}  {}\n{SHA}  dst-linux-aarch64\n", deb_name(version));
        let tag_path: &'static str = Box::leak(format!("/releases/tag/v{version}").into_boxed_str());
        let sums_path: &'static str =
            Box::leak(format!("/releases/download/v{version}/SHA256SUMS").into_boxed_str());
        serve(vec![
            ("/releases/latest", format!("->{tag_path}")),
            (tag_path, "page".into()),
            (sums_path, sums),
        ])
    }

    fn index(version: &str, sha: &str) -> String {
        format!(
            "Package: other\nVersion: 9.0\nArchitecture: arm64\n\n\
             Package: dst-cardputer\nVersion: {version}\nArchitecture: arm64\n\
             Filename: pool/main/dst-cardputer/x.deb\nSHA256: {sha}\nDescription: x\n more\n"
        )
    }

    fn store(version: &str) -> String {
        serve(vec![("/dists/stable/main/binary-arm64/Packages", index(version, SHA))])
    }

    fn env(github: &str, store: &str, packaged: bool) -> Env {
        Env {
            current: "0.3.0".into(),
            github: github.into(),
            stores: vec![store.into()],
            packaged,
            arch: "aarch64",
        }
    }

    const DOWN: &str = "http://127.0.0.1:9";

    #[test]
    fn versions_compare_semantically() {
        for (a, b) in [("0.3.1", "0.3.0"), ("v0.10.0", "0.9.9"), ("1.0", "0.9"), ("0.4.0", "0.4.0-rc1")] {
            assert!(newer(a, b), "{a} > {b}");
            assert!(!newer(b, a), "{b} < {a}");
        }
        for (a, b) in [("0.3.0", "0.3.0"), ("0.3.0-1", "0.3.0"), ("0.3.0~rc1", "0.3.0"), ("nightly", "0.3.0"), ("", "0.3.0")] {
            assert!(!newer(a, b), "{a} is not newer than {b}");
        }
    }

    #[test]
    fn the_higher_version_of_the_two_sources_wins() {
        let r = check_with(&env(&github("0.5.0"), &store("0.4.0"), false));
        let u = r.update.unwrap();
        assert_eq!((u.source, u.version.as_str(), u.asset.as_str()), (Source::GitHub, "0.5.0", "dst-linux-aarch64"));
        assert_eq!(r.answered, 2);

        let s = store("0.6.0");
        let u = check_with(&env(&github("0.5.0"), &s, true)).update.unwrap();
        assert_eq!((u.source, u.version.as_str()), (Source::Store, "0.6.0"));
        assert_eq!(u.url, format!("{s}/pool/main/dst-cardputer/x.deb"));
        assert_eq!(u.asset, "dst-cardputer_0.6.0_arm64.deb");

        // Same version: a package takes the store's, and GitHub offers the deb.
        let u = check_with(&env(&github("0.4.0"), &store("0.4.0"), true)).update.unwrap();
        assert_eq!(u.source, Source::Store);
        let u = check_with(&env(&github("0.4.0"), DOWN, true)).update.unwrap();
        assert_eq!(u.asset, "dst-cardputer_0.4.0_arm64.deb");
    }

    #[test]
    fn nothing_newer_and_no_release_are_not_updates() {
        let empty = serve(vec![("/releases/latest", "->/releases".into()), ("/releases", "page".into())]);
        for version in ["0.3.0", "0.2.9"] {
            let r = check_with(&env(&empty, &store(version), false));
            assert!(r.update.is_none() && r.errors.is_empty(), "{r:?}");
            assert_eq!(r.answered, 2);
        }
        assert!(check_with(&env(&github("0.2.0"), DOWN, false)).update.is_none());
    }

    #[test]
    fn a_failing_source_does_not_hide_the_other() {
        let r = check_with(&env(DOWN, &store("0.4.0"), false));
        assert_eq!(r.update.unwrap().source, Source::Store);
        assert_eq!((r.answered, r.errors.len()), (1, 1));
        let r = check_with(&env(DOWN, DOWN, false));
        assert_eq!((r.answered, r.errors.len()), (0, 2));
        // The second mirror is used when the first is down.
        let mut e = env(DOWN, DOWN, false);
        e.stores.push(store("0.4.0"));
        assert!(check_with(&e).update.is_some());
    }

    #[test]
    fn a_release_without_a_checksum_is_refused() {
        let nosum = serve(vec![
            ("/releases/latest", "->/releases/tag/v0.4.0".into()),
            ("/releases/tag/v0.4.0", "page".into()),
        ]);
        let bad = serve(vec![("/dists/stable/main/binary-arm64/Packages", index("0.4.0", ""))]);
        let r = check_with(&env(&nosum, &bad, false));
        assert!(r.update.is_none(), "{r:?}");
        assert_eq!(r.errors.len(), 2);
    }

    #[test]
    fn a_bad_download_is_never_installed() {
        let dir = std::env::temp_dir().join(format!("dst-upd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("dst");
        std::fs::write(&exe, "old").unwrap();
        let base = serve(vec![("/bin", "new".into())]);
        let mut info = UpdateInfo {
            source: Source::GitHub,
            version: "0.4.0".into(),
            asset: "dst-linux-aarch64".into(),
            url: format!("{base}/bin"),
            sha256: "0".repeat(64),
        };
        let err = install_in(&info, &exe, &dir, |_| {}).unwrap_err();
        assert!(format!("{err:?}").contains("checksum mismatch"));
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "old");

        info.sha256 = hex_lower(&crate::dsh_login::sha256(b"new"));
        install_in(&info, &exe, &dir, |_| {}).unwrap();
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_boot_marker_matches_only_this_boot() {
        let p = std::env::temp_dir().join(format!("dst-boot-{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        assert!(!checked(&p, "a"));
        std::fs::write(&p, "a\n").unwrap();
        assert!(checked(&p, "a"));
        assert!(!checked(&p, "b"));
        let _ = std::fs::remove_file(&p);
        assert!(!boot_id().is_empty());
    }

    #[test]
    fn file_sha256_matches_standard_vector() {
        let p = std::env::temp_dir().join(format!("dst-sha256-test-{}.bin", std::process::id()));
        std::fs::write(&p, b"abc").unwrap();
        let got = file_sha256(&p);
        let _ = std::fs::remove_file(&p);
        assert_eq!(
            got.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }

    #[test]
    fn sha256sums_parse_the_github_layout() {
        let sums = "b10fcf7d281a5e3611a70f47e6d8a2d372214190ca29aefa47eb0dcd982ba90c  dst-linux-aarch64\n\
                    e8798c0b26e01b8be5b56409f20a27096fb39d5b9a6be614cc81234f6d962d94 *dst-linux-x86_64\n\
                    garbage line\n";
        let map = parse_sha256sums(sums);
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get("dst-linux-aarch64").map(|s| s.as_str()),
            Some("b10fcf7d281a5e3611a70f47e6d8a2d372214190ca29aefa47eb0dcd982ba90c")
        );
        assert!(map.contains_key("dst-linux-x86_64"));
    }

    #[test]
    fn asset_names_cover_the_published_platforms() {
        if std::env::consts::ARCH == "aarch64" {
            assert_eq!(asset_name(), Some("dst-linux-aarch64"));
        } else if std::env::consts::ARCH == "x86_64" {
            assert_eq!(asset_name(), Some("dst-linux-x86_64"));
        }
    }
}
