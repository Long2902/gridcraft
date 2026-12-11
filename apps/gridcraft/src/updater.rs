//! Native auto-updater backed by GitHub Releases (`Long2902/gridcraft`).
//!
//! Zero external HTTP/TLS/crypto crates: HTTPS uses the OS-native `curl` (and PowerShell fallback
//! on Windows) and SHA-256 verification uses a pure safe-Rust FIPS 180-4 implementation.

use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use gridcraft_ui_egui::updater::{InstallKind, UpdateEvent, UpdateInfo, UpdaterService};
use serde_json::Value as Json;

pub const DEFAULT_RELEASE_API_URL: &str = "https://api.github.com/repos/Long2902/gridcraft/releases/latest";
pub const UPDATE_URL_ENV: &str = "DUYLONG_UPDATE_URL";
pub const DISABLE_AUTO_UPDATE_ENV: &str = "DUYLONG_DISABLE_AUTO_UPDATE";

const ALLOWED_GITHUB_HOSTS: [&str; 6] = [
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
    "raw.githubusercontent.com",
];

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Constructs the desktop [`UpdaterService`] injected into `gridcraft-ui-egui`.
pub fn service() -> UpdaterService {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let check_ver = current.clone();
    UpdaterService {
        current_version: current,
        check: Box::new(move |ctx| spawn_check(check_ver.clone(), ctx)),
        download: Box::new(spawn_download),
        install: Box::new(|info, path| install_update(info, Path::new(path))),
    }
}

fn endpoint_and_custom() -> (String, bool) {
    match std::env::var(UPDATE_URL_ENV) {
        Ok(u) if !u.trim().is_empty() => (u.trim().to_string(), true),
        _ => (DEFAULT_RELEASE_API_URL.to_string(), false),
    }
}

// ================================================================ SemVer

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreId {
    Num(u64),
    Str(String),
}

impl Ord for PreId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PreId::Num(a), PreId::Num(b)) => a.cmp(b),
            (PreId::Num(_), PreId::Str(_)) => Ordering::Less,
            (PreId::Str(_), PreId::Num(_)) => Ordering::Greater,
            (PreId::Str(a), PreId::Str(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreId>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        let s = s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s);
        let (no_build, _) = match s.split_once('+') {
            Some((a, b)) => (a, Some(b)),
            None => (s, None),
        };
        let (core, pre_str) = match no_build.split_once('-') {
            Some((a, b)) => (a, Some(b)),
            None => (no_build, None),
        };
        let mut nums = core.split('.');
        let major = nums.next()?.parse::<u64>().ok()?;
        let minor = nums.next()?.parse::<u64>().ok()?;
        let patch = nums.next().unwrap_or("0").parse::<u64>().ok()?;
        if nums.next().is_some() {
            return None;
        }
        let mut pre = Vec::new();
        if let Some(ps) = pre_str {
            if ps.is_empty() {
                return None;
            }
            for part in ps.split('.') {
                if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return None;
                }
                if part.bytes().all(|b| b.is_ascii_digit()) {
                    pre.push(PreId::Num(part.parse::<u64>().ok()?));
                } else {
                    pre.push(PreId::Str(part.to_string()));
                }
            }
        }
        Some(SemVer { major, minor, patch, pre })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major.cmp(&other.major).then(self.minor.cmp(&other.minor)).then(self.patch.cmp(&other.patch)).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(other.pre.iter()) {
                        let o = a.cmp(b);
                        if o != Ordering::Equal {
                            return o;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            }
        })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub fn is_newer(current: &str, candidate: &str) -> bool {
    match (SemVer::parse(current), SemVer::parse(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

// ================================================================ FIPS 180-4 SHA-256

const SHA256_H0: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
    0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
    0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Streaming pure safe-Rust FIPS 180-4 SHA-256 hasher.
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    pub fn new() -> Self {
        Self { state: SHA256_H0, buf: [0u8; 64], buf_len: 0, total_bytes: 0 }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            if let (Some(dst), Some(src)) = (self.buf.get_mut(self.buf_len..self.buf_len + take), data.get(..take)) {
                dst.copy_from_slice(src);
            }
            self.buf_len += take;
            data = data.get(take..).unwrap_or(&[]);
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            if let Some(src) = data.get(..64) {
                block.copy_from_slice(src);
            }
            self.compress(&block);
            data = data.get(64..).unwrap_or(&[]);
        }
        if !data.is_empty() {
            if let Some(dst) = self.buf.get_mut(..data.len()) {
                dst.copy_from_slice(data);
            }
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        let (chunks, _) = block.as_chunks::<4>();
        for (slot, bytes) in w[..16].iter_mut().zip(chunks) {
            *slot = u32::from_be_bytes(*bytes);
        }
        for i in 16..64 {
            let w15 = w[i - 15];
            let w2 = w[i - 2];
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA256_K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let add = [a, b, c, d, e, f, g, h];
        for (st, delta) in self.state.iter_mut().zip(add) {
            *st = st.wrapping_add(delta);
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let total_bits = (self.total_bytes as u128) * 8;
        let bit_len = (total_bits as u64).to_be_bytes();
        let mut pad = [0u8; 64];
        pad[0] = 0x80;
        let rem = self.buf_len;
        let pad_len = if rem < 56 { 56 - rem } else { 120 - rem };
        if pad_len <= 64 {
            self.update(pad.get(..pad_len).unwrap_or(&[]));
        } else {
            self.update(&pad);
            let rest = [0u8; 64];
            self.update(rest.get(..pad_len - 64).unwrap_or(&[]));
        }
        self.update(&bit_len);
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            let b = word.to_be_bytes();
            let o = i * 4;
            if let Some(dst) = out.get_mut(o..o + 4) {
                dst.copy_from_slice(&b);
            }
        }
        out
    }

    pub fn finalize_hex(self) -> String {
        let digest = self.finalize();
        let mut s = String::with_capacity(64);
        for b in digest {
            let _ = std::fmt::Write::write_fmt(&mut s, format_args!("{b:02x}"));
        }
        s
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("cannot read downloaded file: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("cannot hash downloaded file: {e}"))?;
        if n == 0 {
            break;
        }
        if let Some(chunk) = buf.get(..n) {
            hasher.update(chunk);
        }
    }
    Ok(hasher.finalize_hex())
}

/// Parses `SHA256SUMS.txt` (`<hex>  <filename>` or `<hex> *<filename>`) for `asset_name`.
pub fn parse_sha256sums(content: &str, asset_name: &str) -> Option<String> {
    let want = asset_name.trim();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let Some(hash) = parts.next().map(str::trim) else {
            continue;
        };
        let Some(rest) = parts.next().map(str::trim) else {
            continue;
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let fname = rest.trim_start_matches('*').trim_start_matches("./");
        let base = fname.rsplit(['/', '\\']).next().unwrap_or(fname);
        if fname.eq_ignore_ascii_case(want) || base.eq_ignore_ascii_case(want) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

// ================================================================ URL security

/// Validates an update URL: strict HTTPS + GitHub host allowlist in production; allows custom
/// `https://` or loopback `http://127.0.0.1|localhost|[::1]` when `allow_custom` (`DUYLONG_UPDATE_URL`) is true.
pub fn validate_url(url: &str, allow_custom: bool) -> Result<(), String> {
    let u = url.trim();
    if u.is_empty() || u.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("invalid update URL".into());
    }
    let (https, rest) = if let Some(r) = u.strip_prefix("https://") {
        (true, r)
    } else if allow_custom && let Some(r) = u.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("refused insecure update URL: {u}"));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("refused malformed update URL authority: {u}"));
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err(format!("refused malformed IPv6 authority: {u}"));
        };
        let port = if tail.is_empty() {
            None
        } else if let Some(p) = tail.strip_prefix(':') {
            Some(p)
        } else {
            return Err(format!("refused malformed IPv6 authority: {u}"));
        };
        (format!("[{ipv6}]"), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (authority.to_string(), None),
        }
    };
    if let Some(p) = port
        && (p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(format!("refused invalid port in update URL: {u}"));
    }
    let host_lc = host.to_ascii_lowercase();
    if !https {
        // Plain HTTP is only allowed on loopback for offline tests when DUYLONG_UPDATE_URL is set.
        if matches!(host_lc.as_str(), "127.0.0.1" | "localhost" | "[::1]") {
            return Ok(());
        }
        return Err(format!("refused non-loopback HTTP URL: {u}"));
    }
    if allow_custom {
        if host_lc.is_empty() {
            return Err(format!("refused empty host in update URL: {u}"));
        }
        return Ok(());
    }
    if port.is_some_and(|p| p != "443") {
        return Err(format!("refused non-443 port for GitHub update URL: {u}"));
    }
    if ALLOWED_GITHUB_HOSTS.contains(&host_lc.as_str()) { Ok(()) } else { Err(format!("refused untrusted update host: {host_lc}")) }
}

fn sanitize_asset_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(|c| c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err(format!("invalid release asset filename: {name:?}"));
    }
    Ok(trimmed.to_string())
}

// ================================================================ platform & asset selection

pub fn detect_install_kind() -> InstallKind {
    if cfg!(target_os = "windows") {
        let exe = std::env::current_exe().ok();
        let in_program_files = exe.as_ref().is_some_and(|p| {
            let exe_lc = p.to_string_lossy().to_ascii_lowercase();
            let exe_path = Path::new(&exe_lc);
            let under_env = |var: &str| {
                std::env::var(var).ok().filter(|v| !v.is_empty()).is_some_and(|v| exe_path.starts_with(Path::new(&v.to_ascii_lowercase())))
            };
            under_env("PROGRAMFILES")
                || under_env("PROGRAMFILES(X86)")
                || exe_path.components().any(|c| {
                    let s = c.as_os_str().to_string_lossy();
                    s.eq_ignore_ascii_case("program files") || s.eq_ignore_ascii_case("program files (x86)")
                })
        });
        if in_program_files { InstallKind::WindowsMsi } else { InstallKind::WindowsPortable }
    } else if cfg!(target_os = "macos") {
        InstallKind::MacosDmg
    } else if cfg!(target_os = "linux") {
        if std::env::var_os("APPIMAGE").is_some() { InstallKind::LinuxAppImage } else { InstallKind::Manual }
    } else {
        InstallKind::Manual
    }
}

fn arch_matches(name_lc: &str, arch: &str) -> bool {
    match arch {
        "x86_64" => name_lc.contains("x64") || name_lc.contains("x86_64") || name_lc.contains("amd64"),
        "aarch64" => name_lc.contains("arm64") || name_lc.contains("aarch64"),
        "x86" => name_lc.contains("x86") && !name_lc.contains("x86_64") || name_lc.contains("i686"),
        _ => true,
    }
}

#[derive(Clone, Debug)]
struct ReleaseAsset {
    name: String,
    url: String,
    size: Option<u64>,
}

/// Parses a GitHub Releases API JSON response into `Ok(Some(UpdateInfo))` when a newer non-draft
/// version is available, or `Ok(None)` when already up to date (or draft).
pub fn parse_release(
    body: &str,
    current_version: &str,
    target_os: &str,
    target_arch: &str,
    preferred: InstallKind,
    allow_custom: bool,
) -> Result<Option<UpdateInfo>, String> {
    let doc: Json = serde_json::from_str(body).map_err(|e| format!("invalid release metadata JSON: {e}"))?;
    if doc.get("draft").and_then(Json::as_bool) == Some(true) {
        return Ok(None);
    }
    let tag =
        doc.get("tag_name").and_then(Json::as_str).or_else(|| doc.get("name").and_then(Json::as_str)).ok_or("release metadata missing tag_name")?;
    if SemVer::parse(tag).is_none() {
        return Err(format!("unparseable release version: {tag}"));
    }
    let latest_clean = tag.trim().strip_prefix('v').or_else(|| tag.trim().strip_prefix('V')).unwrap_or(tag.trim()).to_string();
    if !is_newer(current_version, &latest_clean) {
        return Ok(None);
    }
    let release_url = doc.get("html_url").and_then(Json::as_str).unwrap_or("https://github.com/Long2902/gridcraft/releases").to_string();
    validate_url(&release_url, allow_custom)?;
    let release_notes = doc.get("body").and_then(Json::as_str).unwrap_or("").to_string();

    let assets: Vec<ReleaseAsset> = doc
        .get("assets")
        .and_then(Json::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    let name = a.get("name")?.as_str()?.to_string();
                    let url = a.get("browser_download_url")?.as_str()?.to_string();
                    let size = a.get("size").and_then(Json::as_u64);
                    Some(ReleaseAsset { name, url, size })
                })
                .collect()
        })
        .unwrap_or_default();

    let checksums_url = assets
        .iter()
        .find(|a| {
            let n = a.name.to_ascii_lowercase();
            n == "sha256sums.txt" || n == "checksums.txt"
        })
        .map(|a| a.url.clone());
    if let Some(cs) = &checksums_url {
        validate_url(cs, allow_custom)?;
    }

    let pick = select_asset(&assets, target_os, target_arch, preferred);
    let (asset_name, asset_url, asset_size, install_kind) = match pick {
        Some((asset, kind)) => {
            validate_url(&asset.url, allow_custom)?;
            (Some(asset.name), Some(asset.url), asset.size, kind)
        }
        None => (None, None, None, InstallKind::Manual),
    };

    Ok(Some(UpdateInfo {
        current_version: current_version.to_string(),
        latest_version: latest_clean,
        release_url,
        release_notes,
        asset_name,
        asset_url,
        checksums_url,
        expected_sha256: None,
        asset_size,
        install_kind,
    }))
}

fn select_asset(assets: &[ReleaseAsset], target_os: &str, target_arch: &str, preferred: InstallKind) -> Option<(ReleaseAsset, InstallKind)> {
    let find_matching = |pred: &dyn Fn(&str) -> bool| -> Option<ReleaseAsset> {
        assets
            .iter()
            .find(|a| {
                let n = a.name.to_ascii_lowercase();
                pred(&n) && arch_matches(&n, target_arch)
            })
            .cloned()
    };
    match target_os {
        "windows" => {
            let msi = || find_matching(&|n| n.ends_with(".msi"));
            let portable = || find_matching(&|n| n.ends_with(".zip") && n.contains("windows"));
            match preferred {
                InstallKind::WindowsMsi => {
                    msi().map(|a| (a, InstallKind::WindowsMsi)).or_else(|| portable().map(|a| (a, InstallKind::WindowsPortable)))
                }
                _ => portable().map(|a| (a, InstallKind::WindowsPortable)).or_else(|| msi().map(|a| (a, InstallKind::WindowsMsi))),
            }
        }
        "macos" => find_matching(&|n| n.ends_with(".dmg"))
            .or_else(|| {
                assets.iter().find(|a| a.name.to_ascii_lowercase().ends_with(".dmg") && a.name.to_ascii_lowercase().contains("universal")).cloned()
            })
            .map(|a| (a, InstallKind::MacosDmg)),
        "linux" => find_matching(&|n| n.ends_with(".appimage")).map(|a| {
            let kind = if preferred == InstallKind::LinuxAppImage { InstallKind::LinuxAppImage } else { InstallKind::Manual };
            (a, kind)
        }),
        _ => None,
    }
}

// ================================================================ OS-native HTTPS transport

fn user_agent() -> String {
    format!("DuyLongExcel/{}", env!("CARGO_PKG_VERSION"))
}

fn apply_hidden_window(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

fn curl_program() -> &'static str {
    if cfg!(target_os = "windows") {
        "curl.exe"
    } else if cfg!(target_os = "macos") {
        "/usr/bin/curl"
    } else {
        "curl"
    }
}

fn proto_args(url: &str, allow_custom: bool) -> (&'static str, &'static str) {
    if allow_custom && url.trim().starts_with("http://") { ("=http,https", "=http,https") } else { ("=https", "=https") }
}

pub fn fetch_text(url: &str, accept_json: bool, allow_custom: bool) -> Result<String, String> {
    validate_url(url, allow_custom)?;
    let (proto, proto_redir) = proto_args(url, allow_custom);
    let mut cmd = Command::new(curl_program());
    apply_hidden_window(&mut cmd);
    cmd.args([
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--connect-timeout",
        "15",
        "--max-time",
        "20",
        "--proto",
        proto,
        "--proto-redir",
        proto_redir,
        "-A",
        &user_agent(),
    ]);
    if accept_json {
        cmd.args(["-H", "Accept: application/vnd.github+json"]);
    }
    cmd.args(["--", url]);
    match cmd.output() {
        Ok(out) if out.status.success() => String::from_utf8(out.stdout).map_err(|e| format!("response is not UTF-8: {e}")),
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            #[cfg(target_os = "windows")]
            {
                if let Ok(text) = fetch_text_powershell(url, accept_json, allow_custom) {
                    return Ok(text);
                }
            }
            Err(if err.is_empty() { format!("HTTP request failed ({})", out.status) } else { err })
        }
        Err(e) => {
            #[cfg(target_os = "windows")]
            {
                if let Ok(text) = fetch_text_powershell(url, accept_json, allow_custom) {
                    return Ok(text);
                }
            }
            Err(format!("cannot start {}: {e}", curl_program()))
        }
    }
}

/// Streams a URL to `out_path` via .NET `HttpWebRequest` inside a hidden PowerShell process,
/// enforcing per-hop redirect validation (no HTTPS→HTTP downgrade, strict GitHub host allowlist
/// in production) and writing raw bytes without console codepage or PowerShell 5.1 `.Content` issues.
#[cfg(target_os = "windows")]
fn powershell_http_download(url: &str, out_path: &Path, accept_json: bool, timeout_ms: u32, allow_custom: bool) -> Result<(), String> {
    validate_url(url, allow_custom)?;
    if let Some(parent) = out_path.parent() {
        create_private_dir(parent)?;
    }
    let _ = fs::remove_file(out_path);
    let script = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
$allowed = @(
  'api.github.com',
  'github.com',
  'objects.githubusercontent.com',
  'release-assets.githubusercontent.com',
  'github-releases.githubusercontent.com',
  'raw.githubusercontent.com'
)
$allowCustom = ($env:DUYLONG_ALLOW_CUSTOM -eq '1')
$uri = [Uri]$env:DUYLONG_DL_URL
$startedHttps = ($uri.Scheme -eq 'https')
$timeoutMs = [int]$env:DUYLONG_DL_TIMEOUT_MS
$resp = $null
try {
  for ($hop = 0; $hop -le 10; $hop++) {
    $req = [System.Net.HttpWebRequest]::Create($uri)
    $req.Method = 'GET'
    $req.AllowAutoRedirect = $false
    $req.UserAgent = $env:DUYLONG_DL_UA
    $req.Accept = $env:DUYLONG_DL_ACCEPT
    $req.Timeout = $timeoutMs
    $req.ReadWriteTimeout = $timeoutMs
    try {
      $resp = [System.Net.HttpWebResponse]$req.GetResponse()
    } catch [System.Net.WebException] {
      if ($_.Exception.Response -is [System.Net.HttpWebResponse]) {
        $resp = [System.Net.HttpWebResponse]$_.Exception.Response
      } else {
        throw
      }
    }
    $code = [int]$resp.StatusCode
    if ($code -in @(301, 302, 303, 307, 308)) {
      $loc = $resp.Headers['Location']
      $resp.Dispose()
      $resp = $null
      if ([string]::IsNullOrWhiteSpace($loc)) { throw "redirect without Location header" }
      $next = [Uri]::new($uri, $loc)
      if ($startedHttps -and $next.Scheme -ne 'https') {
        throw "refused HTTPS-to-HTTP redirect downgrade to $next"
      }
      if (-not $allowCustom) {
        if ($next.Scheme -ne 'https' -or $next.Port -ne 443 -or ($allowed -notcontains $next.Host.ToLowerInvariant())) {
          throw "refused redirect to untrusted host $($next.Host)"
        }
      } elseif ($next.Scheme -eq 'http') {
        $h = $next.Host.ToLowerInvariant()
        if ($h -notin @('127.0.0.1', 'localhost', '::1', '[::1]')) {
          throw "refused redirect to non-loopback HTTP host $h"
        }
      } elseif ($next.Scheme -ne 'https') {
        throw "refused unsupported redirect scheme $($next.Scheme)"
      }
      $uri = $next
      continue
    }
    if ($code -lt 200 -or $code -ge 300) {
      throw "HTTP request failed with status $code"
    }
    $inStream = $resp.GetResponseStream()
    $outStream = [System.IO.File]::Create($env:DUYLONG_DL_OUT)
    try {
      $inStream.CopyTo($outStream)
    } finally {
      $outStream.Dispose()
      $inStream.Dispose()
    }
    exit 0
  }
  throw "too many HTTP redirects"
} finally {
  if ($null -ne $resp) { $resp.Dispose() }
}
"#;
    let mut cmd = Command::new("powershell.exe");
    apply_hidden_window(&mut cmd);
    cmd.env("DUYLONG_DL_URL", url)
        .env("DUYLONG_DL_OUT", out_path)
        .env("DUYLONG_DL_UA", user_agent())
        .env("DUYLONG_DL_ACCEPT", if accept_json { "application/vnd.github+json" } else { "*/*" })
        .env("DUYLONG_DL_TIMEOUT_MS", timeout_ms.to_string())
        .env("DUYLONG_ALLOW_CUSTOM", if allow_custom { "1" } else { "0" })
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script]);
    let out = cmd.output().map_err(|e| format!("powershell fallback failed: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let _ = fs::remove_file(out_path);
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

#[cfg(target_os = "windows")]
fn fetch_text_powershell(url: &str, accept_json: bool, allow_custom: bool) -> Result<String, String> {
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let dir = update_cache_dir();
    create_private_dir(&dir)?;
    let tmp = dir.join(format!("fetch-{}-{seq}.tmp", std::process::id()));
    let res = powershell_http_download(url, &tmp, accept_json, 20_000, allow_custom)
        .and_then(|()| fs::read(&tmp).map_err(|e| format!("cannot read fetched response: {e}")))
        .and_then(|bytes| String::from_utf8(bytes).map_err(|e| format!("response is not UTF-8: {e}")));
    let _ = fs::remove_file(&tmp);
    res
}

fn download_to_part(
    url: &str,
    part_path: &Path,
    total_hint: Option<u64>,
    allow_custom: bool,
    on_progress: &dyn Fn(u64, Option<u64>),
) -> Result<(), String> {
    validate_url(url, allow_custom)?;
    let _ = fs::remove_file(part_path);
    let (proto, proto_redir) = proto_args(url, allow_custom);
    let mut cmd = Command::new(curl_program());
    apply_hidden_window(&mut cmd);
    cmd.args([
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--connect-timeout",
        "15",
        "--max-time",
        "600",
        "--proto",
        proto,
        "--proto-redir",
        proto_redir,
        "-A",
        &user_agent(),
        "-o",
    ])
    .arg(part_path)
    .args(["--", url])
    .stdout(Stdio::null())
    .stderr(Stdio::piped());

    match cmd.spawn() {
        Ok(mut child) => {
            let mut last_bytes = 0u64;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let mut stderr_buf = String::new();
                        if let Some(mut se) = child.stderr.take() {
                            let _ = se.read_to_string(&mut stderr_buf);
                        }
                        if status.success() {
                            let final_len = fs::metadata(part_path).map(|m| m.len()).unwrap_or(last_bytes);
                            on_progress(final_len, total_hint.or(Some(final_len)));
                            return Ok(());
                        }
                        let _ = fs::remove_file(part_path);
                        #[cfg(target_os = "windows")]
                        {
                            if download_to_part_powershell(url, part_path, allow_custom).is_ok() {
                                let final_len = fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);
                                on_progress(final_len, total_hint.or(Some(final_len)));
                                return Ok(());
                            }
                        }
                        let msg = stderr_buf.trim().to_string();
                        return Err(if msg.is_empty() { format!("download failed ({status})") } else { msg });
                    }
                    Ok(None) => {
                        let bytes = fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);
                        if bytes != last_bytes {
                            last_bytes = bytes;
                            on_progress(bytes, total_hint);
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    Err(e) => {
                        let _ = child.kill();
                        let _ = fs::remove_file(part_path);
                        return Err(format!("download wait failed: {e}"));
                    }
                }
            }
        }
        Err(e) => {
            #[cfg(target_os = "windows")]
            {
                if let Ok(()) = download_to_part_powershell(url, part_path, allow_custom) {
                    let final_len = fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);
                    on_progress(final_len, total_hint.or(Some(final_len)));
                    return Ok(());
                }
            }
            Err(format!("cannot start {}: {e}", curl_program()))
        }
    }
}

#[cfg(target_os = "windows")]
fn download_to_part_powershell(url: &str, part_path: &Path, allow_custom: bool) -> Result<(), String> {
    powershell_http_download(url, part_path, false, 600_000, allow_custom)
}

// ================================================================ check & download pipelines

pub fn check_latest_from(
    endpoint: &str,
    current_version: &str,
    allow_custom: bool,
    target_os: &str,
    target_arch: &str,
    preferred: InstallKind,
) -> Result<Option<UpdateInfo>, String> {
    let body = fetch_text(endpoint, true, allow_custom)?;
    parse_release(&body, current_version, target_os, target_arch, preferred, allow_custom)
}

/// Creates `dir` (and any missing parents) with user-only `0o700` permissions on Unix.
fn create_private_dir(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("cannot create update directory: {e}"))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| format!("cannot secure update directory permissions: {e}"))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create update directory: {e}"))
    }
}

/// Downloads the release asset and strictly verifies its SHA-256 digest against `SHA256SUMS.txt`.
/// Refuses unverified updates when `checksums_url` is absent, and deletes the temporary `.part.<pid>`
/// file on any error or mismatch. Returns `(final_path, verified_sha256_hex)`.
pub fn download_and_verify(
    info: &UpdateInfo,
    dest_dir: &Path,
    allow_custom: bool,
    on_progress: &dyn Fn(u64, Option<u64>),
) -> Result<(PathBuf, String), String> {
    let asset_url = info.asset_url.as_deref().ok_or("no downloadable asset for this platform")?;
    let asset_name = info.asset_name.as_deref().ok_or("missing release asset name")?;
    let safe_name = sanitize_asset_name(asset_name)?;
    let cs_url = info.checksums_url.as_deref().ok_or("release is missing SHA256SUMS.txt; refusing unverified update")?;
    validate_url(asset_url, allow_custom)?;
    validate_url(cs_url, allow_custom)?;

    create_private_dir(dest_dir)?;
    let part_path = dest_dir.join(format!("{safe_name}.part.{}", std::process::id()));
    let final_path = dest_dir.join(&safe_name);

    download_to_part(asset_url, &part_path, info.asset_size, allow_custom, on_progress)?;

    let sums = match fetch_text(cs_url, false, allow_custom) {
        Ok(s) => s,
        Err(e) => {
            let _ = fs::remove_file(&part_path);
            return Err(format!("failed to download checksums: {e}"));
        }
    };
    let Some(expected) = parse_sha256sums(&sums, &safe_name) else {
        let _ = fs::remove_file(&part_path);
        return Err(format!("checksum entry for {safe_name} not found in SHA256SUMS.txt"));
    };
    let actual = match sha256_file(&part_path) {
        Ok(h) => h,
        Err(e) => {
            let _ = fs::remove_file(&part_path);
            return Err(e);
        }
    };
    if actual != expected {
        let _ = fs::remove_file(&part_path);
        return Err(format!("SHA-256 checksum mismatch for {safe_name} (expected {expected}, got {actual})"));
    }

    let _ = fs::remove_file(&final_path);
    fs::rename(&part_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        format!("cannot finalize downloaded update: {e}")
    })?;
    Ok((final_path, expected))
}

fn update_cache_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local).join("DuyLong Excel").join("updates");
        }
        std::env::temp_dir().join("duylong-excel-updates")
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join("Library").join("Caches").join("GridCraft").join("updates");
        }
        std::env::temp_dir().join("duylong-excel-updates")
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("gridcraft").join("updates");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".cache").join("gridcraft").join("updates");
        }
        std::env::temp_dir().join("duylong-excel-updates")
    }
}

fn spawn_check(current_version: String, ctx: egui::Context) -> Receiver<UpdateEvent> {
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new().name("duylong-update-check".into()).spawn(move || {
        let (endpoint, allow_custom) = endpoint_and_custom();
        let preferred = detect_install_kind();
        let ev = match check_latest_from(&endpoint, &current_version, allow_custom, std::env::consts::OS, std::env::consts::ARCH, preferred) {
            Ok(Some(info)) => UpdateEvent::Available(info),
            Ok(None) => UpdateEvent::UpToDate { current_version },
            Err(e) => {
                log::warn!("auto-updater check failed: {e}");
                UpdateEvent::Error(e)
            }
        };
        let _ = tx.send(ev);
        ctx.request_repaint();
    });
    rx
}

fn spawn_download(mut info: UpdateInfo, ctx: egui::Context) -> Receiver<UpdateEvent> {
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new().name("duylong-update-download".into()).spawn(move || {
        let (_, allow_custom) = endpoint_and_custom();
        let dir = update_cache_dir();
        let tx_prog = tx.clone();
        let ctx_prog = ctx.clone();
        let progress = move |downloaded: u64, total: Option<u64>| {
            let _ = tx_prog.send(UpdateEvent::DownloadProgress { downloaded, total });
            ctx_prog.request_repaint();
        };
        let ev = match download_and_verify(&info, &dir, allow_custom, &progress) {
            Ok((path, sha)) => {
                info.expected_sha256 = Some(sha);
                UpdateEvent::ReadyToInstall { info, file_path: path.to_string_lossy().into_owned() }
            }
            Err(e) => {
                log::warn!("auto-updater download failed: {e}");
                UpdateEvent::Error(e)
            }
        };
        let _ = tx.send(ev);
        ctx.request_repaint();
    });
    rx
}

// ================================================================ self-update execution

pub fn install_update(info: &UpdateInfo, file_path: &Path) -> Result<(), String> {
    if info.install_kind == InstallKind::Manual {
        return open_release_url(&info.release_url);
    }
    let expected = info.expected_sha256.as_deref().ok_or("missing verified SHA-256 checksum; refusing to launch installer")?;
    let actual = sha256_file(file_path)?;
    if !actual.eq_ignore_ascii_case(expected) {
        let _ = fs::remove_file(file_path);
        return Err(format!("downloaded update failed pre-install SHA-256 verification (expected {expected}, got {actual})"));
    }
    match info.install_kind {
        InstallKind::WindowsMsi => install_windows_msi(file_path),
        InstallKind::WindowsPortable => install_windows_portable(file_path),
        InstallKind::MacosDmg => install_macos_dmg(file_path),
        InstallKind::LinuxAppImage => install_linux_appimage(info, file_path),
        InstallKind::Manual => Ok(()),
    }
}

fn install_windows_msi(msi_path: &Path) -> Result<(), String> {
    if !msi_path.exists() {
        return Err("downloaded MSI installer is missing".into());
    }
    if msi_path.to_string_lossy().chars().any(|c| c == '"' || c.is_control()) {
        return Err("downloaded MSI path contains invalid characters".into());
    }
    #[cfg(target_os = "windows")]
    {
        let pid = std::process::id();
        let exe = std::env::current_exe().map_err(|e| format!("cannot locate current executable: {e}"))?;
        let script_path = update_cache_dir().join("apply-msi-update.ps1");
        let script = r#"
param([int]$AppPid, [string]$MsiPath, [string]$ExePath)
$ErrorActionPreference = 'Stop'
if ($MsiPath.Contains('"')) { throw 'Invalid MSI path' }
for ($i = 0; $i -lt 120; $i++) {
  if (-not (Get-Process -Id $AppPid -ErrorAction SilentlyContinue)) { break }
  Start-Sleep -Milliseconds 500
}
$quotedMsi = '"' + $MsiPath + '"'
$p = Start-Process -FilePath 'msiexec.exe' -ArgumentList @('/i', $quotedMsi, '/passive', '/norestart') -Wait -PassThru
$code = $p.ExitCode
if ($code -eq 0 -or $code -eq 3010) {
  if (Test-Path $ExePath) {
    Start-Process -FilePath $ExePath
  } else {
    $pf = Join-Path $env:ProgramFiles 'DuyLong Excel\gridcraft.exe'
    if (Test-Path $pf) { Start-Process -FilePath $pf }
  }
}
"#;
        write_script(&script_path, script)?;
        let mut cmd = Command::new("powershell.exe");
        apply_hidden_window(&mut cmd);
        cmd.args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script_path)
            .args(["-AppPid", &pid.to_string(), "-MsiPath"])
            .arg(msi_path)
            .arg("-ExePath")
            .arg(&exe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn().map_err(|e| format!("failed to launch MSI updater: {e}"))?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = msi_path;
        Err("Windows MSI install is only supported on Windows".into())
    }
}

#[cfg(any(target_os = "windows", test))]
fn validate_windows_exe_name(name: &str) -> Result<&str, String> {
    if name.trim().is_empty()
        || name.trim() == "."
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains("..")
        || name.chars().any(char::is_control)
    {
        return Err(format!("invalid portable executable name: {name:?}"));
    }
    Ok(name)
}

#[cfg(any(target_os = "windows", test))]
fn windows_portable_script() -> &'static str {
    r#"
param([int]$AppPid, [string]$ZipPath, [string]$AppDir, [string]$ExeName, [string]$StageDir)
$ErrorActionPreference = 'Stop'
try {
  if ([string]::IsNullOrWhiteSpace($ExeName) -or $ExeName.Trim() -eq '.' -or $ExeName.Contains('/') -or $ExeName.Contains('\') -or $ExeName.Contains(':') -or $ExeName.Contains('..') -or ($ExeName -match '\p{Cc}')) {
    throw "Invalid executable name: $ExeName"
  }
  if ($AppPid -gt 0) {
    for ($i = 0; $i -lt 120; $i++) {
      if (-not (Get-Process -Id $AppPid -ErrorAction SilentlyContinue)) { break }
      Start-Sleep -Milliseconds 500
    }
  }
  Start-Sleep -Milliseconds 400
  if (Test-Path -LiteralPath $StageDir) {
    Remove-Item -LiteralPath $StageDir -Recurse -Force
  }
  [System.IO.Directory]::CreateDirectory($StageDir) | Out-Null
  Expand-Archive -LiteralPath $ZipPath -DestinationPath $StageDir -Force

  $stageFiles = @(Get-ChildItem -LiteralPath $StageDir -Recurse -File)
  $guiFile = $stageFiles | Where-Object { $_.Name -ieq 'gridcraft.exe' } | Select-Object -First 1
  if (-not $guiFile) {
    $guiFile = $stageFiles | Where-Object { $_.Name -ieq $ExeName } | Select-Object -First 1
  }
  if (-not $guiFile) {
    throw "Update archive does not contain gridcraft.exe or $ExeName"
  }
  $srcDir = $guiFile.Directory.FullName

  $ops = @()
  $ops += [PSCustomObject]@{ Src = $guiFile.FullName; Dst = (Join-Path $AppDir $ExeName) }

  $cliFile = Join-Path $srcDir 'gridcraft-cli.exe'
  if ((Test-Path -LiteralPath $cliFile -PathType Leaf) -and ($cliFile -ine $guiFile.FullName)) {
    $stem = [IO.Path]::GetFileNameWithoutExtension($ExeName)
    $cliCandidates = @()
    if (-not [string]::IsNullOrWhiteSpace($stem)) {
      $cliCandidates += @("$stem CLI.exe", "$stem-cli.exe", "${stem}cli.exe")
    }
    $cliCandidates += 'gridcraft-cli.exe'
    $seenCli = @{}
    $cliMatched = $false
    foreach ($cand in $cliCandidates) {
      if ([string]::IsNullOrWhiteSpace($cand) -or ($cand -ieq $ExeName)) { continue }
      $key = $cand.ToLowerInvariant()
      if ($seenCli.ContainsKey($key)) { continue }
      $seenCli[$key] = $true
      $candDst = Join-Path $AppDir $cand
      if (Test-Path -LiteralPath $candDst -PathType Leaf) {
        $ops += [PSCustomObject]@{ Src = $cliFile; Dst = $candDst }
        $cliMatched = $true
      }
    }
    if (-not $cliMatched -and ($ExeName -ieq 'gridcraft.exe')) {
      $ops += [PSCustomObject]@{ Src = $cliFile; Dst = (Join-Path $AppDir 'gridcraft-cli.exe') }
    }
  }

  foreach ($extra in @(Get-ChildItem -LiteralPath $srcDir -File | Where-Object { $_.Extension -ine '.exe' })) {
    if ($extra.Name -ieq $ExeName) { continue }
    $extraDst = Join-Path $AppDir $extra.Name
    if (($ExeName -ieq 'gridcraft.exe') -or (Test-Path -LiteralPath $extraDst -PathType Leaf)) {
      $ops += [PSCustomObject]@{ Src = $extra.FullName; Dst = $extraDst }
    }
  }

  $backups = @()
  $created = @()
  try {
    foreach ($op in $ops) {
      if (Test-Path -LiteralPath $op.Dst) {
        $bak = "$($op.Dst).bak"
        $moved = $false
        $lastErr = $null
        for ($attempt = 1; $attempt -le 10; $attempt++) {
          try {
            if (Test-Path -LiteralPath $bak) {
              Remove-Item -LiteralPath $bak -Force
            }
            Move-Item -LiteralPath $op.Dst -Destination $bak -Force
            $moved = $true
            break
          } catch {
            $lastErr = $_
            if ($attempt -lt 10) {
              Start-Sleep -Milliseconds 300
            }
          }
        }
        if (-not $moved) {
          throw $lastErr
        }
        $backups += ,@($op.Dst, $bak)
      } else {
        $created += $op.Dst
      }
    }

    foreach ($op in $ops) {
      Copy-Item -LiteralPath $op.Src -Destination $op.Dst -Force
    }
  } catch {
    foreach ($pair in $backups) {
      if (Test-Path -LiteralPath $pair[1]) {
        if (Test-Path -LiteralPath $pair[0]) {
          Remove-Item -LiteralPath $pair[0] -Force -ErrorAction SilentlyContinue
        }
        Move-Item -LiteralPath $pair[1] -Destination $pair[0] -Force -ErrorAction SilentlyContinue
      }
    }
    foreach ($path in $created) {
      if (Test-Path -LiteralPath $path) {
        Remove-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue
      }
    }
    throw
  }

  foreach ($pair in $backups) {
    if (Test-Path -LiteralPath $pair[1]) {
      Remove-Item -LiteralPath $pair[1] -Force -ErrorAction SilentlyContinue
    }
  }
  if (Test-Path -LiteralPath $ZipPath) {
    Remove-Item -LiteralPath $ZipPath -Force -ErrorAction SilentlyContinue
  }
  Start-Process -FilePath (Join-Path $AppDir $ExeName)
} finally {
  if ($StageDir -and (Test-Path -LiteralPath $StageDir)) {
    Remove-Item -LiteralPath $StageDir -Recurse -Force -ErrorAction SilentlyContinue
  }
  if ($PSCommandPath -and (Test-Path -LiteralPath $PSCommandPath)) {
    Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
  }
}
"#
}

fn install_windows_portable(zip_path: &Path) -> Result<(), String> {
    if !zip_path.exists() {
        return Err("downloaded portable archive is missing".into());
    }
    #[cfg(target_os = "windows")]
    {
        let pid = std::process::id();
        let exe = std::env::current_exe().map_err(|e| format!("cannot locate current executable: {e}"))?;
        let app_dir = exe.parent().ok_or("cannot determine application folder")?.to_path_buf();
        let exe_name = validate_windows_exe_name(exe.file_name().and_then(|n| n.to_str()).unwrap_or("gridcraft.exe"))?;
        let cache_dir = update_cache_dir();
        let script_path = cache_dir.join(format!("apply-portable-update-{pid}.ps1"));
        let stage_dir = cache_dir.join(format!("portable-stage-{pid}"));
        write_script(&script_path, windows_portable_script())?;
        let mut cmd = Command::new("powershell.exe");
        apply_hidden_window(&mut cmd);
        cmd.args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script_path)
            .args(["-AppPid", &pid.to_string(), "-ZipPath"])
            .arg(zip_path)
            .arg("-AppDir")
            .arg(&app_dir)
            .arg("-ExeName")
            .arg(exe_name)
            .arg("-StageDir")
            .arg(&stage_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn().map_err(|e| format!("failed to launch portable updater: {e}"))?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = zip_path;
        Err("Windows portable install is only supported on Windows".into())
    }
}

#[cfg(target_os = "windows")]
fn write_script(path: &Path, content: &str) -> Result<(), String> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    let mut f = File::create(path).map_err(|e| format!("cannot write updater script: {e}"))?;
    f.write_all(content.as_bytes()).map_err(|e| format!("cannot write updater script: {e}"))
}

fn install_macos_dmg(dmg_path: &Path) -> Result<(), String> {
    if !dmg_path.exists() {
        return Err("downloaded DMG image is missing".into());
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("/usr/bin/open")
            .arg(dmg_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to open DMG: {e}"))?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = dmg_path;
        Err("macOS DMG install is only supported on macOS".into())
    }
}

fn install_linux_appimage(info: &UpdateInfo, downloaded: &Path) -> Result<(), String> {
    if !downloaded.exists() {
        return Err("downloaded AppImage is missing".into());
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(downloaded, perms.clone()).map_err(|e| format!("cannot mark AppImage executable: {e}"))?;
        if let Some(current_appimage) = std::env::var_os("APPIMAGE").map(PathBuf::from).filter(|p| !p.as_os_str().is_empty()) {
            let dir = current_appimage.parent().ok_or("invalid APPIMAGE path")?;
            let fname = current_appimage.file_name().and_then(|n| n.to_str()).unwrap_or("gridcraft.AppImage");
            let staged = dir.join(format!(".{fname}.new"));
            let backup = dir.join(format!(".{fname}.bak"));
            fs::copy(downloaded, &staged).map_err(|e| format!("cannot stage new AppImage: {e}"))?;
            fs::set_permissions(&staged, perms).map_err(|e| format!("cannot chmod staged AppImage: {e}"))?;
            let _ = fs::remove_file(&backup);
            if current_appimage.exists() {
                fs::rename(&current_appimage, &backup).map_err(|e| {
                    let _ = fs::remove_file(&staged);
                    format!("cannot backup current AppImage: {e}")
                })?;
            }
            if let Err(e) = fs::rename(&staged, &current_appimage) {
                let _ = fs::rename(&backup, &current_appimage);
                let _ = fs::remove_file(&staged);
                return Err(format!("cannot replace AppImage: {e}"));
            }
            let _ = fs::remove_file(&backup);
            Command::new(&current_appimage)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("updated AppImage failed to relaunch: {e}"))?;
            return Ok(());
        }
        // Fallback when not running inside an AppImage: open file or release URL with xdg-open.
        let _ = info;
        Command::new("xdg-open")
            .arg(downloaded)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("xdg-open failed: {e}"))?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (info, downloaded);
        Err("Linux AppImage install is only supported on Linux".into())
    }
}

fn open_release_url(url: &str) -> Result<(), String> {
    let (_, allow_custom) = endpoint_and_custom();
    validate_url(url, allow_custom)?;
    let cmd = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    Command::new(cmd)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot open release URL: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    use super::*;

    #[test]
    fn semver_parsing_and_precedence() {
        assert!(is_newer("0.9.0", "0.9.1"));
        assert!(is_newer("0.9.0", "v0.10.0"));
        assert!(is_newer("v0.9.0", "V1.0.0"));
        assert!(is_newer("0.9.0-rc.1", "0.9.0-rc.2"));
        assert!(is_newer("0.9.0-rc.2", "0.9.0-rc.10"));
        assert!(is_newer("0.9.0-rc.1", "0.9.0"));
        assert!(!is_newer("0.9.0", "0.9.0-rc.1"));
        assert!(!is_newer("0.9.0", "0.9.0"));
        assert!(!is_newer("0.9.0", "0.9.0+build.123"));
        assert!(!is_newer("1.0.0", "0.9.9"));
        assert!(!is_newer("0.9.0", "not-a-version"));
        assert!(SemVer::parse("1.2.3-alpha.1+2026").is_some());
        assert!(SemVer::parse("1.2.3-").is_none());
        assert!(SemVer::parse("1.2.3-rc_1").is_none());
        assert!(SemVer::parse("1.2.3-rc/1").is_none());
    }

    #[test]
    fn sha256_matches_nist_fips_180_4_vectors() {
        let hash_str = |s: &str| {
            let mut h = Sha256::new();
            h.update(s.as_bytes());
            h.finalize_hex()
        };
        // NIST FIPS 180-4 / CAVP vectors.
        assert_eq!(hash_str(""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hash_str("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            hash_str("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // 1,000,000 'a's streamed in non-aligned chunks (testing buffering across 64-byte boundaries).
        let mut h = Sha256::new();
        let chunk = [b'a'; 137];
        let mut rem = 1_000_000usize;
        while rem > 0 {
            let n = rem.min(chunk.len());
            h.update(&chunk[..n]);
            rem -= n;
        }
        assert_eq!(h.finalize_hex(), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    #[test]
    fn sha256sums_parser_handles_standard_formats() {
        let content = "\
# Release checksums
MALFORMED_LINE_WITHOUT_WHITESPACE
BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD  gridcraft-0.9.1-windows-x64.msi
e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 *./gridcraft-0.9.1-windows-x64-portable.zip
";
        assert_eq!(
            parse_sha256sums(content, "gridcraft-0.9.1-windows-x64.msi").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(
            parse_sha256sums(content, "gridcraft-0.9.1-windows-x64-portable.zip").as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert_eq!(parse_sha256sums(content, "missing.msi"), None);
    }

    #[test]
    fn url_allowlist_blocks_hostile_and_insecure_urls() {
        assert!(validate_url(DEFAULT_RELEASE_API_URL, false).is_ok());
        assert!(validate_url("https://github.com/Long2902/gridcraft/releases/download/v0.9.1/app.msi", false).is_ok());
        assert!(validate_url("https://objects.githubusercontent.com/github-production-release-asset/123", false).is_ok());
        assert!(validate_url("https://release-assets.githubusercontent.com/asset.zip", false).is_ok());

        // Must reject insecure schemes, untrusted domains, userinfo spoofing, custom ports, and IPv6 trailing garbage.
        for bad in [
            "http://api.github.com/repos/Long2902/gridcraft/releases/latest",
            "http://127.0.0.1:8080/latest.json",
            "file:///etc/passwd",
            "https://evil.com/payload.msi",
            "https://github.com.evil.com/payload.msi",
            "https://github.com@evil.com/payload.msi",
            "https://github.com:8443/Long2902/gridcraft",
            "https://github.com/a\nb",
            "http://[::1]evil.com/payload.msi",
            "https://[::1]garbage/latest",
            "",
        ] {
            assert!(validate_url(bad, false).is_err(), "prod allowlist must reject {bad:?}");
        }

        // Custom mode allows local loopback HTTP (for tests) and custom HTTPS, still rejects remote HTTP, file://, and IPv6 garbage.
        assert!(validate_url("http://127.0.0.1:12345/releases/latest", true).is_ok());
        assert!(validate_url("http://localhost:8080/app.zip", true).is_ok());
        assert!(validate_url("http://[::1]:8080/latest.json", true).is_ok());
        assert!(validate_url("http://[::1]evil/latest.json", true).is_err());
        assert!(validate_url("https://mirror.example.org/latest.json", true).is_ok());
        assert!(validate_url("http://evil.com/payload.msi", true).is_err());
        assert!(validate_url("file:///tmp/payload.msi", true).is_err());

        // Even with allow_custom=true, HTTPS URLs never allow HTTP redirects.
        assert_eq!(proto_args("https://mirror.example.org/latest.json", true), ("=https", "=https"));
        assert_eq!(proto_args("http://127.0.0.1:8080/latest.json", true), ("=http,https", "=http,https"));
        assert_eq!(proto_args("https://api.github.com/repos/Long2902/gridcraft/releases/latest", false), ("=https", "=https"));

        // Asset filename validation actively rejects path separators.
        assert!(sanitize_asset_name("gridcraft-0.9.1-windows-x64.msi").is_ok());
        assert!(sanitize_asset_name("../evil.msi").is_err());
        assert!(sanitize_asset_name("sub/evil.msi").is_err());
        assert!(sanitize_asset_name("sub\\evil.msi").is_err());
    }

    #[test]
    fn linux_select_asset_respects_preferred_install_kind() {
        let assets = vec![ReleaseAsset {
            name: "gridcraft-0.9.9-linux-x86_64.AppImage".into(),
            url: "https://github.com/Long2902/gridcraft/releases/download/v0.9.9/gridcraft-0.9.9-linux-x86_64.AppImage".into(),
            size: Some(1234),
        }];
        let (_, kind_appimage) = select_asset(&assets, "linux", "x86_64", InstallKind::LinuxAppImage).unwrap();
        assert_eq!(kind_appimage, InstallKind::LinuxAppImage);
        let (_, kind_manual) = select_asset(&assets, "linux", "x86_64", InstallKind::Manual).unwrap();
        assert_eq!(kind_manual, InstallKind::Manual);
    }

    /// Spawns a tiny single-threaded local HTTP server serving `routes` for offline updater tests.
    fn serve_routes(routes: HashMap<String, (u16, Vec<u8>)>, max_requests: usize) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = Arc::new(routes);
        let handle = thread::spawn(move || {
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() {
                    continue;
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/").to_string();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                }
                let (code, body) = routes.get(&path).cloned().unwrap_or((404, b"not found".to_vec()));
                let reason = if code == 200 { "OK" } else { "Not Found" };
                let header = format!("HTTP/1.1 {code} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    #[test]
    fn offline_local_http_check_download_and_checksum_verification() {
        let payload = b"duylong-excel-release-payload-v0.9.9".to_vec();
        let mut h = Sha256::new();
        h.update(&payload);
        let good_sha = h.finalize_hex();

        // Bind local test server and build routes referencing its dynamic port.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let asset_name = "gridcraft-0.9.9-windows-x64.msi";
        let release_json = serde_json::json!({
            "tag_name": "v0.9.9",
            "draft": false,
            "html_url": format!("{base}/releases/v0.9.9"),
            "body": "Bug fixes and updater",
            "assets": [
                {
                    "name": asset_name,
                    "browser_download_url": format!("{base}/files/{asset_name}"),
                    "size": payload.len()
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": format!("{base}/files/SHA256SUMS.txt"),
                    "size": 100
                }
            ]
        })
        .to_string();
        let good_sums = format!("{good_sha}  {asset_name}\n");
        let bad_sums = format!("{}  {asset_name}\n", "0".repeat(64));

        let mut routes: HashMap<String, (u16, Vec<u8>)> = HashMap::new();
        routes.insert("/latest".into(), (200, release_json.into_bytes()));
        routes.insert(format!("/files/{asset_name}"), (200, payload.clone()));
        routes.insert("/files/SHA256SUMS.txt".into(), (200, good_sums.into_bytes()));
        routes.insert("/files/BADSUMS.txt".into(), (200, bad_sums.into_bytes()));

        let server = thread::spawn(move || {
            for _ in 0..5 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() {
                    continue;
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/").to_string();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                }
                let (code, body) = routes.get(&path).cloned().unwrap_or((404, b"not found".to_vec()));
                let reason = if code == 200 { "OK" } else { "Not Found" };
                let header = format!("HTTP/1.1 {code} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });

        let info = check_latest_from(&format!("{base}/latest"), "0.9.0", true, "windows", "x86_64", InstallKind::WindowsMsi)
            .unwrap()
            .expect("expected newer release");
        assert_eq!(info.latest_version, "0.9.9");
        assert_eq!(info.install_kind, InstallKind::WindowsMsi);
        assert_eq!(info.asset_name.as_deref(), Some(asset_name));

        let tmp = std::env::temp_dir().join(format!("duylong-updater-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let part_name = format!("{asset_name}.part.{}", std::process::id());
        let (downloaded, verified_sha) = download_and_verify(&info, &tmp, true, &|_, _| {}).unwrap();
        assert_eq!(fs::read(&downloaded).unwrap(), payload);
        assert_eq!(verified_sha, good_sha);
        assert!(!tmp.join(&part_name).exists());

        // Missing SHA256SUMS.txt MUST be refused!
        let mut missing_cs = info.clone();
        missing_cs.checksums_url = None;
        let err = download_and_verify(&missing_cs, &tmp, true, &|_, _| {}).unwrap_err();
        assert!(err.contains("SHA256SUMS.txt"), "{err}");

        // Checksum mismatch MUST reject AND delete the .part.<pid> file!
        let mut bad_info = info.clone();
        bad_info.checksums_url = Some(format!("{base}/files/BADSUMS.txt"));
        let err = download_and_verify(&bad_info, &tmp, true, &|_, _| {}).unwrap_err();
        assert!(err.contains("checksum mismatch"), "{err}");
        assert!(!tmp.join(&part_name).exists(), ".part.<pid> file must be deleted on mismatch");

        // Pre-install SHA-256 TOCTOU guard MUST reject a tampered file and delete it!
        let mut ready_info = info.clone();
        ready_info.expected_sha256 = Some(verified_sha);
        fs::write(&downloaded, b"tampered-binary").unwrap();
        let err = install_update(&ready_info, &downloaded).unwrap_err();
        assert!(err.contains("pre-install SHA-256"), "{err}");
        assert!(!downloaded.exists(), "tampered downloaded file must be removed");

        // Missing expected_sha256 on non-Manual install MUST be refused.
        let mut no_sha_info = info.clone();
        no_sha_info.expected_sha256 = None;
        fs::write(&downloaded, &payload).unwrap();
        let err = install_update(&no_sha_info, &downloaded).unwrap_err();
        assert!(err.contains("missing verified SHA-256"), "{err}");

        let _ = fs::remove_dir_all(&tmp);
        let _ = server.join();
    }

    #[test]
    fn draft_releases_and_up_to_date_versions_return_none() {
        let mut routes = HashMap::new();
        routes.insert(
            "/draft".into(),
            (200, br#"{"tag_name":"v9.9.9","draft":true,"html_url":"https://github.com/Long2902/gridcraft/releases"}"#.to_vec()),
        );
        routes.insert(
            "/same".into(),
            (200, br#"{"tag_name":"v0.9.0","draft":false,"html_url":"https://github.com/Long2902/gridcraft/releases"}"#.to_vec()),
        );
        let (base, handle) = serve_routes(routes, 2);
        assert!(check_latest_from(&format!("{base}/draft"), "0.9.0", true, "linux", "x86_64", InstallKind::LinuxAppImage).unwrap().is_none());
        assert!(check_latest_from(&format!("{base}/same"), "0.9.0", true, "linux", "x86_64", InstallKind::LinuxAppImage).unwrap().is_none());
        let _ = handle.join();
    }

    #[test]
    fn windows_portable_script_supports_renamed_exes_literal_paths_and_rollback() {
        let script = windows_portable_script();

        // Parameters and strict error handling + $ExeName validation.
        assert!(script.contains("param([int]$AppPid, [string]$ZipPath, [string]$AppDir, [string]$ExeName, [string]$StageDir)"));
        assert!(script.contains("$ErrorActionPreference = 'Stop'"));
        assert!(script.contains("IsNullOrWhiteSpace($ExeName)"));
        assert!(script.contains("Start-Sleep -Milliseconds 400"));

        // GUI lookup: canonical gridcraft.exe first, fallback to $ExeName.
        assert!(script.contains("$_.Name -ieq 'gridcraft.exe'"));
        assert!(script.contains("$_.Name -ieq $ExeName"));
        assert!(script.contains("Join-Path $AppDir $ExeName"));
        assert!(script.contains("Start-Process -FilePath (Join-Path $AppDir $ExeName)"));

        // Renamed CLI candidates + canonical fallback + non-exe companions.
        assert!(script.contains("\"$stem CLI.exe\""));
        assert!(script.contains("\"$stem-cli.exe\""));
        assert!(script.contains("\"${stem}cli.exe\""));
        assert!(script.contains("'gridcraft-cli.exe'"));
        assert!(script.contains("$_.Extension -ine '.exe'"));

        // Every file cmdlet must use -LiteralPath (never -Path) so spaces and [] never break PowerShell.
        assert!(script.contains("Expand-Archive -LiteralPath $ZipPath -DestinationPath $StageDir -Force"));
        assert!(script.contains("Get-ChildItem -LiteralPath $StageDir -Recurse -File"));
        assert!(script.contains("Move-Item -LiteralPath $op.Dst -Destination $bak -Force"));
        assert!(script.contains("Copy-Item -LiteralPath $op.Src -Destination $op.Dst -Force"));
        assert!(!script.contains(" -Path "), "portable script must use -LiteralPath instead of -Path");

        // Atomic .bak backup with transient-lock retry, rollback on catch, and cleanup on finally.
        assert!(script.contains("$bak = \"$($op.Dst).bak\""));
        assert!(script.contains("Start-Sleep -Milliseconds 300"));
        assert!(script.contains("$backups += ,@($op.Dst, $bak)"));
        assert!(script.contains("$created += $op.Dst"));
        assert!(script.contains("Move-Item -LiteralPath $pair[1] -Destination $pair[0] -Force"));
        assert!(script.contains("Remove-Item -LiteralPath $PSCommandPath -Force"));

        // Rust-side executable name validation accepts renamed exes with spaces/brackets and rejects traversal/control chars.
        assert_eq!(validate_windows_exe_name("gridcraft.exe").unwrap(), "gridcraft.exe");
        assert_eq!(validate_windows_exe_name("Duy Long Excel.exe").unwrap(), "Duy Long Excel.exe");
        assert_eq!(validate_windows_exe_name("Duy Long Excel [Portable].exe").unwrap(), "Duy Long Excel [Portable].exe");
        for bad in [
            "",
            "   ",
            ".",
            " . ",
            "..",
            "../evil.exe",
            "sub/app.exe",
            "sub\\app.exe",
            "C:evil.exe",
            "app.exe:ads",
            "bad\n.exe",
            "bad\0.exe",
            "bad\u{0085}.exe",
        ] {
            assert!(validate_windows_exe_name(bad).is_err(), "must reject {bad:?}");
        }
    }
}
