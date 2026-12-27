//! Background update check, automatic verified staging, dismissed-for-today state,
//! and self-contained cross-platform upgrade & restart.

use crate::infra::data::cache_dir;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

const DEFAULT_RELEASE_REPO: &str = crate::core::REPO_SLUG;
const STAGING_DIR_NAME: &str = "update-staging";
const STAGED_META_FILE: &str = "staged.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateOffer {
    pub latest: String,
    pub channel: String,
    pub ready: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpgradeRestartPlan {
    pub version: String,
    pub channel: String,
}

#[derive(Default, Serialize, Deserialize)]
struct DismissState {
    #[serde(default)]
    dismissed_version: String,
    #[serde(default)]
    dismissed_day: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct StagedMeta {
    version: String,
    target: String,
    archive: String,
    sha256: String,
    #[serde(default)]
    tui_sha256: String,
    #[serde(default)]
    cli_sha256: Option<String>,
}

pub fn update_state_path() -> PathBuf {
    cache_dir().join("update.json")
}

pub fn last_update_error_path() -> PathBuf {
    cache_dir().join("last-update-error.txt")
}

pub fn record_update_error(message: &str) {
    let path = last_update_error_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, format!("{message}\n"));
}

pub fn clear_update_error() {
    let _ = std::fs::remove_file(last_update_error_path());
}

pub fn staging_root_dir() -> PathBuf {
    cache_dir().join(STAGING_DIR_NAME)
}

pub fn staged_version_dir(root: &Path, version: &str) -> PathBuf {
    root.join(normalize_version(version))
}

pub fn normalize_version(raw: &str) -> String {
    raw.trim().trim_start_matches(['v', 'V']).to_string()
}

pub fn parse_version_tuple(raw: &str) -> Vec<u64> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let mut parts = Vec::new();
    for seg in trimmed.split(['.', '-', '+']) {
        let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        if let Ok(n) = digits.parse::<u64>() {
            parts.push(n);
        }
    }
    if parts.is_empty() {
        parts.push(0);
    }
    parts
}

pub fn is_newer_version(latest: &str, current: &str) -> bool {
    let a = parse_version_tuple(latest);
    let b = parse_version_tuple(current);
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        if av != bv {
            return av > bv;
        }
    }
    false
}

fn today_key() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

pub fn is_dismissed_today_at(path: &Path, version: &str, day: &str) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(st) = serde_json::from_str::<DismissState>(&raw) else {
        return false;
    };
    let norm = normalize_version(version);
    !norm.is_empty() && st.dismissed_version == norm && st.dismissed_day == day
}

pub fn mark_dismissed_at(path: &Path, version: &str, day: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let st = DismissState {
        dismissed_version: normalize_version(version),
        dismissed_day: day.to_string(),
    };
    if let Ok(json) = serde_json::to_string(&st) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

pub fn mark_dismissed_today(version: &str) {
    mark_dismissed_at(&update_state_path(), version, &today_key());
}

pub fn detect_install_channel_for(exe: &Path) -> String {
    if let Ok(override_ch) = std::env::var("CORRAL_CHANNEL") {
        match override_ch.trim().to_ascii_lowercase().as_str() {
            "dev" => return "dev".to_string(),
            "brew" => return "brew".to_string(),
            "script" => return "script".to_string(),
            _ => {}
        }
    }
    let resolved = std::fs::canonicalize(exe)
        .unwrap_or_else(|_| exe.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if resolved.contains("/cellar/")
        || resolved.contains("/homebrew/")
        || resolved.contains("/linuxbrew/")
    {
        return "brew".to_string();
    }
    if resolved.contains("/target/debug/") || resolved.contains("/target/release/") {
        return "dev".to_string();
    }
    "script".to_string()
}

pub fn detect_install_channel() -> String {
    match std::env::current_exe() {
        Ok(exe) => detect_install_channel_for(&exe),
        Err(_) => "script".to_string(),
    }
}

pub fn current_release_target() -> Option<&'static str> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some("x86_64-pc-windows-gnu")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some("aarch64-apple-darwin")
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Some("x86_64-apple-darwin")
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some("x86_64-unknown-linux-gnu")
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        Some("aarch64-unknown-linux-gnu")
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        None
    }
}

pub fn archive_name_for(version: &str, target: &str) -> String {
    let ver = normalize_version(version);
    if target.contains("windows") {
        format!("corral-{ver}-{target}.zip")
    } else {
        format!("corral-{ver}-{target}.tar.gz")
    }
}

fn release_repo() -> String {
    std::env::var("CORRAL_REPO")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASE_REPO.to_string())
}

fn release_api_url() -> String {
    if let Ok(url) = std::env::var("CORRAL_RELEASE_API_URL") {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    format!(
        "https://api.github.com/repos/{}/releases/latest",
        release_repo()
    )
}

fn release_download_base_url(version: &str) -> String {
    let ver = normalize_version(version);
    if let Ok(base) = std::env::var("CORRAL_UPDATE_BASE_URL") {
        let trimmed = base.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    format!(
        "https://github.com/{}/releases/download/v{ver}",
        release_repo()
    )
}

fn curl_bin() -> &'static str {
    #[cfg(windows)]
    {
        "curl.exe"
    }
    #[cfg(not(windows))]
    {
        "curl"
    }
}

fn tar_bin() -> &'static str {
    #[cfg(windows)]
    {
        "tar.exe"
    }
    #[cfg(not(windows))]
    {
        "tar"
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f =
        std::fs::File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

pub fn parse_sha256sums(contents: &str, filename: &str) -> Option<String> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        if name == filename && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn expected_tui_binary_name(target: &str) -> &'static str {
    if target.contains("windows") {
        "corral-tui-rs.exe"
    } else {
        "corral-tui-rs"
    }
}

fn find_dir_in_dir(root: &Path, dirname: &str) -> Option<PathBuf> {
    let direct = root.join(dirname);
    if direct.is_dir() {
        return Some(direct);
    }
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let nested = p.join(dirname);
            if nested.is_dir() {
                return Some(nested);
            }
        }
    }
    None
}

fn copy_dir_tree(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst)
        .map_err(|e| format!("failed to create directory {}: {e}", dst.display()))?;
    let entries = std::fs::read_dir(src)
        .map_err(|e| format!("failed to read directory {}: {e}", src.display()))?;
    for entry in entries.flatten() {
        let ty = entry.file_type().map_err(|e| {
            format!(
                "failed reading file type for {}: {e}",
                entry.path().display()
            )
        })?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_tree(&entry.path(), &target)?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), &target).map_err(|e| {
                format!(
                    "failed to copy {} -> {}: {e}",
                    entry.path().display(),
                    target.display()
                )
            })?;
            #[cfg(unix)]
            if let Ok(meta) = entry.metadata() {
                let _ = std::fs::set_permissions(&target, meta.permissions());
            }
        }
    }
    Ok(())
}

fn resolve_bundled_plugins_share_dir(install_dir: &Path) -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("CORRAL_SHARE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("plugins"));
        }
    }
    // Mirror install.sh / find_official_plugin_source: for `<prefix>/bin`, place bundled
    // plugins at `<prefix>/share/corral/plugins` so `current_exe().ancestors()` finds them first.
    if install_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
    {
        if let Some(prefix) = install_dir.parent() {
            return Some(prefix.join("share/corral/plugins"));
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("corral/plugins"));
    }
    Some(corral_core::paths::home_dir().join(".local/share/corral/plugins"))
}

fn find_file_in_dir(root: &Path, filename: &str) -> Option<PathBuf> {
    let direct = root.join(filename);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let nested = p.join(filename);
            if nested.is_file() {
                return Some(nested);
            }
        }
    }
    None
}

pub fn is_version_staged_in(root: &Path, version: &str, target: &str) -> bool {
    let dir = staged_version_dir(root, version);
    let meta_path = dir.join(STAGED_META_FILE);
    let Ok(raw) = std::fs::read_to_string(&meta_path) else {
        return false;
    };
    let Ok(meta) = serde_json::from_str::<StagedMeta>(&raw) else {
        return false;
    };
    if meta.version != normalize_version(version) || meta.target != target {
        return false;
    }
    find_file_in_dir(&dir, expected_tui_binary_name(target)).is_some()
}

fn download_url_to_file(
    url: &str,
    dest: &Path,
    timeout_secs: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<(), String> {
    if cancelled() {
        return Err("cancelled".into());
    }
    let mut child = Command::new(curl_bin())
        .args([
            "-fsSL",
            "--max-time",
            &timeout_secs.to_string(),
            "-H",
            "User-Agent: corral-tui-updater",
            "-o",
        ])
        .arg(dest)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run {}: {e}", curl_bin()))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs + 2);
    let out = loop {
        if cancelled() || std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(if cancelled() {
                "cancelled"
            } else {
                "update download timed out"
            }
            .into());
        }
        if child.try_wait().map_err(|e| e.to_string())?.is_some() {
            break child.wait_with_output().map_err(|e| e.to_string())?;
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("download failed for {url} (exit {:?})", out.status.code())
        } else {
            format!("download failed for {url}: {stderr}")
        });
    }
    Ok(())
}

fn extract_archive(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest_dir)
        .map_err(|e| format!("failed to create extract dir {}: {e}", dest_dir.display()))?;
    let is_zip = archive_path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));

    if is_zip {
        // Windows 10 1803+ ships bsdtar which extracts .zip natively and fast.
        if let Ok(out) = Command::new(tar_bin())
            .arg("-xf")
            .arg(archive_path)
            .arg("-C")
            .arg(dest_dir)
            .output()
        {
            if out.status.success() {
                return Ok(());
            }
        }
        #[cfg(windows)]
        {
            let ps_src = archive_path.to_string_lossy().replace('\'', "''");
            let ps_dst = dest_dir.to_string_lossy().replace('\'', "''");
            let script = format!(
                "Expand-Archive -LiteralPath '{ps_src}' -DestinationPath '{ps_dst}' -Force"
            );
            let out = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .output()
                .map_err(|e| format!("failed to invoke powershell Expand-Archive: {e}"))?;
            if out.status.success() {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(format!("failed to extract zip archive: {stderr}"))
        }
        #[cfg(not(windows))]
        {
            let out = Command::new("unzip")
                .arg("-oq")
                .arg(archive_path)
                .arg("-d")
                .arg(dest_dir)
                .output()
                .map_err(|e| format!("failed to extract zip archive: {e}"))?;
            if out.status.success() {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(format!("unzip failed: {stderr}"))
        }
    } else {
        let out = Command::new(tar_bin())
            .arg("-xzf")
            .arg(archive_path)
            .arg("-C")
            .arg(dest_dir)
            .output()
            .map_err(|e| format!("failed to invoke {}: {e}", tar_bin()))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(format!("tar extraction failed: {stderr}"));
        }
        Ok(())
    }
}

/// Download, SHA-256 verify, and extract a release archive into `root/<version>/`.
pub fn stage_update_into(
    root: &Path,
    version: &str,
    target: &str,
    base_url: &str,
) -> Result<PathBuf, String> {
    stage_update_inner(root, version, target, base_url, || false, || {})
}

fn stage_update_inner(
    root: &Path,
    version: &str,
    target: &str,
    base_url: &str,
    cancelled: impl Fn() -> bool,
    mut verifying: impl FnMut(),
) -> Result<PathBuf, String> {
    let ver = normalize_version(version);
    if ver.is_empty() {
        return Err("empty target version".to_string());
    }
    if is_version_staged_in(root, &ver, target) {
        return Ok(staged_version_dir(root, &ver));
    }
    std::fs::create_dir_all(root)
        .map_err(|e| format!("failed to create staging root {}: {e}", root.display()))?;

    let archive = archive_name_for(&ver, target);
    let base = base_url.trim_end_matches('/');
    let archive_url = format!("{base}/{archive}");
    let sums_url = format!("{base}/SHA256SUMS");

    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_dir = root.join(format!(".tmp-{ver}-{pid}-{nanos}"));
    let extract_dir = tmp_dir.join("extracted");
    std::fs::create_dir_all(&extract_dir)
        .map_err(|e| format!("failed to create temp dir {}: {e}", tmp_dir.display()))?;

    let result = (|| -> Result<PathBuf, String> {
        let archive_path = tmp_dir.join(&archive);
        let sums_path = tmp_dir.join("SHA256SUMS");

        download_url_to_file(&sums_url, &sums_path, 30, &cancelled)?;
        let sums_text = std::fs::read_to_string(&sums_path)
            .map_err(|e| format!("failed to read SHA256SUMS: {e}"))?;
        let expected_sha = parse_sha256sums(&sums_text, &archive)
            .ok_or_else(|| format!("SHA256SUMS does not contain an entry for {archive}"))?;

        download_url_to_file(&archive_url, &archive_path, 120, &cancelled)?;
        verifying();
        let actual_sha = sha256_file(&archive_path)?;
        if actual_sha != expected_sha {
            return Err(format!(
                "SHA-256 mismatch for {archive} (expected {expected_sha}, got {actual_sha})"
            ));
        }

        if cancelled() {
            return Err("cancelled".into());
        }
        extract_archive(&archive_path, &extract_dir)?;
        if cancelled() {
            return Err("cancelled".into());
        }
        let expected_bin = expected_tui_binary_name(target);
        let tui = find_file_in_dir(&extract_dir, expected_bin).ok_or_else(|| {
            format!("archive {archive} is missing expected binary {expected_bin}")
        })?;
        let cli = find_staged_cli(&extract_dir, target);
        let meta = StagedMeta {
            version: ver.clone(),
            target: target.to_string(),
            archive: archive.clone(),
            sha256: actual_sha,
            tui_sha256: sha256_file(&tui)?,
            cli_sha256: cli.as_deref().map(sha256_file).transpose()?,
        };
        let meta_json = serde_json::to_string_pretty(&meta)
            .map_err(|e| format!("failed to serialize staged metadata: {e}"))?;
        std::fs::write(extract_dir.join(STAGED_META_FILE), meta_json)
            .map_err(|e| format!("failed to write staged metadata: {e}"))?;

        let final_dir = staged_version_dir(root, &ver);
        if final_dir.exists() {
            let _ = std::fs::remove_dir_all(&final_dir);
        }
        std::fs::rename(&extract_dir, &final_dir).map_err(|e| {
            format!(
                "failed to commit staged update to {}: {e}",
                final_dir.display()
            )
        })?;

        // Clean up older staged version directories to keep cache tidy.
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p == final_dir || p == tmp_dir {
                    continue;
                }
                // Never remove another updater's in-progress temporary directory.
                if p.is_dir()
                    && p.file_name().is_some_and(|name| {
                        let name = name.to_string_lossy();
                        !name.starts_with('.')
                            && name.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                    })
                {
                    let _ = std::fs::remove_dir_all(&p);
                }
            }
        }

        Ok(final_dir)
    })();

    let _ = std::fs::remove_dir_all(&tmp_dir);
    result
}

pub fn stage_update_blocking(version: &str) -> Result<PathBuf, String> {
    let target = current_release_target()
        .ok_or_else(|| "automatic updates are not supported on this target".to_string())?;
    let base_url = release_download_base_url(version);
    stage_update_into(&staging_root_dir(), version, target, &base_url)
}

pub(super) fn find_staged_cli(dir: &Path, target: &str) -> Option<PathBuf> {
    let cli_name = if target.contains("windows") {
        "corral.exe"
    } else {
        "corral-rs"
    };
    find_file_in_dir(dir, cli_name)
}

pub(super) fn validate_staged_binaries(dir: &Path, target: &str) -> Result<(), String> {
    let output = std::fs::read_to_string(dir.join(STAGED_META_FILE))
        .map_err(|_| "Update cache is missing verification metadata".to_string())?;
    let meta: StagedMeta = serde_json::from_str(&output)
        .map_err(|_| "Update cache contains invalid verification metadata".to_string())?;
    let tui = find_staged_tui(dir, target).ok_or("Update cache is missing its TUI binary")?;
    if meta.target != target || sha256_file(&tui)? != meta.tui_sha256 {
        return Err("Cached TUI SHA-256 mismatch".into());
    }
    let cli = find_staged_cli(dir, target)
        .as_deref()
        .map(sha256_file)
        .transpose()?;
    if cli != meta.cli_sha256 {
        return Err("Cached CLI SHA-256 mismatch".into());
    }
    Ok(())
}

pub(super) fn find_staged_tui(dir: &Path, target: &str) -> Option<PathBuf> {
    find_file_in_dir(dir, expected_tui_binary_name(target))
}

pub(super) fn stage_update_for_user(
    version: &str,
    cancelled: impl Fn() -> bool,
    verifying: impl FnMut(),
) -> Result<PathBuf, String> {
    let target = current_release_target()
        .ok_or_else(|| "automatic updates are not supported on this target".to_string())?;
    stage_update_inner(
        &staging_root_dir(),
        version,
        target,
        &release_download_base_url(version),
        cancelled,
        verifying,
    )
}

/// Remove leftover `*.old` / `*.old.<pid>` files left behind by prior Windows in-place upgrades.
pub fn cleanup_stale_old_binaries_in(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let is_corral_old = (lower.starts_with("corral-tui-rs") || lower.starts_with("corral."))
            && (lower.ends_with(".old") || lower.contains(".old."));
        if is_corral_old {
            // Best-effort: if another older process still holds a handle on Windows, ignore.
            let _ = std::fs::remove_file(&p);
        }
    }
}

pub fn cleanup_stale_old_binaries() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cleanup_stale_old_binaries_in(dir);
        }
    }
}

fn release_latest_web_url() -> String {
    if let Ok(url) = std::env::var("CORRAL_RELEASE_LATEST_URL") {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    format!("https://github.com/{}/releases/latest", release_repo())
}

pub fn extract_tag_from_release_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let (_, tag) = trimmed.rsplit_once("/tag/")?;
    let clean = tag.split(['?', '#']).next().unwrap_or("").trim();
    let ver = normalize_version(clean);
    (!ver.is_empty()).then_some(ver)
}

fn fetch_latest_version_blocking() -> Option<String> {
    // Allow explicit API URL override for tests / mirrors.
    if std::env::var("CORRAL_RELEASE_API_URL")
        .ok()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return fetch_latest_version_via_api(&release_api_url());
    }

    // Primary: follow GitHub's web `/releases/latest` redirect (avoids 60 req/hr unauthenticated
    // api.github.com rate limits on shared proxy / NAT egress IPs).
    let null_sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
    if let Ok(out) = Command::new(curl_bin())
        .args([
            "-fsSL",
            "-I",
            "--max-time",
            "5",
            "-o",
            null_sink,
            "-w",
            "%{url_effective}",
            "-H",
            "User-Agent: corral-tui-updater",
            &release_latest_web_url(),
        ])
        .output()
    {
        if out.status.success() {
            let effective = String::from_utf8_lossy(&out.stdout);
            if let Some(ver) = extract_tag_from_release_url(&effective) {
                return Some(ver);
            }
        }
    }

    // Fallback: GitHub REST API.
    fetch_latest_version_via_api(&release_api_url())
}

fn fetch_latest_version_via_api(api_url: &str) -> Option<String> {
    let out = Command::new(curl_bin())
        .args([
            "-fsSL",
            "--max-time",
            "5",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: corral-tui-updater",
            api_url,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let tag = val.get("tag_name").and_then(|v| v.as_str())?;
    let latest = normalize_version(tag);
    (!latest.is_empty()).then_some(latest)
}

/// Check GitHub Releases (or `CORRAL_RELEASE_API_URL`) for a newer version.
/// Never spawns `corral` (which on Windows may be a `.cmd` shim pointing back to `corral-tui-rs.exe`).
pub fn check_for_update_blocking() -> Option<UpdateOffer> {
    if std::env::var("CORRAL_DISABLE_UPDATE_CHECK")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
    {
        return None;
    }
    let channel = detect_install_channel();
    if channel == "dev" {
        return None;
    }
    let current = env!("CARGO_PKG_VERSION");

    let latest = fetch_latest_version_blocking()?;
    if latest.is_empty() || !is_newer_version(&latest, current) {
        return None;
    }
    if is_dismissed_today_at(&update_state_path(), &latest, &today_key()) {
        return None;
    }
    let ready = channel == "script"
        && current_release_target()
            .is_some_and(|target| is_version_staged_in(&staging_root_dir(), &latest, target));
    Some(UpdateOffer {
        latest,
        channel,
        ready,
    })
}

/// Check for an update, immediately report availability via `on_offer`, and for `script` installs
/// silently download + verify the update package in the background so clicking upgrade is instant.
pub fn check_and_stage_update<F>(mut on_offer: F)
where
    F: FnMut(Option<UpdateOffer>),
{
    cleanup_stale_old_binaries();
    let Some(offer) = check_for_update_blocking() else {
        on_offer(None);
        return;
    };
    let should_stage = offer.channel == "script"
        && !offer.ready
        && !std::env::var("CORRAL_DISABLE_AUTO_DOWNLOAD")
            .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"));
    let latest = offer.latest.clone();
    let channel = offer.channel.clone();
    on_offer(Some(offer));

    if should_stage {
        match stage_update_blocking(&latest) {
            Ok(_) => {
                clear_update_error();
                on_offer(Some(UpdateOffer {
                    latest,
                    channel,
                    ready: true,
                }));
            }
            Err(err) => {
                record_update_error(&format!("background staging v{latest} failed: {err}"));
            }
        }
    }
}

fn replace_file_safely(src: &Path, dst: &Path, make_executable: bool) -> Result<(), String> {
    let parent = dst
        .parent()
        .ok_or_else(|| format!("destination {} has no parent directory", dst.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;

    let file_name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid destination filename: {}", dst.display()))?;
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    // Stage the new file in the destination directory first so the final rename is same-volume.
    let tmp_new = parent.join(format!("{file_name}.new.{pid}.{nanos}"));
    std::fs::copy(src, &tmp_new).map_err(|e| {
        format!(
            "failed to copy {} -> {}: {e}",
            src.display(),
            tmp_new.display()
        )
    })?;

    #[cfg(unix)]
    if make_executable {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_new, std::fs::Permissions::from_mode(0o755));
    }
    #[cfg(not(unix))]
    let _ = make_executable;

    #[cfg(windows)]
    {
        // Windows forbids overwriting a running executable, but allows renaming it out of the way.
        let backup = parent.join(format!("{file_name}.old.{pid}.{nanos}"));
        let moved_old = if dst.exists() {
            std::fs::rename(dst, &backup).map_err(|e| {
                let _ = std::fs::remove_file(&tmp_new);
                format!(
                    "failed to move running binary {} -> {}: {e}",
                    dst.display(),
                    backup.display()
                )
            })?;
            true
        } else {
            false
        };

        if let Err(e) = std::fs::rename(&tmp_new, dst) {
            let _ = std::fs::remove_file(&tmp_new);
            if moved_old {
                let _ = std::fs::rename(&backup, dst);
            }
            return Err(format!(
                "failed to place new binary {} -> {}: {e}",
                tmp_new.display(),
                dst.display()
            ));
        }
        // Best-effort remove backup if it is not locked by a running process.
        if moved_old {
            let _ = std::fs::remove_file(&backup);
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        if let Err(e) = std::fs::rename(&tmp_new, dst) {
            let _ = std::fs::remove_file(&tmp_new);
            return Err(format!(
                "failed to replace {} -> {}: {e}",
                tmp_new.display(),
                dst.display()
            ));
        }
        Ok(())
    }
}

/// Apply an already extracted & verified staging directory onto the installation directory
/// containing `target_exe`. Works for both Windows (rename-then-replace) and Unix (atomic rename).
pub fn apply_staged_dir(staged_dir: &Path, target_exe: &Path) -> Result<Vec<PathBuf>, String> {
    let install_dir = target_exe.parent().ok_or_else(|| {
        format!(
            "executable {} has no parent directory",
            target_exe.display()
        )
    })?;
    let mut installed = Vec::new();
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let is_windows_bundle = find_file_in_dir(staged_dir, "corral-tui-rs.exe").is_some();
    if is_windows_bundle {
        let tui_src = find_file_in_dir(staged_dir, "corral-tui-rs.exe")
            .ok_or_else(|| "staged Windows update is missing corral-tui-rs.exe".to_string())?;
        let tui_dst = install_dir.join("corral-tui-rs.exe");
        replace_file_safely(&tui_src, &tui_dst, true)?;
        installed.push(tui_dst);

        if let Some(cli_src) = find_file_in_dir(staged_dir, "corral.exe") {
            let cli_dst = install_dir.join("corral.exe");
            replace_file_safely(&cli_src, &cli_dst, true)?;
            installed.push(cli_dst);
        } else if !install_dir.join("corral.exe").exists() {
            if let Some(cmd_src) = find_file_in_dir(staged_dir, "corral.cmd") {
                let cmd_dst = install_dir.join("corral.cmd");
                let _ = replace_file_safely(&cmd_src, &cmd_dst, false);
                installed.push(cmd_dst);
            }
        }
    } else {
        let tui_src = find_file_in_dir(staged_dir, "corral-tui-rs")
            .ok_or_else(|| "staged update is missing corral-tui-rs".to_string())?;
        let cli_src = find_file_in_dir(staged_dir, "corral-rs");

        let tui_dst = install_dir.join("corral-tui-rs");
        let tui_backup = if tui_dst.exists() {
            let bak = install_dir.join(format!("corral-tui-rs.bak.{pid}.{nanos}"));
            std::fs::copy(&tui_dst, &bak).map_err(|e| {
                format!(
                    "failed to back up {} -> {}: {e}",
                    tui_dst.display(),
                    bak.display()
                )
            })?;
            Some(bak)
        } else {
            None
        };

        if let Err(err) = replace_file_safely(&tui_src, &tui_dst, true) {
            if let Some(bak) = tui_backup {
                let _ = std::fs::remove_file(&bak);
            }
            return Err(err);
        }
        installed.push(tui_dst.clone());

        if let Some(cli_src) = cli_src {
            let cli_dst = install_dir.join("corral-rs");
            if let Err(err) = replace_file_safely(&cli_src, &cli_dst, true) {
                // Roll back corral-tui-rs so TUI and CLI do not drift across versions.
                if let Some(bak) = tui_backup {
                    let _ = std::fs::rename(&bak, &tui_dst);
                } else {
                    let _ = std::fs::remove_file(&tui_dst);
                }
                return Err(err);
            }
            installed.push(cli_dst);

            #[cfg(unix)]
            {
                let link_dst = install_dir.join("corral");
                let _ = std::fs::remove_file(&link_dst);
                let _ = std::os::unix::fs::symlink("corral-rs", &link_dst);
            }
        }

        if let Some(bak) = tui_backup {
            let _ = std::fs::remove_file(&bak);
        }
    }

    // Sync bundled official plugins (e.g. `smartlist`) into `<prefix>/share/corral/plugins`
    // on both Windows and Unix so the restarted TUI/CLI automatically upgrades plugins.
    if let Some(plugins_src) = find_dir_in_dir(staged_dir, "plugins") {
        if let Some(plugins_dst) = resolve_bundled_plugins_share_dir(install_dir) {
            if let Some(parent) = plugins_dst.parent() {
                let _ = std::fs::create_dir_all(parent);
                let staging_plugins = parent.join(format!("plugins.new.{pid}.{nanos}"));
                if copy_dir_tree(&plugins_src, &staging_plugins).is_ok() {
                    let backup_plugins = parent.join(format!("plugins.old.{pid}.{nanos}"));
                    let had_old = plugins_dst.exists();
                    if had_old {
                        let _ = std::fs::rename(&plugins_dst, &backup_plugins);
                    }
                    if std::fs::rename(&staging_plugins, &plugins_dst).is_ok() {
                        if had_old {
                            let _ = std::fs::remove_dir_all(&backup_plugins);
                        }
                        installed.push(plugins_dst);
                    } else {
                        let _ = std::fs::remove_dir_all(&staging_plugins);
                        if had_old {
                            let _ = std::fs::rename(&backup_plugins, &plugins_dst);
                        }
                    }
                } else {
                    let _ = std::fs::remove_dir_all(&staging_plugins);
                }
            }
        }
    }

    cleanup_stale_old_binaries_in(install_dir);
    Ok(installed)
}

fn run_brew_upgrade(version: &str, install_dir: Option<&Path>) -> Result<(), String> {
    let ver = normalize_version(version);
    // Prefer sibling `corral` CLI if present so its brew retry & remote restart logic runs.
    let corral_bin = install_dir
        .map(|d| d.join("corral"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("corral"));
    if let Ok(status) = Command::new(&corral_bin)
        .args(["update", "--version", &ver])
        .status()
    {
        if status.success() {
            return Ok(());
        }
    }
    let status = Command::new("brew")
        .env_remove("HOMEBREW_NO_AUTO_UPDATE")
        .args(["upgrade", "x0c/tap/corral"])
        .status()
        .map_err(|e| format!("failed to run brew upgrade: {e}"))?;
    if !status.success() {
        return Err(format!(
            "brew upgrade exited with status {:?}",
            status.code()
        ));
    }
    Ok(())
}

/// Resolve the executable path to relaunch after a successful upgrade.
///
/// For Homebrew installs, `std::env::current_exe()` on macOS/Linux resolves symlinks into the
/// versioned Cellar directory (e.g. `/opt/homebrew/Cellar/corral/1.0.25/bin/corral-tui-rs`).
/// After `brew upgrade`, that old Cellar path still points to the old version (or was cleaned up),
/// so we resolve back to `<prefix>/bin/<name>` or `<prefix>/opt/<formula>/bin/<name>`.
pub fn resolve_relaunch_exe(plan: &UpgradeRestartPlan, original_exe: &Path) -> PathBuf {
    if plan.channel == "brew" {
        let components: Vec<std::path::Component<'_>> = original_exe.components().collect();
        for i in 0..components.len() {
            let is_cellar = matches!(
                components[i],
                std::path::Component::Normal(os) if os.to_string_lossy().eq_ignore_ascii_case("cellar")
            );
            // Expect: <prefix>/Cellar/<formula>/<version>/bin/<bin_name>
            if is_cellar && i + 4 < components.len() {
                let mut prefix = PathBuf::new();
                for c in &components[..i] {
                    prefix.push(c.as_os_str());
                }
                let formula = components[i + 1].as_os_str();
                let bin_name = components[components.len() - 1].as_os_str();

                let linked_bin = prefix.join("bin").join(bin_name);
                if linked_bin.exists() {
                    return linked_bin;
                }
                let opt_bin = prefix.join("opt").join(formula).join("bin").join(bin_name);
                if opt_bin.exists() {
                    return opt_bin;
                }
            }
        }
    }
    original_exe.to_path_buf()
}

pub fn perform_upgrade(plan: &UpgradeRestartPlan, target_exe: &Path) -> Result<(), String> {
    let ver = normalize_version(&plan.version);
    if plan.channel == "brew" {
        eprintln!("[corral] Upgrading to v{ver} via Homebrew...");
        return run_brew_upgrade(&ver, target_exe.parent());
    }

    let target = current_release_target()
        .ok_or_else(|| "automatic updates are not supported on this platform".to_string())?;
    let root = staging_root_dir();
    let staged_dir = if is_version_staged_in(&root, &ver, target) {
        eprintln!("[corral] Installing pre-downloaded v{ver}...");
        staged_version_dir(&root, &ver)
    } else {
        eprintln!("[corral] Downloading and verifying Corral v{ver} ({target})...");
        stage_update_into(&root, &ver, target, &release_download_base_url(&ver))?
    };

    apply_staged_dir(&staged_dir, target_exe)?;
    let _ = std::fs::remove_dir_all(&staged_dir);
    Ok(())
}

pub fn execute_upgrade_and_restart_for_exe(
    plan: &UpgradeRestartPlan,
    target_exe: &Path,
    args: &[String],
) {
    let ver = normalize_version(&plan.version);
    match perform_upgrade(plan, target_exe) {
        Ok(()) => {
            clear_update_error();
            let relaunch_target = resolve_relaunch_exe(plan, target_exe);
            eprintln!("[corral] Upgraded to v{ver}. Restarting...");
            relaunch_exe(&relaunch_target, args);
        }
        Err(err) => {
            record_update_error(&format!("upgrade to v{ver} failed: {err}"));
            eprintln!("[corral] Upgrade to v{ver} failed: {err}");
            eprintln!(
                "[corral] Error details saved to {}",
                last_update_error_path().display()
            );
            #[cfg(windows)]
            eprintln!(
                "[corral] Manual upgrade: irm https://raw.githubusercontent.com/{}/main/install.ps1 | iex",
                release_repo()
            );
            #[cfg(not(windows))]
            eprintln!(
                "[corral] Manual upgrade: curl -fsSL https://raw.githubusercontent.com/{}/main/install.sh | bash",
                release_repo()
            );
            let skip_pause = std::env::var("CORRAL_UPDATE_NO_PAUSE")
                .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"));
            if !skip_pause {
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
            relaunch_exe(target_exe, args);
        }
    }
}

pub fn execute_upgrade_and_restart(plan: &UpgradeRestartPlan) {
    // Capture the original executable path BEFORE any Windows in-place rename.
    let target_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[corral] Upgrade aborted: cannot resolve current executable path: {e}");
            return;
        }
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    execute_upgrade_and_restart_for_exe(plan, &target_exe, &args);
}

fn relaunch_exe(target_exe: &Path, args: &[String]) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = Command::new(target_exe).args(args).exec();
        eprintln!("[corral] Failed to restart {}: {err}", target_exe.display());
    }
    #[cfg(not(unix))]
    {
        if let Err(err) = Command::new(target_exe).args(args).status() {
            eprintln!("[corral] Failed to restart {}: {err}", target_exe.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "corral-updater-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn compares_semver_cleanly() {
        assert!(is_newer_version("1.0.19", "1.0.18"));
        assert!(is_newer_version("v1.1.0", "1.0.99"));
        assert!(!is_newer_version("1.0.18", "1.0.18"));
        assert!(!is_newer_version("1.0.17", "1.0.18"));
    }

    #[test]
    fn extracts_tag_from_github_release_redirect_url() {
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/corral-dev/corral-tui/releases/tag/v1.0.26"
            ),
            Some("1.0.26".to_string())
        );
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/corral-dev/corral-tui/releases/tag/v1.2.3?foo=bar"
            ),
            Some("1.2.3".to_string())
        );
        assert_eq!(
            extract_tag_from_release_url("https://github.com/corral-dev/corral-tui/releases"),
            None
        );
    }

    #[test]
    fn detect_install_channel_handles_windows_and_unix_paths() {
        assert_eq!(
            detect_install_channel_for(Path::new(
                r"C:\Users\dev\Corral\target\release\corral-tui-rs.exe"
            )),
            "dev"
        );
        assert_eq!(
            detect_install_channel_for(Path::new("/Users/dev/Corral/target/debug/corral-tui-rs")),
            "dev"
        );
        assert_eq!(
            detect_install_channel_for(Path::new(
                "/opt/homebrew/Cellar/corral/1.0.26/bin/corral-tui-rs"
            )),
            "brew"
        );
        assert_eq!(
            detect_install_channel_for(Path::new(
                r"C:\Users\alice\AppData\Local\Corral\bin\corral-tui-rs.exe"
            )),
            "script"
        );
    }

    #[test]
    fn parses_sha256sums_lines_and_rejects_invalid_entries() {
        let good = "a".repeat(64);
        let sums = format!(
            "# comment\n{good}  corral-1.0.26-x86_64-pc-windows-gnu.zip\n{} *corral-1.0.26-aarch64-apple-darwin.tar.gz\nshort corral-1.0.26-bad.zip\n",
            "B".repeat(64)
        );
        assert_eq!(
            parse_sha256sums(&sums, "corral-1.0.26-x86_64-pc-windows-gnu.zip"),
            Some(good)
        );
        assert_eq!(
            parse_sha256sums(&sums, "corral-1.0.26-aarch64-apple-darwin.tar.gz"),
            Some("b".repeat(64))
        );
        assert_eq!(parse_sha256sums(&sums, "corral-1.0.26-bad.zip"), None);
        assert_eq!(parse_sha256sums(&sums, "missing.zip"), None);
    }

    #[test]
    fn dismiss_state_persists_per_version_and_day() {
        let dir = unique_temp_dir("dismiss");
        let path = dir.join("update.json");
        assert!(!is_dismissed_today_at(&path, "1.0.19", "2026-12-06"));
        mark_dismissed_at(&path, "1.0.19", "2026-12-06");
        assert!(is_dismissed_today_at(&path, "1.0.19", "2026-12-06"));
        assert!(!is_dismissed_today_at(&path, "1.0.20", "2026-12-06"));
        assert!(!is_dismissed_today_at(&path, "1.0.19", "2026-12-07"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stages_verifies_and_applies_update_from_local_release_bundle() {
        let root = unique_temp_dir("e2e-stage-apply");
        let repo_dir = root.join("release");
        let payload_dir = root.join("payload");
        let staging_dir = root.join("staging");
        let install_dir = root.join("install");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&payload_dir).unwrap();
        std::fs::create_dir_all(&install_dir).unwrap();

        let target = "aarch64-apple-darwin";
        let version = "9.9.9";
        let archive_name = archive_name_for(version, target);
        std::fs::write(payload_dir.join("corral-tui-rs"), b"new-tui-binary-v9.9.9").unwrap();
        std::fs::write(payload_dir.join("corral-rs"), b"new-cli-binary-v9.9.9").unwrap();

        let archive_path = repo_dir.join(&archive_name);
        let tar_status = Command::new(tar_bin())
            .args(["-czf"])
            .arg(&archive_path)
            .arg("-C")
            .arg(&payload_dir)
            .args(["corral-tui-rs", "corral-rs"])
            .status()
            .unwrap();
        assert!(tar_status.success());

        let digest = sha256_file(&archive_path).unwrap();
        std::fs::write(
            repo_dir.join("SHA256SUMS"),
            format!("{digest}  {archive_name}\n"),
        )
        .unwrap();

        let base_url = format!("file://{}", repo_dir.display());
        assert!(!is_version_staged_in(&staging_dir, version, target));

        let staged = stage_update_into(&staging_dir, version, target, &base_url).unwrap();
        assert!(is_version_staged_in(&staging_dir, version, target));

        // Simulate existing older installation + leftover .old file.
        let installed_tui = install_dir.join("corral-tui-rs");
        std::fs::write(&installed_tui, b"old-tui-binary-v1.0.25").unwrap();
        std::fs::write(install_dir.join("corral-tui-rs.old.1234"), b"stale").unwrap();

        apply_staged_dir(&staged, &installed_tui).unwrap();

        assert_eq!(
            std::fs::read(&installed_tui).unwrap(),
            b"new-tui-binary-v9.9.9"
        );
        assert_eq!(
            std::fs::read(install_dir.join("corral-rs")).unwrap(),
            b"new-cli-binary-v9.9.9"
        );
        assert!(!install_dir.join("corral-tui-rs.old.1234").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_corrupted_archive_with_sha256_mismatch() {
        let root = unique_temp_dir("sha-mismatch");
        let repo_dir = root.join("release");
        let staging_dir = root.join("staging");
        std::fs::create_dir_all(&repo_dir).unwrap();

        let target = "x86_64-pc-windows-gnu";
        let version = "9.9.9";
        let archive_name = archive_name_for(version, target);
        std::fs::write(repo_dir.join(&archive_name), b"tampered-bytes").unwrap();
        std::fs::write(
            repo_dir.join("SHA256SUMS"),
            format!("{}  {archive_name}\n", "0".repeat(64)),
        )
        .unwrap();

        let base_url = format!("file://{}", repo_dir.display());
        let err = stage_update_into(&staging_dir, version, target, &base_url).unwrap_err();
        assert!(err.contains("SHA-256 mismatch"), "unexpected error: {err}");
        assert!(!is_version_staged_in(&staging_dir, version, target));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn applies_windows_bundle_replacing_existing_exe_and_cmd() {
        let root = unique_temp_dir("win-apply");
        let staged_dir = root.join("staged");
        let install_dir = root.join("bin");
        std::fs::create_dir_all(&staged_dir).unwrap();
        std::fs::create_dir_all(&install_dir).unwrap();

        std::fs::write(staged_dir.join("corral-tui-rs.exe"), b"MZ-new-1.0.26").unwrap();
        std::fs::write(
            staged_dir.join("corral.cmd"),
            b"@echo off\r\n\"%~dp0corral-tui-rs.exe\" %*\r\n",
        )
        .unwrap();

        let target_exe = install_dir.join("corral-tui-rs.exe");
        std::fs::write(&target_exe, b"MZ-old-1.0.25").unwrap();
        std::fs::write(install_dir.join("corral-tui-rs.exe.old"), b"stale").unwrap();
        std::fs::write(install_dir.join("psmux.exe"), b"keep-psmux").unwrap();

        apply_staged_dir(&staged_dir, &target_exe).unwrap();

        assert_eq!(std::fs::read(&target_exe).unwrap(), b"MZ-new-1.0.26");
        assert!(install_dir.join("corral.cmd").is_file());
        assert!(!install_dir.join("corral-tui-rs.exe.old").exists());
        assert_eq!(
            std::fs::read(install_dir.join("psmux.exe")).unwrap(),
            b"keep-psmux"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn applies_unix_bundle_syncs_bundled_plugins_to_share_dir() {
        let root = unique_temp_dir("unix-plugins-apply");
        let staged_dir = root.join("staged");
        let install_dir = root.join("prefix/bin");
        std::fs::create_dir_all(staged_dir.join("plugins/smartlist")).unwrap();
        std::fs::create_dir_all(&install_dir).unwrap();

        std::fs::write(staged_dir.join("corral-tui-rs"), b"new-tui").unwrap();
        std::fs::write(staged_dir.join("corral-rs"), b"new-cli").unwrap();
        std::fs::write(
            staged_dir.join("plugins/smartlist/plugin.json"),
            br#"{"name":"smartlist","version":"0.2.0"}"#,
        )
        .unwrap();

        let target_exe = install_dir.join("corral-tui-rs");
        std::fs::write(&target_exe, b"old-tui").unwrap();

        apply_staged_dir(&staged_dir, &target_exe).unwrap();

        let synced_manifest = root.join("prefix/share/corral/plugins/smartlist/plugin.json");
        assert!(
            synced_manifest.is_file(),
            "expected bundled plugins to be copied to {}",
            synced_manifest.display()
        );
        assert!(std::fs::read_to_string(&synced_manifest)
            .unwrap()
            .contains("0.2.0"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_staged_cli_matches_windows_gnu_target() {
        let root = unique_temp_dir("win-gnu-cli");
        std::fs::create_dir_all(&root).unwrap();
        let cli = root.join("corral.exe");
        std::fs::write(&cli, b"cli").unwrap();
        assert_eq!(
            find_staged_cli(&root, "x86_64-pc-windows-gnu"),
            Some(cli.clone())
        );
        assert_eq!(find_staged_cli(&root, "x86_64-pc-windows-msvc"), Some(cli));
        let _ = std::fs::remove_dir_all(&root);
    }
}
