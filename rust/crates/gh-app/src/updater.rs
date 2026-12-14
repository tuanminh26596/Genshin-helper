//! Seamless VS Code / T3 Code-style application updater & HoYoLAB map-dataset coordinator.
//!
//! Design & security invariants:
//! - Default `"auto"` mode: checks GitHub Releases ~3s after launch and every 6 hours while idle,
//!   silently pre-downloads & verifies the installer's SHA-256 digest in background, then offers
//!   instant 1-click **Restart to Update** (`/VERYSILENT`, ~2s, zero UAC when elevated) AND
//!   transparent **Install on Exit** (`/VERYSILENT /AUTOUPDATE=exit`) when the user quits.
//! - Game-safe: NEVER restarts the app while the user is playing Genshin Impact unless they
//!   explicitly click Restart/Install.
//! - Crash-loop & dev-safe: tracks install attempts in `%LOCALAPPDATA%\GenshinHelper\updates\updater_state.json`
//!   (stops automatic install retries after 2 failed attempts for the same version), and disables
//!   install-on-exit in `RuntimeMode::Dev` or `--no-tray` headless test runs.
//! - Fail-closed SHA-256 verification: refuses to download or launch any installer without a
//!   matching 64-char hex digest from `SHA256SUMS.txt`, and re-hashes the committed file on disk
//!   immediately before invoking `ShellExecuteW` (TOCTOU defense).

use crate::state::AppState;
use gh_core::atomic_io::{
    create_dir_all_no_reparse, ensure_no_reparse_in_path, is_reparse_or_symlink,
    open_file_no_follow_locked_read, open_file_no_follow_read, write_json_atomic,
};
use gh_core::config::VALID_APP_UPDATE_MODES;
use gh_core::i18n::{get_language, t};
use gh_core::paths::RuntimeMode;
use gh_core::sha256::sha256_reader;
use gh_core::{APP_VERSION, CoreError, CoreResult};
use gh_hud::toast::ToastKind;
use gh_net::hoyolab_sync::{
    HoyolabSyncClient, StartupUpdateOutcome, check_and_apply_startup_update,
};
use gh_net::update_check::{
    ConditionalUpdateCheck, DEFAULT_GITHUB_REPO, UpdateCheckClient, UpdateCheckConfig,
    UpdateCheckResult, VerifiedInstaller, cleanup_stale_update_files,
    is_allowed_release_page_url_for_repo, is_newer_version, is_safe_installer_filename,
    sha256_hex_ct_eq,
};
#[cfg(windows)]
use gh_win32::authenticode::verify_installer_handle_against_current_exe;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
#[cfg(windows)]
use windows::Win32::UI::Shell::ShellExecuteW;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
#[cfg(windows)]
use windows::core::{PCWSTR, w};

/// Maximum automatic install retries per target version before requiring manual action.
pub const MAX_AUTO_INSTALL_ATTEMPTS: u32 = 2;

/// Background periodic re-check interval while the app remains running in tray (6 hours).
pub const PERIODIC_UPDATE_CHECK_SECS: u64 = 6 * 3600;

const UPDATER_STATE_FILENAME: &str = "updater_state.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdatePhase {
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Verifying,
    ReadyToInstall,
    Installing,
    Error,
}

impl UpdatePhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Checking => "checking",
            Self::UpToDate => "up_to_date",
            Self::Available => "available",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::ReadyToInstall => "ready_to_install",
            Self::Installing => "installing",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallTrigger {
    /// User clicked Restart/Install Now: silent install + automatic elevated app relaunch.
    RestartNow,
    /// App is shutting down normally: silent install in background without relaunching.
    OnExit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedReleaseMeta {
    repo_scope: String,
    etag: String,
    release: UpdateCheckResult,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedUpdaterState {
    #[serde(default)]
    last_launched_version: String,
    #[serde(default)]
    pending_install_version: Option<String>,
    #[serde(default)]
    failed_attempts: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached_release: Option<CachedReleaseMeta>,
}

impl PersistedUpdaterState {
    fn path_in(updates_dir: &Path) -> PathBuf {
        updates_dir.join(UPDATER_STATE_FILENAME)
    }

    fn load_from(updates_dir: &Path) -> Self {
        const MAX_UPDATER_STATE_BYTES: usize = 128 * 1024;
        let p = Self::path_in(updates_dir);
        if ensure_no_reparse_in_path(&p).is_err() {
            return Self::default();
        }
        let Ok(file) = open_file_no_follow_read(&p) else {
            return Self::default();
        };
        let mut buf = Vec::new();
        if file
            .take((MAX_UPDATER_STATE_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .is_err()
            || buf.len() > MAX_UPDATER_STATE_BYTES
        {
            return Self::default();
        }
        serde_json::from_slice::<Self>(&buf).unwrap_or_default()
    }

    fn save_to(&self, updates_dir: &Path) {
        let _ = create_dir_all_no_reparse(updates_dir);
        let _ = write_json_atomic(&Self::path_in(updates_dir), self);
    }
}

#[derive(Debug, Clone, Default)]
pub struct MapDataUpdateState {
    pub phase: String,
    pub updated_maps: Vec<i32>,
    pub new_map_ids: Vec<i32>,
    pub teyvat_changed: bool,
    pub restart_recommended: bool,
    pub last_error: Option<String>,
    pub checked_at: Option<u64>,
}

impl MapDataUpdateState {
    fn new() -> Self {
        Self {
            phase: "idle".to_owned(),
            ..Default::default()
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "phase": self.phase,
            "updated_maps": self.updated_maps,
            "new_map_ids": self.new_map_ids,
            "teyvat_changed": self.teyvat_changed,
            "restart_recommended": self.restart_recommended,
            "error": self.last_error,
            "checked_at": self.checked_at,
        })
    }
}

type ShaCacheKey = (String, String, u64, String, Option<String>);

fn sha_cache_key_parts(
    latest_version: &str,
    asset: &gh_net::update_check::ReleaseAsset,
    sums_url: &str,
) -> ShaCacheKey {
    (
        latest_version.to_owned(),
        asset.name.clone(),
        asset.size,
        sums_url.to_owned(),
        asset.digest_sha256.clone(),
    )
}

fn sha_cache_key(res: &UpdateCheckResult) -> Option<ShaCacheKey> {
    let asset = res.installer_asset.as_ref()?;
    let sums_url = res.checksum_asset_url.as_deref()?;
    Some(sha_cache_key_parts(&res.latest_version, asset, sums_url))
}

#[derive(Debug, Clone)]
struct UpdaterInner {
    phase: UpdatePhase,
    latest_check: Option<UpdateCheckResult>,
    /// True when `latest_check` was rehydrated from user-writable `updater_state.json` after HTTP 304.
    /// EoP trust boundary: `%LOCALAPPDATA%\GenshinHelper\updates\updater_state.json` is user-writable
    /// while `GenshinHelper.exe` may run elevated from `Program Files`, so disk-cached metadata MUST
    /// NEVER be trusted for `expected_sha256`, download URLs, or local installer verification.
    latest_check_from_disk_cache: bool,
    /// Process-memory SHA-256 cache populated strictly from live HTTPS `SHA256SUMS.txt` fetches.
    session_sha_cache: BTreeMap<ShaCacheKey, String>,
    downloaded_bytes: u64,
    total_bytes: u64,
    verified_installer: Option<VerifiedInstaller>,
    last_error: Option<String>,
    checked_at: Option<u64>,
    just_updated_from: Option<String>,
    notified_ready_version: Option<String>,
    failed_attempts: BTreeMap<String, u32>,
    map_data: MapDataUpdateState,
}

impl Default for UpdaterInner {
    fn default() -> Self {
        Self {
            phase: UpdatePhase::Idle,
            latest_check: None,
            latest_check_from_disk_cache: false,
            session_sha_cache: BTreeMap::new(),
            downloaded_bytes: 0,
            total_bytes: 0,
            verified_installer: None,
            last_error: None,
            checked_at: None,
            just_updated_from: None,
            notified_ready_version: None,
            failed_attempts: BTreeMap::new(),
            map_data: MapDataUpdateState::new(),
        }
    }
}

pub struct AppUpdater {
    inner: Mutex<UpdaterInner>,
    persist_lock: Mutex<()>,
    #[cfg(test)]
    phase_cv: std::sync::Condvar,
    download_cancel: Arc<AtomicBool>,
    allow_install_on_exit: AtomicBool,
    client_config: UpdateCheckConfig,
    current_version: String,
}

impl Default for AppUpdater {
    fn default() -> Self {
        Self::new_from_env()
    }
}

impl AppUpdater {
    pub fn new_from_env() -> Self {
        let mut cfg = UpdateCheckConfig::default();
        if cfg!(any(debug_assertions, test)) {
            if let Ok(base) = std::env::var("GH_UPDATE_API_BASE")
                && !base.trim().is_empty()
            {
                cfg.api_base_url = base.trim().to_owned();
            }
            if let Ok(repo) = std::env::var("GH_UPDATE_REPO")
                && !repo.trim().is_empty()
            {
                cfg.repo = repo.trim().to_owned();
            }
        }
        Self::with_config(cfg, APP_VERSION.to_owned())
    }

    pub fn with_config(client_config: UpdateCheckConfig, current_version: String) -> Self {
        Self {
            inner: Mutex::new(UpdaterInner::default()),
            persist_lock: Mutex::new(()),
            #[cfg(test)]
            phase_cv: std::sync::Condvar::new(),
            download_cancel: Arc::new(AtomicBool::new(false)),
            allow_install_on_exit: AtomicBool::new(false),
            client_config,
            current_version,
        }
    }

    #[inline]
    fn notify_state_change(&self) {
        #[cfg(test)]
        self.phase_cv.notify_all();
    }

    #[cfg(test)]
    fn wait_for_inner<F: FnMut(&UpdaterInner) -> bool>(&self, timeout: Duration, mut pred: F) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while !pred(&g) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (next_g, _) = self
                .phase_cv
                .wait_timeout(g, remaining)
                .unwrap_or_else(|e| e.into_inner());
            g = next_g;
        }
        true
    }

    /// Enables transparent install-on-exit (only enabled in real Installed tray sessions,
    /// never in Dev mode or `--no-tray` automated tests).
    pub fn set_allow_install_on_exit(&self, allow: bool) {
        self.allow_install_on_exit.store(allow, Ordering::Release);
    }

    pub fn allows_install_on_exit(&self) -> bool {
        self.allow_install_on_exit.load(Ordering::Acquire)
    }

    pub fn client(&self) -> UpdateCheckClient {
        UpdateCheckClient::new(self.client_config.clone())
    }

    pub fn current_version(&self) -> &str {
        &self.current_version
    }

    pub fn phase(&self) -> UpdatePhase {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).phase
    }

    pub fn cancel_download(&self) {
        self.download_cancel.store(true, Ordering::Release);
    }

    /// Reconciles persisted updater state on startup:
    /// - Detects successful upgrade (`last_launched_version < current_version`), cleans old setup
    ///   files, and returns `Some(previous_version)` for the post-update celebration toast.
    /// - Detects failed/aborted previous install attempt (`pending_install_version > current_version`)
    ///   and increments its failure counter to guarantee zero crash-loops.
    pub fn reconcile_startup_state(&self, updates_dir: &Path) -> Option<String> {
        let cur = self.current_version.trim_start_matches(['v', 'V']).to_owned();
        let mut upgraded_from: Option<String> = None;
        let failed_attempts = {
            let _pg = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut persisted = PersistedUpdaterState::load_from(updates_dir);

            if !persisted.last_launched_version.is_empty()
                && is_newer_version(&persisted.last_launched_version, &cur)
            {
                upgraded_from = Some(
                    persisted
                        .last_launched_version
                        .trim_start_matches(['v', 'V'])
                        .to_owned(),
                );
                persisted.pending_install_version = None;
                persisted.failed_attempts.remove(&cur);
                persisted.last_launched_version = cur.clone();
                persisted.save_to(updates_dir);
                let _ = cleanup_stale_update_files(updates_dir, None);
            } else {
                let mut dirty = false;
                if let Some(pending) = persisted.pending_install_version.take() {
                    let pend_clean = pending.trim_start_matches(['v', 'V']).to_owned();
                    if is_newer_version(&cur, &pend_clean) {
                        let count = persisted.failed_attempts.entry(pend_clean).or_insert(0);
                        *count = count.saturating_add(1);
                    }
                    dirty = true;
                }
                if persisted.last_launched_version != cur {
                    persisted.last_launched_version = cur.clone();
                    dirty = true;
                }
                if dirty {
                    persisted.save_to(updates_dir);
                }
                cleanup_non_newer_installers(updates_dir, &cur);
            }
            persisted.failed_attempts
        };

        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.just_updated_from = upgraded_from.clone();
            g.failed_attempts = failed_attempts;
        }
        upgraded_from
    }

    fn record_install_attempt_on_disk(&self, updates_dir: &Path, target_version: &str) {
        let _pg = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut persisted = PersistedUpdaterState::load_from(updates_dir);
        let cur = self.current_version.trim_start_matches(['v', 'V']).to_owned();
        if persisted.last_launched_version.is_empty() {
            persisted.last_launched_version = cur;
        }
        persisted.pending_install_version = Some(
            target_version
                .trim_start_matches(['v', 'V'])
                .to_owned(),
        );
        persisted.save_to(updates_dir);
    }

    fn repo_scope_key(&self) -> String {
        format!(
            "{}|{}",
            self.client_config.api_base_url.trim_end_matches('/'),
            self.client_config.repo.trim()
        )
    }

    /// Loads persisted ETag + release metadata only if it matches the active repo/API scope and
    /// passes all structural/allowlist invariants. `expected_sha256` is always ignored/cleared.
    fn load_valid_cached_release(
        &self,
        updates_dir: &Path,
        client: &UpdateCheckClient,
    ) -> Option<CachedReleaseMeta> {
        let scope = self.repo_scope_key();
        let persisted = {
            let _pg = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
            PersistedUpdaterState::load_from(updates_dir)
        };
        let cached = persisted.cached_release?;
        let etag_trim = cached.etag.trim();
        let etag_valid = !etag_trim.is_empty()
            && etag_trim.len() <= 256
            && etag_trim.bytes().all(|b| (0x20..=0x7e).contains(&b));
        if cached.repo_scope != scope
            || !etag_valid
            || !client.is_valid_cached_result(&cached.release)
        {
            return None;
        }
        Some(cached)
    }

    /// Persists the GitHub release `ETag` and metadata (never persisting `expected_sha256`) so
    /// subsequent startups can issue lightweight `If-None-Match` checks.
    fn save_cached_release_on_disk(
        &self,
        updates_dir: &Path,
        etag: &str,
        result: &UpdateCheckResult,
    ) {
        let etag_clean = etag.trim();
        if etag_clean.is_empty() {
            return;
        }
        let mut sanitized = result.clone();
        sanitized.expected_sha256 = None;
        let scope = self.repo_scope_key();

        let _pg = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut persisted = PersistedUpdaterState::load_from(updates_dir);
        persisted.cached_release = Some(CachedReleaseMeta {
            repo_scope: scope,
            etag: etag_clean.to_owned(),
            release: sanitized,
        });
        persisted.save_to(updates_dir);
    }

    fn failed_attempts_for(&self, version: &str) -> u32 {
        let clean = version.trim_start_matches(['v', 'V']);
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .failed_attempts
            .get(clean)
            .copied()
            .unwrap_or(0)
    }

    pub fn record_map_data_outcome(&self, outcome: &StartupUpdateOutcome) {
        let now = unix_now_secs();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.map_data.checked_at = Some(now);
        g.map_data.last_error = None;
        match outcome {
            StartupUpdateOutcome::Disabled => {
                g.map_data.phase = "disabled".to_owned();
                g.map_data.updated_maps.clear();
                g.map_data.new_map_ids.clear();
                g.map_data.teyvat_changed = false;
            }
            StartupUpdateOutcome::UpToDate(_) => {
                g.map_data.phase = "up_to_date".to_owned();
                g.map_data.updated_maps.clear();
                g.map_data.new_map_ids.clear();
                g.map_data.teyvat_changed = false;
            }
            StartupUpdateOutcome::UpdateAvailable(res) => {
                g.map_data.phase = "update_available".to_owned();
                g.map_data.updated_maps = res.updated_maps.keys().copied().collect();
                g.map_data.new_map_ids = res.new_map_ids.clone();
                g.map_data.teyvat_changed = res.teyvat_changed;
            }
            StartupUpdateOutcome::Updated(res) => {
                g.map_data.phase = "updated".to_owned();
                g.map_data.updated_maps = res.updated_maps.keys().copied().collect();
                g.map_data.new_map_ids = res.new_map_ids.clone();
                g.map_data.teyvat_changed = res.teyvat_changed;
                g.map_data.restart_recommended = true;
            }
        }
    }

    pub fn record_map_data_phase(&self, phase: &str, err: Option<String>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.map_data.phase = phase.to_owned();
        g.map_data.last_error = err;
        if phase == "error" {
            g.map_data.checked_at = Some(unix_now_secs());
        }
    }

    /// Lightweight summary included in `GET /status` overrides.
    pub fn status_summary_json(&self, app_update_mode: &str) -> Value {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let has_update = g.latest_check.as_ref().is_some_and(|r| r.has_update);
        let latest_version = g
            .latest_check
            .as_ref()
            .map(|r| r.latest_version.trim_start_matches(['v', 'V']).to_owned());
        let can_one_click = can_one_click_from_check(g.latest_check.as_ref());
        let progress_pct = compute_progress_pct(g.downloaded_bytes, g.total_bytes, g.phase);
        let attempts = latest_version
            .as_deref()
            .and_then(|v| g.failed_attempts.get(v).copied())
            .unwrap_or(0);
        let auto_blocked = attempts >= MAX_AUTO_INSTALL_ATTEMPTS;
        let will_install_on_exit = g.phase == UpdatePhase::ReadyToInstall
            && app_update_mode.eq_ignore_ascii_case("auto")
            && self.allows_install_on_exit()
            && !auto_blocked;

        json!({
            "phase": g.phase.as_str(),
            "has_update": has_update,
            "latest_version": latest_version,
            "can_one_click": can_one_click,
            "verified_ready": g.verified_installer.is_some(),
            "progress_pct": progress_pct,
            "app_update_mode": app_update_mode,
            "auto_check_app_updates": !app_update_mode.eq_ignore_ascii_case("off"),
            "will_install_on_exit": will_install_on_exit,
            "auto_install_blocked": auto_blocked,
            "just_updated_from": g.just_updated_from,
            "map_data_phase": g.map_data.phase,
            "map_restart_recommended": g.map_data.restart_recommended,
        })
    }

    /// Full wire snapshot returned by `GET/POST /app_update` and broadcast in `APP_UPDATE_UPDATED`.
    pub fn snapshot_json(&self, app_update_mode: &str) -> Value {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let check = g.latest_check.as_ref();
        let has_update = check.is_some_and(|r| r.has_update);
        let latest_version = check
            .map(|r| r.latest_version.trim_start_matches(['v', 'V']).to_owned())
            .unwrap_or_default();
        let release_url = check
            .map(|r| r.release_url.clone())
            .filter(|u| is_allowed_release_page_url_for_repo(u, &self.client_config.repo, false))
            .unwrap_or_else(|| self.default_release_page_url());
        let release_name = check.map(|r| r.release_name.clone()).unwrap_or_default();
        let release_notes = check.map(|r| r.release_notes.clone()).unwrap_or_default();
        let published_at = check.map(|r| r.published_at.clone()).unwrap_or_default();
        let installer_name = check
            .and_then(|r| r.installer_asset.as_ref())
            .map(|a| a.name.clone());
        let installer_size = check
            .and_then(|r| r.installer_asset.as_ref())
            .map(|a| a.size)
            .unwrap_or(0);
        let expected_sha256 = check.and_then(|r| r.expected_sha256.clone());
        let checksum_present = check.is_some_and(|r| r.checksum_verified_present);
        let can_one_click = can_one_click_from_check(check);
        let progress_pct = compute_progress_pct(g.downloaded_bytes, g.total_bytes, g.phase);
        let attempts = if latest_version.is_empty() {
            0
        } else {
            g.failed_attempts.get(&latest_version).copied().unwrap_or(0)
        };
        let auto_blocked = attempts >= MAX_AUTO_INSTALL_ATTEMPTS;
        let will_install_on_exit = g.phase == UpdatePhase::ReadyToInstall
            && app_update_mode.eq_ignore_ascii_case("auto")
            && self.allows_install_on_exit()
            && !auto_blocked;

        json!({
            "ok": true,
            "phase": g.phase.as_str(),
            "current_version": self.current_version,
            "latest_version": latest_version,
            "has_update": has_update,
            "release_name": release_name,
            "release_notes": release_notes,
            "published_at": published_at,
            "release_url": release_url,
            "installer_name": installer_name,
            "installer_size": installer_size,
            "expected_sha256": expected_sha256,
            "checksum_present": checksum_present,
            "can_one_click": can_one_click,
            "downloaded_bytes": g.downloaded_bytes,
            "total_bytes": g.total_bytes,
            "progress_pct": progress_pct,
            "verified_ready": g.verified_installer.is_some(),
            "will_install_on_exit": will_install_on_exit,
            "auto_install_blocked": auto_blocked,
            "just_updated_from": g.just_updated_from,
            "error": g.last_error,
            "checked_at": g.checked_at,
            "app_update_mode": app_update_mode,
            "auto_check_app_updates": !app_update_mode.eq_ignore_ascii_case("off"),
            "map_data": g.map_data.to_json(),
        })
    }

    fn default_release_page_url(&self) -> String {
        let candidate = format!(
            "https://github.com/{}/releases",
            self.client_config.repo.trim()
        );
        if is_allowed_release_page_url_for_repo(&candidate, &self.client_config.repo, false) {
            candidate
        } else {
            format!("https://github.com/{DEFAULT_GITHUB_REPO}/releases")
        }
    }

    pub fn release_page_url(&self) -> String {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.latest_check
            .as_ref()
            .map(|r| r.release_url.clone())
            .filter(|u| is_allowed_release_page_url_for_repo(u, &self.client_config.repo, false))
            .unwrap_or_else(|| self.default_release_page_url())
    }
}

fn can_one_click_from_check(check: Option<&UpdateCheckResult>) -> bool {
    check.is_some_and(|r| r.has_update && r.installer_asset.is_some() && r.checksum_verified_present)
}

/// Only allow transparent install-on-exit when running an elevated Installed tray session so
/// quitting the app can silently run Inno Setup without ever triggering a surprise UAC prompt.
fn should_allow_install_on_exit(no_tray: bool, mode: RuntimeMode, is_elevated: bool) -> bool {
    !no_tray && mode == RuntimeMode::Installed && is_elevated
}

fn compute_progress_pct(downloaded: u64, total: u64, phase: UpdatePhase) -> u8 {
    match phase {
        UpdatePhase::ReadyToInstall | UpdatePhase::Installing | UpdatePhase::Verifying => 100,
        UpdatePhase::Downloading => downloaded
            .saturating_mul(100)
            .checked_div(total)
            .unwrap_or(0)
            .min(100) as u8,
        _ => 0,
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Keeps any cached setup `.exe` strictly newer than `current_version` while deleting stale setups & `.part.` files.
fn cleanup_non_newer_installers(updates_dir: &Path, current_version: &str) {
    let Ok(entries) = std::fs::read_dir(updates_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| !is_reparse_or_symlink(&m) && m.is_file())
        {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.') && name.contains(".part.") {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if is_safe_installer_filename(name) {
            let extracted_ver = name
                .strip_prefix("GenshinHelper-Setup-")
                .and_then(|rest| rest.strip_suffix(".exe"))
                .unwrap_or("");
            if !is_newer_version(current_version, extracted_ver) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn build_inno_update_arg_list(lang: &str, trigger: InstallTrigger) -> [&'static str; 6] {
    let inno_lang = if lang.eq_ignore_ascii_case("vi") {
        "/LANG=vietnamese"
    } else {
        "/LANG=english"
    };
    let mode = match trigger {
        InstallTrigger::RestartNow => "/AUTOUPDATE=1",
        InstallTrigger::OnExit => "/AUTOUPDATE=exit",
    };
    [
        "/VERYSILENT",
        "/SUPPRESSMSGBOXES",
        "/NORESTART",
        "/CLOSEAPPLICATIONS",
        mode,
        inno_lang,
    ]
}

/// Builds Inno Setup windowless `/VERYSILENT` CLI parameters localized to the active app language.
///
/// - `InstallTrigger::RestartNow` passes `/AUTOUPDATE=1` so Inno Setup relaunches `GenshinHelper.exe`.
/// - `InstallTrigger::OnExit` passes `/AUTOUPDATE=exit` so Inno Setup upgrades silently and stays closed.
pub fn build_inno_update_args(lang: &str, trigger: InstallTrigger) -> String {
    build_inno_update_arg_list(lang, trigger).join(" ")
}

fn system32_dir() -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows"));
    PathBuf::from(root).join("System32")
}

/// Locks `path` (`FILE_SHARE_READ`, non-reparse), re-computes its SHA-256 over the open handle,
/// rewinds, and verifies Authenticode via `WINTRUST_FILE_INFO.hFile` so the same verified image
/// stays immutable through hand-off to process creation or UAC elevation.
fn verify_verified_installer_locked(
    path: &Path,
    expected_sha256: &str,
) -> Result<std::fs::File, String> {
    ensure_no_reparse_in_path(path)
        .map_err(|e| format!("SHA-256 re-verification error: {e}"))?;
    let mut locked = open_file_no_follow_locked_read(path)
        .map_err(|e| format!("SHA-256 re-verification error: {e}"))?;
    let actual_sha = sha256_reader(&mut locked)
        .map_err(|e| format!("SHA-256 re-verification error: {e}"))?;
    if !sha256_hex_ct_eq(&actual_sha, expected_sha256) {
        return Err("SHA-256 re-verification failed before launch".to_owned());
    }
    locked
        .rewind()
        .map_err(|e| format!("SHA-256 re-verification error: {e}"))?;
    #[cfg(windows)]
    {
        verify_installer_handle_against_current_exe(path, &locked)
            .map_err(|e| format!("Authenticode verification failed before launch: {e}"))?;
        Ok(locked)
    }
    #[cfg(all(not(windows), test))]
    {
        let mut magic = [0u8; 2];
        if locked.read_exact(&mut magic).is_err() || &magic != b"MZ" {
            return Err(
                "Authenticode verification failed before launch: non-PE installer payload"
                    .to_owned(),
            );
        }
        locked
            .rewind()
            .map_err(|e| format!("SHA-256 re-verification error: {e}"))?;
        Ok(locked)
    }
    #[cfg(all(not(windows), not(test)))]
    {
        let _ = &locked;
        Err("Installer Authenticode verification is only supported on Windows".to_owned())
    }
}

/// Validates a verified installer on disk (locked handle SHA-256 + Authenticode) and launches Inno Setup.
fn spawn_verified_installer_exe(
    verified: &VerifiedInstaller,
    lang: &str,
    trigger: InstallTrigger,
) -> Result<(), String> {
    if !is_safe_installer_filename(&verified.filename) {
        return Err(format!("unsafe installer filename: {}", verified.filename));
    }
    if !verified.path.is_file() {
        return Err(format!(
            "verified installer missing on disk: {}",
            verified.path.display()
        ));
    }
    let locked = match verify_verified_installer_locked(&verified.path, &verified.sha256) {
        Ok(file) => file,
        Err(err) => {
            let _ = std::fs::remove_file(&verified.path);
            return Err(format!("{err}; removed file"));
        }
    };

    let cwd = system32_dir();
    let args_list = build_inno_update_arg_list(lang, trigger);
    if gh_platform::game_settings::is_process_elevated() {
        let mut child = Command::new(&verified.path)
            .args(args_list)
            .current_dir(&cwd)
            .spawn()
            .map_err(|e| format!("failed to launch elevated installer: {e}"))?;
        let _ = std::thread::Builder::new()
            .name("gh-installer-lock-hold".to_owned())
            .spawn(move || {
                let _ = child.wait();
                drop(locked);
            });
        return Ok(());
    }

    #[cfg(windows)]
    {
        let args = args_list.join(" ");
        let path_str = verified.path.to_string_lossy();
        let exe_w: Vec<u16> = path_str.encode_utf16().chain(std::iter::once(0)).collect();
        let args_w: Vec<u16> = args.encode_utf16().chain(std::iter::once(0)).collect();
        let cwd_w: Vec<u16> = cwd
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: All wide strings are NUL-terminated for the duration of `ShellExecuteW`, and
        // `locked` remains open across UAC elevation so `%LOCALAPPDATA%\updates` cannot be swapped mid-prompt.
        let res = unsafe {
            ShellExecuteW(
                None,
                w!("runas"),
                PCWSTR(exe_w.as_ptr()),
                PCWSTR(args_w.as_ptr()),
                PCWSTR(cwd_w.as_ptr()),
                SW_SHOWNORMAL,
            )
        };
        drop(locked);
        if (res.0 as isize) <= 32 {
            return Err(format!(
                "Windows declined or failed to start installer (ShellExecute code {})",
                res.0 as isize
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (args_list, verified, cwd, locked);
        Err("In-app Windows Inno Setup installer is not supported on Linux".to_owned())
    }
}

fn open_https_url_in_browser(url: &str, repo: &str) -> Result<(), String> {
    if !is_allowed_release_page_url_for_repo(url, repo, false) {
        return Err(format!("refused to open untrusted GitHub release URL: {url}"));
    }
    #[cfg(windows)]
    {
        let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is NUL-terminated for the duration of `ShellExecuteW`.
        let res = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        if (res.0 as isize) <= 32 {
            return Err(format!("failed to open browser URL (code {})", res.0 as isize));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to open browser URL: {e}"))
    }
}

impl AppState {
    fn current_app_update_mode(&self) -> String {
        self.config
            .read()
            .expect("config lock poisoned")
            .app_update_mode
            .clone()
    }

    pub fn broadcast_app_update_state(&self) {
        let mode = self.current_app_update_mode();
        let mut payload = self.updater.snapshot_json(&mode);
        if let Value::Object(ref mut map) = payload {
            map.insert("type".to_owned(), Value::String("APP_UPDATE_UPDATED".to_owned()));
        }
        self.server.broadcast(payload, false, false);
    }

    fn sync_tray_update_indicator(&self) {
        let (available_ver, ready) = {
            let g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
            let ver = g
                .latest_check
                .as_ref()
                .filter(|r| r.has_update)
                .map(|r| r.latest_version.clone());
            let ready = g.phase == UpdatePhase::ReadyToInstall && g.verified_installer.is_some();
            (ver, ready)
        };
        if let Some(tray) = self
            .tray
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            tray.set_update_status(available_ver.as_deref(), ready);
        }
    }

    /// Reconciles post-update state & spawns the cancellable startup + 6-hour background update loop.
    pub fn spawn_app_update_scheduler(
        self: &Arc<Self>,
        offline_mode: bool,
        no_tray: bool,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let allow_exit_install = should_allow_install_on_exit(
            no_tray,
            self.paths.mode,
            gh_platform::game_settings::is_process_elevated(),
        );
        self.updater.set_allow_install_on_exit(allow_exit_install);

        let updates_dir = self.paths.updates_dir();
        let upgraded_from = self.updater.reconcile_startup_state(&updates_dir);

        let st = Arc::clone(self);
        tokio::spawn(async move {
            if let Some(prev_ver) = upgraded_from {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(1600)) => {}
                    _ = shutdown_rx.changed() => { return; }
                }
                if *shutdown_rx.borrow() {
                    return;
                }
                let rect = st
                    .game_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .rect;
                let cur = st.updater.current_version().to_owned();
                tracing::info!("[AppUpdater] Completed upgrade v{prev_ver} -> v{cur}");
                st.hud_toast.show_toast(
                    &t("toast.update.completed_title", &[("current", &cur)]),
                    &t("toast.update.completed_detail", &[("prev", &prev_ver)]),
                    ToastKind::Success,
                    5500,
                    rect,
                );
                st.broadcast_app_update_state();
            }

            if offline_mode {
                return;
            }

            // Initial grace delay so startup hydration & HTTP bind complete smoothly.
            let mut next_wait = Duration::from_secs(3);
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(next_wait) => {}
                    res = shutdown_rx.changed() => {
                        if res.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
                if *shutdown_rx.borrow() {
                    break;
                }

                let mode = st.current_app_update_mode();
                let phase = st.updater.phase();
                if !mode.eq_ignore_ascii_case("off")
                    && !matches!(
                        phase,
                        UpdatePhase::Checking
                            | UpdatePhase::Downloading
                            | UpdatePhase::Verifying
                            | UpdatePhase::ReadyToInstall
                            | UpdatePhase::Installing
                    )
                {
                    let st_bg = Arc::clone(&st);
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = st_bg.run_app_update_check(false, true);
                    })
                    .await;
                }

                next_wait = Duration::from_secs(PERIODIC_UPDATE_CHECK_SECS);
            }
        })
    }

    /// Runs a GitHub Releases check synchronously and updates state, tray indicator, and broadcast.
    /// In `"auto"` mode, automatically pre-downloads & SHA-256-verifies eligible updates in background.
    pub fn run_app_update_check(
        self: &Arc<Self>,
        manual: bool,
        notify_if_available: bool,
    ) -> Result<UpdateCheckResult, String> {
        let rect = self
            .game_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rect;

        {
            let mut g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(
                g.phase,
                UpdatePhase::Checking
                    | UpdatePhase::Downloading
                    | UpdatePhase::Verifying
                    | UpdatePhase::Installing
            ) {
                if let Some(ref existing) = g.latest_check {
                    return Ok(existing.clone());
                }
                return Err("update operation already in progress".to_owned());
            }
            g.phase = UpdatePhase::Checking;
            g.last_error = None;
        }
        self.updater.notify_state_change();
        self.broadcast_app_update_state();

        if manual {
            self.hud_toast.show_toast(
                &t("app.name", &[]),
                &t("toast.update.checking", &[]),
                ToastKind::Info,
                2200,
                rect,
            );
        }

        let client = self.updater.client();
        let cur_ver = self.updater.current_version().to_owned();
        let updates_dir = self.paths.updates_dir();
        let valid_cached = self.updater.load_valid_cached_release(&updates_dir, &client);
        let cached_etag = valid_cached.as_ref().map(|c| c.etag.as_str());

        let outcome = client.check_latest_if_modified(&cur_ver, cached_etag);
        match outcome {
            Ok(cond) => {
                let (mut res, mut from_disk_cache) = match cond {
                    ConditionalUpdateCheck::NotModified => {
                        let Some(cached) = valid_cached else {
                            let err = "unexpected 304 Not Modified without cached metadata".to_owned();
                            let mut g =
                                self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
                            g.phase = if manual {
                                UpdatePhase::Error
                            } else {
                                UpdatePhase::Idle
                            };
                            if manual {
                                g.last_error = Some(err.clone());
                            }
                            g.checked_at = Some(unix_now_secs());
                            drop(g);
                            self.updater.notify_state_change();
                            self.broadcast_app_update_state();
                            return Err(err);
                        };
                        let mut rehydrated = cached.release;
                        rehydrated.current_version = cur_ver.trim().to_owned();
                        rehydrated.has_update =
                            is_newer_version(&cur_ver, &rehydrated.latest_version);
                        rehydrated.expected_sha256 = None;
                        rehydrated.checksum_verified_present = rehydrated.installer_asset.is_some()
                            && rehydrated.checksum_asset_url.is_some();
                        (rehydrated, true)
                    }
                    ConditionalUpdateCheck::Modified { result, etag } => {
                        if let Some(ref etag_val) = etag {
                            self.updater.save_cached_release_on_disk(
                                &updates_dir,
                                etag_val,
                                &result,
                            );
                        }
                        (*result, false)
                    }
                };

                // EoP guard: never verify a staged installer on disk against disk-cached metadata
                // from user-writable `%LOCALAPPDATA%`; force an unconditional HTTPS refresh first.
                if from_disk_cache
                    && res.has_update
                    && res.installer_asset.as_ref().is_some_and(|a| {
                        is_safe_installer_filename(&a.name) && updates_dir.join(&a.name).is_file()
                    })
                {
                    match client.check_latest_if_modified(&cur_ver, None) {
                        Ok(ConditionalUpdateCheck::Modified { result, etag }) => {
                            if let Some(ref etag_val) = etag {
                                self.updater.save_cached_release_on_disk(
                                    &updates_dir,
                                    etag_val,
                                    &result,
                                );
                            }
                            res = *result;
                            from_disk_cache = false;
                        }
                        Ok(ConditionalUpdateCheck::NotModified) => {}
                        Err(err) => {
                            tracing::debug!(
                                "[AppUpdater] Unconditional HTTPS refresh for staged installer failed: {err}"
                            );
                        }
                    }
                }

                // Lazily resolve SHA-256 only from process-memory cache or when a staged setup .exe
                // already exists on disk (never during normal startup / notify-only checks).
                if res.has_update
                    && !from_disk_cache
                    && let Some(cache_key) = sha_cache_key(&res)
                {
                    let cached_sha = self
                        .updater
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .session_sha_cache
                        .get(&cache_key)
                        .cloned();
                    if let Some(sha) = cached_sha {
                        res.expected_sha256 = Some(sha);
                    } else if let (Some(asset), Some(sums_url)) = (
                        res.installer_asset.as_ref(),
                        res.checksum_asset_url.as_deref(),
                    ) && is_safe_installer_filename(&asset.name)
                        && updates_dir.join(&asset.name).is_file()
                    {
                        match client.fetch_installer_sha256(
                            sums_url,
                            &asset.name,
                            asset.digest_sha256.as_deref(),
                        ) {
                            Ok(Some(sha)) => {
                                self.updater
                                    .inner
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .session_sha_cache
                                    .insert(cache_key, sha.clone());
                                res.expected_sha256 = Some(sha);
                            }
                            Ok(None) => {
                                res.checksum_verified_present = false;
                            }
                            Err(err) => {
                                tracing::debug!(
                                    "[AppUpdater] Deferred SHA256SUMS check for staged installer failed: {err}"
                                );
                            }
                        }
                    }
                }

                let latest = res.latest_version.trim_start_matches(['v', 'V']).to_owned();
                let cached_verified = if !from_disk_cache {
                    find_cached_verified_installer(&res, &updates_dir)
                } else {
                    None
                };
                let next_phase = if !res.has_update {
                    UpdatePhase::UpToDate
                } else if cached_verified.is_some() {
                    UpdatePhase::ReadyToInstall
                } else {
                    UpdatePhase::Available
                };

                {
                    let mut g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.phase = next_phase;
                    g.total_bytes = res.installer_asset.as_ref().map_or(0, |a| a.size);
                    g.downloaded_bytes = cached_verified.as_ref().map_or(0, |v| v.size_bytes);
                    g.verified_installer = cached_verified;
                    g.latest_check = Some(res.clone());
                    g.latest_check_from_disk_cache = from_disk_cache;
                    g.last_error = None;
                    g.checked_at = Some(unix_now_secs());
                }
                self.updater.notify_state_change();

                self.sync_tray_update_indicator();
                self.broadcast_app_update_state();

                let mode = self.current_app_update_mode();
                let auto_blocked =
                    self.updater.failed_attempts_for(&latest) >= MAX_AUTO_INSTALL_ATTEMPTS;

                if res.has_update {
                    tracing::info!(
                        "[AppUpdater] Newer release available: v{latest} (sha256_present={}, mode={mode}, ready={})",
                        res.checksum_verified_present,
                        next_phase == UpdatePhase::ReadyToInstall
                    );

                    if next_phase == UpdatePhase::ReadyToInstall {
                        if manual || notify_if_available {
                            self.notify_update_ready_once(&latest, manual);
                        }
                    } else if !manual
                        && mode.eq_ignore_ascii_case("auto")
                        && can_one_click_from_check(Some(&res))
                        && !auto_blocked
                    {
                        // Seamless VS Code / T3 Code background pre-download & SHA-256 verification.
                        let _ = self.start_verified_download(false, false, notify_if_available);
                    } else if manual || notify_if_available {
                        let detail = if res.checksum_verified_present {
                            t("toast.update.available_detail", &[("current", &cur_ver)])
                        } else {
                            t("toast.update.available_detail_no_sha", &[("current", &cur_ver)])
                        };
                        self.hud_toast.show_toast(
                            &t("toast.update.available_title", &[("latest", &latest)]),
                            &detail,
                            ToastKind::Success,
                            5500,
                            rect,
                        );
                    }
                } else if manual {
                    self.hud_toast.show_toast(
                        &t("toast.update.up_to_date_title", &[("current", &cur_ver)]),
                        &t("toast.update.up_to_date_detail", &[]),
                        ToastKind::Info,
                        3200,
                        rect,
                    );
                }

                Ok(res)
            }
            Err(err) => {
                {
                    let mut g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if manual {
                        g.phase = UpdatePhase::Error;
                        g.last_error = Some(err.clone());
                    } else {
                        g.phase = if g.latest_check.as_ref().is_some_and(|r| r.has_update) {
                            if g.verified_installer.is_some() {
                                UpdatePhase::ReadyToInstall
                            } else {
                                UpdatePhase::Available
                            }
                        } else {
                            UpdatePhase::Idle
                        };
                    }
                    g.checked_at = Some(unix_now_secs());
                }
                self.updater.notify_state_change();
                self.broadcast_app_update_state();

                if manual {
                    tracing::warn!("[AppUpdater] Manual check failed: {err}");
                    self.hud_toast.show_toast(
                        &t("toast.update.error_title", &[]),
                        &t("toast.update.error_detail", &[("error", &err)]),
                        ToastKind::Warning,
                        4200,
                        rect,
                    );
                } else {
                    tracing::debug!("[AppUpdater] Background check skipped/failed: {err}");
                }
                Err(err)
            }
        }
    }

    fn notify_update_ready_once(&self, latest: &str, force: bool) {
        let should_show = {
            let mut g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !force && g.notified_ready_version.as_deref() == Some(latest) {
                false
            } else {
                g.notified_ready_version = Some(latest.to_owned());
                true
            }
        };
        if should_show {
            let rect = self
                .game_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rect;
            self.hud_toast.show_toast(
                &t("toast.update.ready_title", &[("latest", latest)]),
                &t("toast.update.ready_detail", &[]),
                ToastKind::Success,
                5500,
                rect,
            );
        }
    }

    /// Starts streaming download + SHA-256 verification on a background thread.
    /// - If `auto_install` is true, immediately launches the verified Inno Setup installer once hashed.
    /// - If `notify_when_ready` is true (background pre-download), shows a single ready toast on completion.
    pub fn start_verified_download(
        self: &Arc<Self>,
        auto_install: bool,
        show_toasts: bool,
        notify_when_ready: bool,
    ) -> CoreResult<Value> {
        let (
            mut installer,
            mut expected_sha256,
            mut checksum_asset_url,
            mut latest_tag,
            mut latest_ver,
            from_disk_cache,
            already_ready,
        ) = {
            let mut g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(
                g.phase,
                UpdatePhase::Downloading | UpdatePhase::Verifying | UpdatePhase::Installing
            ) {
                let mode = self.current_app_update_mode();
                return Ok(self.updater.snapshot_json(&mode));
            }
            let Some(check) = g.latest_check.clone() else {
                return Err(CoreError::InvalidArgument(
                    "No update check result yet; check for updates first.".to_owned(),
                ));
            };
            if !check.has_update {
                return Err(CoreError::InvalidArgument(
                    "Application is already up to date.".to_owned(),
                ));
            }
            let Some(asset) = check.installer_asset.clone() else {
                return Err(CoreError::InvalidArgument(
                    "Release does not include a Windows Setup installer asset.".to_owned(),
                ));
            };
            if check.expected_sha256.is_none() && check.checksum_asset_url.is_none() {
                return Err(CoreError::InvalidArgument(
                    "Release is missing SHA256SUMS.txt digest; refusing unverified download (open GitHub Releases manually).".to_owned(),
                ));
            }

            let ready = if !g.latest_check_from_disk_cache
                && let Some(ref sha) = check.expected_sha256
            {
                g.verified_installer.clone().filter(|v| {
                    v.sha256.eq_ignore_ascii_case(sha)
                        && verify_verified_installer_locked(&v.path, sha).is_ok()
                })
            } else {
                None
            };
            if ready.is_none() {
                g.phase = UpdatePhase::Downloading;
                g.downloaded_bytes = 0;
                g.total_bytes = asset.size;
                g.last_error = None;
                g.verified_installer = None;
            }
            let tag = check.latest_version.clone();
            let ver = tag.trim_start_matches(['v', 'V']).to_owned();
            (
                asset,
                check.expected_sha256,
                check.checksum_asset_url,
                tag,
                ver,
                g.latest_check_from_disk_cache,
                ready,
            )
        };

        if already_ready.is_some() {
            if auto_install {
                return self.launch_verified_update_install(InstallTrigger::RestartNow, false);
            }
            let mode = self.current_app_update_mode();
            return Ok(self.updater.snapshot_json(&mode));
        }

        self.updater.download_cancel.store(false, Ordering::Release);
        self.updater.notify_state_change();
        self.broadcast_app_update_state();

        if show_toasts {
            let rect = self
                .game_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rect;
            self.hud_toast.show_toast(
                &t("toast.update.downloading_title", &[("latest", &latest_ver)]),
                &t("toast.update.downloading_detail", &[]),
                ToastKind::Info,
                4000,
                rect,
            );
        }

        let st = Arc::clone(self);
        let updates_dir = self.paths.updates_dir();
        let cancel_flag = Arc::clone(&self.updater.download_cancel);
        let client = self.updater.client();

        let _ = std::thread::Builder::new()
            .name("gh-app-update-dl".to_owned())
            .spawn(move || {
                enum DownloadStepOutcome {
                    UpToDate,
                    Verified(VerifiedInstaller),
                }

                let cur_ver = st.updater.current_version().to_owned();
                let dl_res = (|| -> Result<DownloadStepOutcome, String> {
                    if cancel_flag.load(Ordering::Acquire) {
                        return Err("download cancelled".to_owned());
                    }

                    // EoP guard: if metadata came from user-writable disk cache via HTTP 304,
                    // refresh unconditionally over HTTPS before fetching SHA256SUMS.txt or .exe.
                    if from_disk_cache {
                        let fresh = match client.check_latest_if_modified(&cur_ver, None)? {
                            ConditionalUpdateCheck::Modified { result, etag } => {
                                if let Some(ref etag_val) = etag {
                                    st.updater.save_cached_release_on_disk(
                                        &updates_dir,
                                        etag_val,
                                        &result,
                                    );
                                }
                                *result
                            }
                            ConditionalUpdateCheck::NotModified => {
                                return Err(
                                    "unexpected 304 Not Modified during unconditional refresh"
                                        .to_owned(),
                                );
                            }
                        };

                        if !fresh.has_update {
                            let total_b = fresh.installer_asset.as_ref().map_or(0, |a| a.size);
                            {
                                let mut g =
                                    st.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
                                g.latest_check = Some(fresh);
                                g.latest_check_from_disk_cache = false;
                                g.phase = UpdatePhase::UpToDate;
                                g.downloaded_bytes = 0;
                                g.total_bytes = total_b;
                                g.verified_installer = None;
                                g.last_error = None;
                                g.checked_at = Some(unix_now_secs());
                            }
                            st.updater.notify_state_change();
                            st.sync_tray_update_indicator();
                            st.broadcast_app_update_state();
                            return Ok(DownloadStepOutcome::UpToDate);
                        }

                        let fresh_asset = fresh.installer_asset.clone();
                        let fresh_sums_url = fresh.checksum_asset_url.clone();
                        let fresh_tag = fresh.latest_version.clone();
                        let fresh_total = fresh_asset.as_ref().map_or(0, |a| a.size);
                        {
                            let mut g =
                                st.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
                            g.latest_check = Some(fresh);
                            g.latest_check_from_disk_cache = false;
                            g.total_bytes = fresh_total;
                        }
                        st.broadcast_app_update_state();

                        let Some(fresh_asset) = fresh_asset else {
                            return Err(
                                "Release does not include a Windows Setup installer asset."
                                    .to_owned(),
                            );
                        };
                        let Some(fresh_sums_url) = fresh_sums_url else {
                            return Err(
                                "Release is missing SHA256SUMS.txt digest; refusing unverified download (open GitHub Releases manually).".to_owned(),
                            );
                        };
                        installer = fresh_asset;
                        checksum_asset_url = Some(fresh_sums_url);
                        latest_tag = fresh_tag;
                        latest_ver = latest_tag.trim_start_matches(['v', 'V']).to_owned();
                        expected_sha256 = None;
                    }

                    if cancel_flag.load(Ordering::Acquire) {
                        return Err("download cancelled".to_owned());
                    }

                    let resolved_sha = match expected_sha256 {
                        Some(sha) => {
                            if let Some(ref api_digest) = installer.digest_sha256
                                && !sha256_hex_ct_eq(&sha, api_digest)
                            {
                                return Err(
                                    "SHA-256 mismatch between SHA256SUMS.txt and GitHub release asset metadata"
                                        .to_owned(),
                                );
                            }
                            sha
                        }
                        None => {
                            let Some(ref sums_url) = checksum_asset_url else {
                                return Err(
                                    "Release is missing SHA256SUMS.txt digest; refusing unverified download (open GitHub Releases manually).".to_owned(),
                                );
                            };
                            let cache_key = sha_cache_key_parts(&latest_tag, &installer, sums_url);
                            let cached_sha = st
                                .updater
                                .inner
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .session_sha_cache
                                .get(&cache_key)
                                .cloned();
                            if let Some(sha) = cached_sha {
                                if let Some(ref api_digest) = installer.digest_sha256
                                    && !sha256_hex_ct_eq(&sha, api_digest)
                                {
                                    return Err(
                                        "SHA-256 mismatch between SHA256SUMS.txt and GitHub release asset metadata"
                                            .to_owned(),
                                    );
                                }
                                let mut g =
                                    st.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(ref mut cur_check) = g.latest_check
                                    && cur_check.latest_version == latest_tag
                                {
                                    cur_check.expected_sha256 = Some(sha.clone());
                                    cur_check.checksum_verified_present = true;
                                }
                                sha
                            } else {
                                match client.fetch_installer_sha256(
                                    sums_url,
                                    &installer.name,
                                    installer.digest_sha256.as_deref(),
                                )? {
                                    Some(sha) => {
                                        let mut g = st
                                            .updater
                                            .inner
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        g.session_sha_cache.insert(cache_key, sha.clone());
                                        if let Some(ref mut cur_check) = g.latest_check
                                            && cur_check.latest_version == latest_tag
                                        {
                                            cur_check.expected_sha256 = Some(sha.clone());
                                            cur_check.checksum_verified_present = true;
                                        }
                                        sha
                                    }
                                    None => {
                                        let mut g = st
                                            .updater
                                            .inner
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        if let Some(ref mut cur_check) = g.latest_check
                                            && cur_check.latest_version == latest_tag
                                        {
                                            cur_check.checksum_verified_present = false;
                                        }
                                        return Err(format!(
                                            "SHA256SUMS.txt does not contain a checksum entry for {}",
                                            installer.name
                                        ));
                                    }
                                }
                            }
                        }
                    };

                    let st_prog = Arc::clone(&st);
                    let mut last_emit = Instant::now()
                        .checked_sub(Duration::from_secs(1))
                        .unwrap_or_else(Instant::now);
                    let verified = client.download_verified_installer(
                        &installer,
                        &resolved_sha,
                        &updates_dir,
                        Some(Arc::clone(&cancel_flag)),
                        move |dl, tot| {
                            {
                                let mut g = st_prog
                                    .updater
                                    .inner
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                g.downloaded_bytes = dl;
                                if tot > 0 {
                                    g.total_bytes = tot;
                                }
                                if tot > 0 && dl >= tot {
                                    g.phase = UpdatePhase::Verifying;
                                }
                            }
                            if last_emit.elapsed() >= Duration::from_millis(180)
                                || (tot > 0 && dl >= tot)
                            {
                                last_emit = Instant::now();
                                st_prog.broadcast_app_update_state();
                            }
                        },
                    )?;

                    if let Err(sig_err) =
                        verify_verified_installer_locked(&verified.path, &verified.sha256)
                    {
                        let _ = std::fs::remove_file(&verified.path);
                        return Err(sig_err);
                    }
                    Ok(DownloadStepOutcome::Verified(verified))
                })();

                match dl_res {
                    Ok(DownloadStepOutcome::UpToDate) => {}
                    Ok(DownloadStepOutcome::Verified(verified)) => {
                        let _ = cleanup_stale_update_files(&updates_dir, Some(&verified.filename));
                        tracing::info!(
                            "[AppUpdater] Verified installer ready: {} (sha256={}, cached={})",
                            verified.path.display(),
                            verified.sha256,
                            verified.reused_cached
                        );
                        {
                            let mut g = st
                                .updater
                                .inner
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            g.phase = UpdatePhase::ReadyToInstall;
                            g.downloaded_bytes = verified.size_bytes;
                            g.total_bytes = verified.size_bytes;
                            g.verified_installer = Some(verified);
                            g.last_error = None;
                        }
                        st.updater.notify_state_change();
                        st.sync_tray_update_indicator();
                        st.broadcast_app_update_state();

                        if auto_install {
                            if let Err(err) =
                                st.launch_verified_update_install(InstallTrigger::RestartNow, false)
                            {
                                tracing::error!("[AppUpdater] Installer launch failed: {err}");
                            }
                        } else if notify_when_ready {
                            st.notify_update_ready_once(&latest_ver, false);
                        }
                    }
                    Err(err) => {
                        let was_cancelled = cancel_flag.load(Ordering::Acquire);
                        let is_background_silent = !auto_install && !show_toasts;
                        {
                            let mut g = st
                                .updater
                                .inner
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if was_cancelled || is_background_silent {
                                g.phase = UpdatePhase::Available;
                                g.downloaded_bytes = 0;
                                g.last_error = if was_cancelled { None } else { Some(err.clone()) };
                            } else {
                                g.phase = UpdatePhase::Error;
                                g.last_error = Some(err.clone());
                            }
                        }
                        st.updater.notify_state_change();
                        st.sync_tray_update_indicator();
                        st.broadcast_app_update_state();
                        if !was_cancelled && show_toasts {
                            let rect = st
                                .game_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .rect;
                            st.hud_toast.show_toast(
                                &t("toast.update.error_title", &[]),
                                &t("toast.update.error_detail", &[("error", &err)]),
                                ToastKind::Warning,
                                4500,
                                rect,
                            );
                        } else if !was_cancelled {
                            tracing::debug!("[AppUpdater] Background pre-download failed: {err}");
                        }
                    }
                }
            });

        let mode = self.current_app_update_mode();
        Ok(self.updater.snapshot_json(&mode))
    }

    /// Re-verifies the downloaded installer SHA-256 on disk, persists an attempt marker, launches
    /// Inno Setup in windowless `/VERYSILENT` mode (unless `dry_run`), and schedules graceful app exit
    /// when triggered via `InstallTrigger::RestartNow`.
    pub fn launch_verified_update_install(
        &self,
        trigger: InstallTrigger,
        dry_run: bool,
    ) -> CoreResult<Value> {
        let (verified, latest_ver) = {
            let g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.phase == UpdatePhase::Installing {
                let mode = self.current_app_update_mode();
                return Ok(self.updater.snapshot_json(&mode));
            }
            let Some(v) = g.verified_installer.clone() else {
                return Err(CoreError::InvalidArgument(
                    "No SHA-256-verified installer is ready to install.".to_owned(),
                ));
            };
            let ver = g
                .latest_check
                .as_ref()
                .map(|r| r.latest_version.trim_start_matches(['v', 'V']).to_owned())
                .unwrap_or_default();
            (v, ver)
        };

        let updates_dir = self.paths.updates_dir();
        let lang = get_language();
        if dry_run {
            if let Err(msg) = verify_verified_installer_locked(&verified.path, &verified.sha256) {
                let _ = std::fs::remove_file(&verified.path);
                let mut g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
                g.phase = UpdatePhase::Error;
                g.verified_installer = None;
                g.last_error = Some(msg.clone());
                drop(g);
                self.updater.notify_state_change();
                return Err(CoreError::InvalidData(msg));
            }
            if !latest_ver.is_empty() {
                self.updater
                    .record_install_attempt_on_disk(&updates_dir, &latest_ver);
            }
        } else {
            if !latest_ver.is_empty() {
                self.updater
                    .record_install_attempt_on_disk(&updates_dir, &latest_ver);
            }
            if let Err(err) = spawn_verified_installer_exe(&verified, &lang, trigger) {
                {
                    let mut g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.phase = UpdatePhase::Error;
                    g.last_error = Some(err.clone());
                }
                self.updater.notify_state_change();
                self.broadcast_app_update_state();
                return Err(CoreError::Sync(err));
            }
        }

        {
            let mut g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.phase = UpdatePhase::Installing;
            g.last_error = None;
        }
        self.updater.notify_state_change();
        self.broadcast_app_update_state();

        if trigger == InstallTrigger::RestartNow {
            let rect = self
                .game_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rect;
            self.hud_toast.show_toast(
                &t("toast.update.installing_title", &[("latest", &latest_ver)]),
                &t("toast.update.installing_detail", &[]),
                ToastKind::Success,
                4000,
                rect,
            );

            if !dry_run {
                let stop_tx = self.stop_tx.clone();
                let _ = std::thread::Builder::new()
                    .name("gh-update-shutdown".to_owned())
                    .spawn(move || {
                        // Allow HTTP 200 response & APP_UPDATE_UPDATED broadcast to flush before exit.
                        std::thread::sleep(Duration::from_millis(450));
                        let _ = stop_tx.send(true);
                    });
            }
        }

        let mode = self.current_app_update_mode();
        Ok(self.updater.snapshot_json(&mode))
    }

    /// Invoked during graceful shutdown in `main.rs` after HTTP server, tray, and mutex are released.
    /// Applies a pre-downloaded, SHA-256-verified update silently (`/AUTOUPDATE=exit`, no relaunch)
    /// when `app_update_mode == "auto"` in a real elevated Installed session and under the crash-loop cap.
    /// Non-elevated sessions skip automatic install-on-exit so quitting never pops a surprise UAC prompt.
    pub fn apply_pending_update_on_exit(&self, dry_run: bool) -> bool {
        if !dry_run
            && (!self.updater.allows_install_on_exit()
                || !gh_platform::game_settings::is_process_elevated())
        {
            return false;
        }
        if !self.current_app_update_mode().eq_ignore_ascii_case("auto") {
            return false;
        }
        let target_ver = {
            let g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.phase != UpdatePhase::ReadyToInstall || g.verified_installer.is_none() {
                return false;
            }
            let ver = g
                .latest_check
                .as_ref()
                .map(|r| r.latest_version.trim_start_matches(['v', 'V']).to_owned())
                .unwrap_or_default();
            if ver.is_empty() {
                return false;
            }
            let attempts = g.failed_attempts.get(&ver).copied().unwrap_or(0);
            if attempts >= MAX_AUTO_INSTALL_ATTEMPTS {
                tracing::warn!(
                    "[AppUpdater] Skipping auto install-on-exit for v{ver} (previous failed attempts={attempts})"
                );
                return false;
            }
            ver
        };

        tracing::info!(
            "[AppUpdater] Applying pre-verified update v{target_ver} silently on exit..."
        );
        match self.launch_verified_update_install(InstallTrigger::OnExit, dry_run) {
            Ok(_) => true,
            Err(err) => {
                tracing::warn!("[AppUpdater] Install-on-exit skipped: {err}");
                false
            }
        }
    }

    /// Handles System Tray "Check for Updates / Restart to Update" clicks cleanly.
    pub fn handle_tray_update_click(self: &Arc<Self>) {
        let (phase, can_one_click, has_update, release_url) = {
            let g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
            (
                g.phase,
                can_one_click_from_check(g.latest_check.as_ref()),
                g.latest_check.as_ref().is_some_and(|r| r.has_update),
                self.updater.release_page_url(),
            )
        };

        match phase {
            UpdatePhase::Checking
            | UpdatePhase::Downloading
            | UpdatePhase::Verifying
            | UpdatePhase::Installing => {}
            UpdatePhase::ReadyToInstall => {
                if let Err(err) =
                    self.launch_verified_update_install(InstallTrigger::RestartNow, false)
                {
                    tracing::warn!("[TrayUpdate] Install launch failed: {err}");
                }
            }
            UpdatePhase::Available if has_update && can_one_click => {
                if let Err(err) = self.start_verified_download(true, true, false) {
                    tracing::warn!("[TrayUpdate] Verified download failed to start: {err}");
                }
            }
            UpdatePhase::Available if has_update => {
                let _ = open_https_url_in_browser(&release_url, &self.updater.client_config.repo);
            }
            _ => {
                let _ = self.run_app_update_check(true, true);
            }
        }
    }

    /// Triggers a manual HoYoLAB map dataset check + atomic download in background.
    pub fn start_manual_map_data_sync(self: &Arc<Self>) -> Value {
        let already_busy = {
            let mut g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(g.map_data.phase.as_str(), "checking" | "updating") {
                true
            } else {
                g.map_data.phase = "checking".to_owned();
                g.map_data.last_error = None;
                false
            }
        };
        if already_busy {
            let mode = self.current_app_update_mode();
            return self.updater.snapshot_json(&mode);
        }
        self.broadcast_app_update_state();

        let st = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("gh-manual-map-sync".to_owned())
            .spawn(move || {
                let mut sync_cfg = st
                    .config
                    .read()
                    .expect("config lock poisoned")
                    .hoyolab_sync
                    .clone();
                sync_cfg.auto_check_on_startup = true;
                sync_cfg.auto_update_mode = "auto_download".to_owned();

                let mut local_vers: BTreeMap<i32, String> = BTreeMap::new();
                for (&mid, meta) in &st.maps_db.maps {
                    if let Some(ref d2) = meta.detail_v2
                        && !d2.map_version.trim().is_empty()
                    {
                        local_vers.insert(mid, d2.map_version.clone());
                    }
                }

                let runner = HoyolabSyncClient::new();
                match check_and_apply_startup_update(&runner, &st.paths, &sync_cfg, &local_vers) {
                    Ok(outcome) => {
                        st.handle_map_data_update_outcome(&outcome, true);
                    }
                    Err(e) => {
                        tracing::warn!("[MapDataSync] Manual sync failed: {e}");
                        st.updater
                            .record_map_data_phase("error", Some(e.to_string()));
                        st.broadcast_app_update_state();
                    }
                }
            });

        let mode = self.current_app_update_mode();
        self.updater.snapshot_json(&mode)
    }

    /// Records a HoYoLAB map dataset outcome (startup or manual), broadcasts it, and shows a toast
    /// when new map data was downloaded or is available.
    pub fn handle_map_data_update_outcome(
        &self,
        outcome: &StartupUpdateOutcome,
        from_manual: bool,
    ) {
        self.updater.record_map_data_outcome(outcome);
        self.broadcast_app_update_state();

        let rect = self
            .game_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rect;

        match outcome {
            StartupUpdateOutcome::UpdateAvailable(res) => {
                let count = (res.updated_maps.len() + res.new_map_ids.len()).max(1);
                let count_s = count.to_string();
                self.hud_toast.show_toast(
                    &t("toast.map_update.available_title", &[]),
                    &t("toast.map_update.available_detail", &[("count", &count_s)]),
                    ToastKind::Info,
                    4800,
                    rect,
                );
            }
            StartupUpdateOutcome::Updated(res) => {
                let count = (res.updated_maps.len() + res.new_map_ids.len()).max(1);
                let count_s = count.to_string();
                self.hud_toast.show_toast(
                    &t("toast.map_update.updated_title", &[]),
                    &t("toast.map_update.updated_detail", &[("count", &count_s)]),
                    ToastKind::Success,
                    5000,
                    rect,
                );
            }
            StartupUpdateOutcome::UpToDate(_) if from_manual => {
                tracing::info!("[MapDataSync] HoYoLAB map dataset is already up to date.");
            }
            _ => {}
        }
    }

    /// Handles `GET/POST /app_update` actions from the Extension Popup and tests.
    pub fn handle_app_update_command(self: &Arc<Self>, payload: &Value) -> CoreResult<Value> {
        let req = payload.as_object().cloned().unwrap_or_default();
        let action = req
            .get("action")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "status".to_owned());

        match action.as_str() {
            "status" => {
                let mode = self.current_app_update_mode();
                Ok(self.updater.snapshot_json(&mode))
            }
            "check" => {
                let show_toast = req
                    .get("show_toast")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let _ = self.run_app_update_check(show_toast, false);
                let mode = self.current_app_update_mode();
                Ok(self.updater.snapshot_json(&mode))
            }
            "download" | "download_and_install" => {
                let auto_install = action == "download_and_install"
                    || req
                        .get("auto_install")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                let show_toasts = req
                    .get("show_toast")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.start_verified_download(auto_install, show_toasts, false)
            }
            "install" => {
                let dry_run = req.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
                self.launch_verified_update_install(InstallTrigger::RestartNow, dry_run)
            }
            "cancel" => {
                self.updater.cancel_download();
                let mode = self.current_app_update_mode();
                Ok(self.updater.snapshot_json(&mode))
            }
            "open_release" => {
                let url = self.updater.release_page_url();
                open_https_url_in_browser(&url, &self.updater.client_config.repo)
                    .map_err(CoreError::Sync)?;
                Ok(json!({ "ok": true, "url": url }))
            }
            "set_mode" | "set_auto_check" => {
                let next_mode = if let Some(m) = req
                    .get("mode")
                    .or_else(|| req.get("app_update_mode"))
                    .and_then(Value::as_str)
                {
                    let norm = m.trim().to_ascii_lowercase();
                    if VALID_APP_UPDATE_MODES.contains(&norm.as_str()) {
                        norm
                    } else {
                        return Err(CoreError::InvalidArgument(format!(
                            "Invalid app_update_mode: {m}"
                        )));
                    }
                } else {
                    let enabled = req
                        .get("enabled")
                        .or_else(|| req.get("auto_check_app_updates"))
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    if enabled {
                        "notify".to_owned()
                    } else {
                        "off".to_owned()
                    }
                };

                let _ = self.mutate_and_save_config(|cfg| {
                    cfg.app_update_mode = next_mode.clone();
                    cfg.auto_check_app_updates = next_mode != "off";
                });
                self.broadcast_app_update_state();

                // If the user switched to `"auto"` while an eligible update is already known,
                // start silent pre-download right away so Restart-to-Update becomes instant.
                if next_mode == "auto" {
                    let can_predl = {
                        let g = self.updater.inner.lock().unwrap_or_else(|e| e.into_inner());
                        g.phase == UpdatePhase::Available
                            && can_one_click_from_check(g.latest_check.as_ref())
                    };
                    if can_predl {
                        let _ = self.start_verified_download(false, false, false);
                    }
                }
                Ok(self.updater.snapshot_json(&next_mode))
            }
            "sync_map_data" => Ok(self.start_manual_map_data_sync()),
            other => Err(CoreError::InvalidArgument(format!(
                "Unknown app_update action: {other}"
            ))),
        }
    }
}

fn find_cached_verified_installer(
    res: &UpdateCheckResult,
    updates_dir: &Path,
) -> Option<VerifiedInstaller> {
    if !res.has_update {
        return None;
    }
    let asset = res.installer_asset.as_ref()?;
    let expected = res.expected_sha256.as_deref()?;
    if !is_safe_installer_filename(&asset.name) {
        return None;
    }
    let path = updates_dir.join(&asset.name);
    if let Ok(locked) = verify_verified_installer_locked(&path, expected) {
        let size_bytes = locked.metadata().map(|m| m.len()).unwrap_or(asset.size);
        return Some(VerifiedInstaller {
            path,
            filename: asset.name.clone(),
            size_bytes,
            sha256: expected.to_ascii_lowercase(),
            reused_cached: true,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::make_test_state_with_db;
    use gh_net::update_check::sha256_hex;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_root(label: &str) -> std::path::PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "gh_app_updater_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn build_inno_update_args_distinguishes_restart_vs_exit_and_language() {
        let vi_restart = build_inno_update_args("vi", InstallTrigger::RestartNow);
        assert!(vi_restart.contains("/VERYSILENT"));
        assert!(vi_restart.contains("/AUTOUPDATE=1"));
        assert!(vi_restart.contains("/LANG=vietnamese"));

        let en_exit = build_inno_update_args("en", InstallTrigger::OnExit);
        assert!(en_exit.contains("/VERYSILENT"));
        assert!(en_exit.contains("/AUTOUPDATE=exit"));
        assert!(en_exit.contains("/LANG=english"));
    }

    #[test]
    fn startup_reconciliation_detects_upgrade_and_enforces_crash_loop_guard() {
        let root = temp_root("reconcile");
        let updates_dir = root.join("updates");
        std::fs::create_dir_all(&updates_dir).unwrap();

        // 1. Simulate previous v5.7.0 launching an upgrade to v5.8.0 that succeeded
        PersistedUpdaterState {
            last_launched_version: "5.7.0".to_owned(),
            pending_install_version: Some("5.8.0".to_owned()),
            failed_attempts: BTreeMap::from([("5.8.0".to_owned(), 1)]),
            cached_release: None,
        }
        .save_to(&updates_dir);
        std::fs::write(updates_dir.join("GenshinHelper-Setup-v5.8.0.exe"), b"old").unwrap();

        let up_new = AppUpdater::with_config(UpdateCheckConfig::default(), "5.8.0".to_owned());
        let prev = up_new.reconcile_startup_state(&updates_dir);
        assert_eq!(prev.as_deref(), Some("5.7.0"));
        assert!(!updates_dir.join("GenshinHelper-Setup-v5.8.0.exe").exists());
        assert_eq!(up_new.failed_attempts_for("5.8.0"), 0);

        // 2. Simulate two failed/aborted install attempts for v5.9.0 while staying on v5.8.0
        for expected_count in 1..=2 {
            up_new.record_install_attempt_on_disk(&updates_dir, "5.9.0");
            let up_retry =
                AppUpdater::with_config(UpdateCheckConfig::default(), "5.8.0".to_owned());
            assert_eq!(up_retry.reconcile_startup_state(&updates_dir), None);
            assert_eq!(up_retry.failed_attempts_for("5.9.0"), expected_count);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Minimal spec-compliant 1024-byte unsigned PE32+ (AMD64) executable for fast
    /// `WinVerifyTrust` acceptance tests without reading/hashing the ~32 MB test binary.
    fn build_minimal_pe_exe() -> Vec<u8> {
        let mut pe = vec![0u8; 0x400];
        pe[0x00..0x02].copy_from_slice(b"MZ");
        pe[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());

        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        // COFF Header (20 bytes @ 0x84)
        pe[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes()); // Machine: AMD64
        pe[0x86..0x88].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections
        pe[0x94..0x96].copy_from_slice(&0x00F0u16.to_le_bytes()); // SizeOfOptionalHeader
        pe[0x96..0x98].copy_from_slice(&0x0022u16.to_le_bytes()); // Characteristics: EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE

        // PE32+ Optional Header (240 bytes @ 0x98..0x188)
        pe[0x98..0x9A].copy_from_slice(&0x020Bu16.to_le_bytes()); // Magic: PE32+
        pe[0x9A] = 14; // MajorLinkerVersion
        pe[0x9C..0xA0].copy_from_slice(&0x0200u32.to_le_bytes()); // SizeOfCode
        pe[0xA8..0xAC].copy_from_slice(&0x1000u32.to_le_bytes()); // AddressOfEntryPoint
        pe[0xAC..0xB0].copy_from_slice(&0x1000u32.to_le_bytes()); // BaseOfCode
        pe[0xB0..0xB8].copy_from_slice(&0x0000_0001_4000_0000u64.to_le_bytes()); // ImageBase
        pe[0xB8..0xBC].copy_from_slice(&0x1000u32.to_le_bytes()); // SectionAlignment
        pe[0xBC..0xC0].copy_from_slice(&0x0200u32.to_le_bytes()); // FileAlignment
        pe[0xC0..0xC2].copy_from_slice(&6u16.to_le_bytes()); // MajorOperatingSystemVersion
        pe[0xC8..0xCA].copy_from_slice(&6u16.to_le_bytes()); // MajorSubsystemVersion
        pe[0xD0..0xD4].copy_from_slice(&0x2000u32.to_le_bytes()); // SizeOfImage
        pe[0xD4..0xD8].copy_from_slice(&0x0200u32.to_le_bytes()); // SizeOfHeaders
        pe[0xDC..0xDE].copy_from_slice(&3u16.to_le_bytes()); // Subsystem: IMAGE_SUBSYSTEM_WINDOWS_CUI
        pe[0x104..0x108].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes

        // Section Header `.text` (40 bytes @ 0x188..0x1B0)
        pe[0x188..0x190].copy_from_slice(b".text\0\0\0");
        pe[0x190..0x194].copy_from_slice(&0x10u32.to_le_bytes()); // VirtualSize
        pe[0x194..0x198].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
        pe[0x198..0x19C].copy_from_slice(&0x0200u32.to_le_bytes()); // SizeOfRawData
        pe[0x19C..0x1A0].copy_from_slice(&0x0200u32.to_le_bytes()); // PointerToRawData
        pe[0x1AC..0x1B0].copy_from_slice(&0x6000_0020u32.to_le_bytes()); // CODE | EXECUTE | READ

        pe[0x200] = 0xC3; // ret
        pe
    }

    struct MockReleaseServer {
        base: String,
        addr: std::net::SocketAddr,
        stop: Arc<AtomicBool>,
        release_hits: Arc<AtomicUsize>,
        not_modified_hits: Arc<AtomicUsize>,
        sha_hits: Arc<AtomicUsize>,
        dl_hits: Arc<AtomicUsize>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockReleaseServer {
        fn stop_and_join(mut self) -> std::thread::Result<()> {
            self.stop.store(true, Ordering::Release);
            let _ = std::net::TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
            self.handle.take().expect("mock server handle").join()
        }
    }

    fn spawn_mock_release_server(
        setup_name: &'static str,
        payload: Vec<u8>,
    ) -> MockReleaseServer {
        let good_sha = sha256_hex(&payload);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock github");
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let etag_val = r#"W/"rel-580""#;
        let release_json = json!({
            "tag_name": "v5.8.0",
            "name": "Genshin-Helper v5.8.0",
            "body": "- Seamless VS Code-style auto-download\n- Instant Restart to Update",
            "published_at": "2026-11-26T00:00:00Z",
            "html_url": "https://github.com/tuanminh26596/Genshin-helper/releases/tag/v5.8.0",
            "assets": [
                {
                    "name": setup_name,
                    "browser_download_url": format!("{base}/dl/{setup_name}"),
                    "size": payload.len() as u64,
                    "digest": format!("sha256:{good_sha}")
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": format!("{base}/dl/SHA256SUMS.txt"),
                    "size": 100u64
                }
            ]
        })
        .to_string();
        let sums_body = format!("{good_sha}  {setup_name}\n");
        let stop = Arc::new(AtomicBool::new(false));
        let release_hits = Arc::new(AtomicUsize::new(0));
        let not_modified_hits = Arc::new(AtomicUsize::new(0));
        let sha_hits = Arc::new(AtomicUsize::new(0));
        let dl_hits = Arc::new(AtomicUsize::new(0));
        let stop_bg = Arc::clone(&stop);
        let release_hits_bg = Arc::clone(&release_hits);
        let not_modified_hits_bg = Arc::clone(&not_modified_hits);
        let sha_hits_bg = Arc::clone(&sha_hits);
        let dl_hits_bg = Arc::clone(&dl_hits);

        let srv = std::thread::spawn(move || {
            loop {
                let (mut stream, _) = listener.accept().expect("accept");
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
                let mut req_buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            req_buf.extend_from_slice(&chunk[..n]);
                            if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let req_str = String::from_utf8_lossy(&req_buf);
                let path = req_str
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let if_none_match = req_str.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.trim().eq_ignore_ascii_case("if-none-match") {
                        Some(v.trim().to_owned())
                    } else {
                        None
                    }
                });
                if path == "/repos/tuanminh26596/Genshin-helper/releases/latest" {
                    release_hits_bg.fetch_add(1, Ordering::Release);
                    if if_none_match.as_deref() == Some(etag_val) {
                        not_modified_hits_bg.fetch_add(1, Ordering::Release);
                        let resp = format!(
                            "HTTP/1.1 304 Not Modified\r\nETag: {etag_val}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: {etag_val}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{release_json}",
                            release_json.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                } else if path == "/dl/SHA256SUMS.txt" {
                    sha_hits_bg.fetch_add(1, Ordering::Release);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sums_body}",
                        sums_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if path == format!("/dl/{setup_name}") {
                    dl_hits_bg.fetch_add(1, Ordering::Release);
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&payload);
                }
                let _ = stream.flush();
            }
        });

        MockReleaseServer {
            base,
            addr,
            stop,
            release_hits,
            not_modified_hits,
            sha_hits,
            dl_hits,
            handle: Some(srv),
        }
    }

    #[test]
    fn auto_mode_predownloads_in_background_and_supports_install_on_exit_and_mode_switching() {
        let payload = build_minimal_pe_exe();
        let setup_name = "GenshinHelper-Setup-v5.8.0.exe";
        let srv = spawn_mock_release_server(setup_name, payload);

        let root = temp_root("auto_predl");
        let mut state_arc = make_test_state_with_db(&root, None, None, None);
        {
            let st_mut = Arc::get_mut(&mut state_arc).expect("unique Arc in test");
            st_mut.updater = Arc::new(AppUpdater::with_config(
                UpdateCheckConfig {
                    api_base_url: srv.base.clone(),
                    timeout_secs: 15,
                    ..Default::default()
                },
                "5.7.0".to_owned(),
            ));
            st_mut.updater.set_allow_install_on_exit(true);
            st_mut.config.write().unwrap().app_update_mode = "auto".to_owned();
        }

        // 1. Background check in explicit "auto" mode triggers automatic SHA-256 + Authenticode pre-download
        let res = state_arc
            .run_app_update_check(false, false)
            .expect("background check ok");
        assert!(res.has_update);

        assert!(
            state_arc
                .updater
                .wait_for_inner(Duration::from_secs(15), |g| {
                    g.phase == UpdatePhase::ReadyToInstall
                }),
            "timed out waiting for ReadyToInstall, phase={:?}, err={:?}",
            state_arc.updater.phase(),
            state_arc.updater.inner.lock().unwrap().last_error
        );
        assert_eq!(state_arc.updater.phase(), UpdatePhase::ReadyToInstall);
        assert_eq!(srv.sha_hits.load(Ordering::Acquire), 1);
        assert_eq!(srv.dl_hits.load(Ordering::Acquire), 1);

        let snap = state_arc
            .handle_app_update_command(&json!({"action": "status"}))
            .unwrap();
        assert_eq!(snap["phase"], "ready_to_install");
        assert_eq!(snap["verified_ready"], true);
        assert_eq!(snap["will_install_on_exit"], true);

        // 2. Switching mode to "notify" disables install-on-exit while keeping verified file ready
        let mode_notify = state_arc
            .handle_app_update_command(&json!({"action": "set_mode", "mode": "notify"}))
            .unwrap();
        assert_eq!(mode_notify["app_update_mode"], "notify");
        assert_eq!(mode_notify["will_install_on_exit"], false);
        assert!(!state_arc.apply_pending_update_on_exit(true));

        // 3. Switching back to "auto" enables dry-run install-on-exit & records pending attempt
        let _ = state_arc
            .handle_app_update_command(&json!({"action": "set_mode", "mode": "auto"}))
            .unwrap();
        assert!(state_arc.apply_pending_update_on_exit(true));
        assert_eq!(state_arc.updater.phase(), UpdatePhase::Installing);

        let persisted = PersistedUpdaterState::load_from(&state_arc.paths.updates_dir());
        assert_eq!(persisted.pending_install_version.as_deref(), Some("5.8.0"));

        srv.stop_and_join().expect("mock server done");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_mode_rejects_and_deletes_non_pe_installer_payload() {
        let payload = b"not-a-valid-pe-installer".to_vec();
        let setup_name = "GenshinHelper-Setup-v5.8.0.exe";
        let srv = spawn_mock_release_server(setup_name, payload);

        let root = temp_root("reject_non_pe");
        let mut state_arc = make_test_state_with_db(&root, None, None, None);
        {
            let st_mut = Arc::get_mut(&mut state_arc).expect("unique Arc in test");
            st_mut.updater = Arc::new(AppUpdater::with_config(
                UpdateCheckConfig {
                    api_base_url: srv.base.clone(),
                    timeout_secs: 15,
                    ..Default::default()
                },
                "5.7.0".to_owned(),
            ));
            st_mut.config.write().unwrap().app_update_mode = "auto".to_owned();
        }

        let res = state_arc
            .run_app_update_check(false, false)
            .expect("check ok");
        assert!(res.has_update);

        assert!(
            state_arc
                .updater
                .wait_for_inner(Duration::from_secs(15), |g| g.last_error.is_some()),
            "timed out waiting for non-PE rejection"
        );
        srv.stop_and_join().expect("mock server done");

        let g = state_arc.updater.inner.lock().unwrap();
        assert_ne!(g.phase, UpdatePhase::ReadyToInstall);
        assert!(g.verified_installer.is_none());
        let err = g.last_error.as_deref().unwrap_or("");
        assert!(
            err.contains("Authenticode"),
            "expected Authenticode rejection error, got: {err}"
        );
        drop(g);

        assert!(
            !state_arc.paths.updates_dir().join(setup_name).exists(),
            "rejected non-PE installer must be deleted from updates/"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn default_notify_mode_notifies_without_auto_downloading() {
        let payload = b"not-downloaded-in-notify-mode".to_vec();
        let setup_name = "GenshinHelper-Setup-v5.8.0.exe";
        let srv = spawn_mock_release_server(setup_name, payload);

        let root = temp_root("default_notify");
        let mut state_arc = make_test_state_with_db(&root, None, None, None);
        {
            let st_mut = Arc::get_mut(&mut state_arc).expect("unique Arc in test");
            st_mut.updater = Arc::new(AppUpdater::with_config(
                UpdateCheckConfig {
                    api_base_url: srv.base.clone(),
                    timeout_secs: 15,
                    ..Default::default()
                },
                "5.7.0".to_owned(),
            ));
            st_mut.updater.set_allow_install_on_exit(true);
        }
        assert_eq!(
            state_arc.config.read().unwrap().app_update_mode,
            "notify",
            "default app_update_mode must be manual-download notify"
        );

        let res = state_arc
            .run_app_update_check(false, false)
            .expect("check ok");
        assert!(res.has_update);

        std::thread::yield_now();
        let snap = state_arc
            .handle_app_update_command(&json!({"action": "status"}))
            .unwrap();
        assert_eq!(snap["phase"], "available");
        assert_eq!(snap["app_update_mode"], "notify");
        assert_eq!(snap["verified_ready"], false);
        assert_eq!(snap["will_install_on_exit"], false);
        assert!(!state_arc.apply_pending_update_on_exit(true));
        assert!(!state_arc.paths.updates_dir().join(setup_name).exists());
        assert_eq!(srv.sha_hits.load(Ordering::Acquire), 0);
        assert_eq!(srv.dl_hits.load(Ordering::Acquire), 0);

        srv.stop_and_join().expect("mock server done");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn up_to_date_restarts_use_etag_304_and_never_download_sha256sums() {
        let payload = build_minimal_pe_exe();
        let setup_name = "GenshinHelper-Setup-v5.8.0.exe";
        let srv = spawn_mock_release_server(setup_name, payload);
        let root = temp_root("etag_304_uptodate");

        {
            let mut st1 = make_test_state_with_db(&root, None, None, None);
            let st_mut = Arc::get_mut(&mut st1).expect("unique Arc in test");
            st_mut.updater = Arc::new(AppUpdater::with_config(
                UpdateCheckConfig {
                    api_base_url: srv.base.clone(),
                    timeout_secs: 15,
                    ..Default::default()
                },
                "5.8.0".to_owned(),
            ));
            let res1 = st1.run_app_update_check(false, false).expect("check #1 ok");
            assert!(!res1.has_update);
            assert_eq!(res1.expected_sha256, None);
        }

        assert_eq!(srv.release_hits.load(Ordering::Acquire), 1);
        assert_eq!(srv.not_modified_hits.load(Ordering::Acquire), 0);
        assert_eq!(srv.sha_hits.load(Ordering::Acquire), 0);
        assert_eq!(srv.dl_hits.load(Ordering::Acquire), 0);

        {
            let mut st2 = make_test_state_with_db(&root, None, None, None);
            let st_mut = Arc::get_mut(&mut st2).expect("unique Arc in test");
            st_mut.updater = Arc::new(AppUpdater::with_config(
                UpdateCheckConfig {
                    api_base_url: srv.base.clone(),
                    timeout_secs: 15,
                    ..Default::default()
                },
                "5.8.0".to_owned(),
            ));
            let res2 = st2.run_app_update_check(false, false).expect("check #2 ok");
            assert!(!res2.has_update);
            assert_eq!(res2.expected_sha256, None);
        }

        assert_eq!(srv.release_hits.load(Ordering::Acquire), 2);
        assert_eq!(srv.not_modified_hits.load(Ordering::Acquire), 1);
        assert_eq!(srv.sha_hits.load(Ordering::Acquire), 0);
        assert_eq!(srv.dl_hits.load(Ordering::Acquire), 0);

        srv.stop_and_join().expect("mock server done");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn notify_mode_304_then_manual_download_refreshes_https_and_fetches_sha_once() {
        let payload = build_minimal_pe_exe();
        let setup_name = "GenshinHelper-Setup-v5.8.0.exe";
        let srv = spawn_mock_release_server(setup_name, payload);
        let root = temp_root("notify_304_manual_dl");

        {
            let mut st1 = make_test_state_with_db(&root, None, None, None);
            let st_mut = Arc::get_mut(&mut st1).expect("unique Arc in test");
            st_mut.updater = Arc::new(AppUpdater::with_config(
                UpdateCheckConfig {
                    api_base_url: srv.base.clone(),
                    timeout_secs: 15,
                    ..Default::default()
                },
                "5.7.0".to_owned(),
            ));
            let res1 = st1.run_app_update_check(false, false).expect("check #1 ok");
            assert!(res1.has_update);
            assert_eq!(res1.expected_sha256, None);
        }
        assert_eq!(srv.sha_hits.load(Ordering::Acquire), 0);
        assert_eq!(srv.dl_hits.load(Ordering::Acquire), 0);

        let mut st2 = make_test_state_with_db(&root, None, None, None);
        {
            let st_mut = Arc::get_mut(&mut st2).expect("unique Arc in test");
            st_mut.updater = Arc::new(AppUpdater::with_config(
                UpdateCheckConfig {
                    api_base_url: srv.base.clone(),
                    timeout_secs: 15,
                    ..Default::default()
                },
                "5.7.0".to_owned(),
            ));
        }

        let res2 = st2.run_app_update_check(false, false).expect("check #2 ok");
        assert!(res2.has_update);
        assert_eq!(res2.expected_sha256, None);
        assert_eq!(srv.release_hits.load(Ordering::Acquire), 2);
        assert_eq!(srv.not_modified_hits.load(Ordering::Acquire), 1);
        assert_eq!(srv.sha_hits.load(Ordering::Acquire), 0);
        assert_eq!(srv.dl_hits.load(Ordering::Acquire), 0);
        assert!(st2.updater.inner.lock().unwrap().latest_check_from_disk_cache);

        let _ = st2
            .start_verified_download(false, false, false)
            .expect("manual download starts");
        assert!(
            st2.updater.wait_for_inner(Duration::from_secs(15), |g| {
                g.phase == UpdatePhase::ReadyToInstall
            }),
            "timed out waiting for ReadyToInstall, phase={:?}, err={:?}",
            st2.updater.phase(),
            st2.updater.inner.lock().unwrap().last_error
        );
        assert_eq!(srv.release_hits.load(Ordering::Acquire), 3);
        assert_eq!(srv.not_modified_hits.load(Ordering::Acquire), 1);
        assert_eq!(srv.sha_hits.load(Ordering::Acquire), 1);
        assert_eq!(srv.dl_hits.load(Ordering::Acquire), 1);
        assert!(!st2.updater.inner.lock().unwrap().latest_check_from_disk_cache);

        srv.stop_and_join().expect("mock server done");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tampered_disk_cache_cannot_bypass_https_verification() {
        let payload = build_minimal_pe_exe();
        let setup_name = "GenshinHelper-Setup-v5.8.0.exe";
        let srv = spawn_mock_release_server(setup_name, payload);
        let root = temp_root("tampered_disk_cache");

        let mut state = make_test_state_with_db(&root, None, None, None);
        {
            let st_mut = Arc::get_mut(&mut state).expect("unique Arc in test");
            st_mut.updater = Arc::new(AppUpdater::with_config(
                UpdateCheckConfig {
                    api_base_url: srv.base.clone(),
                    timeout_secs: 15,
                    ..Default::default()
                },
                "5.7.0".to_owned(),
            ));
        }

        let updates_dir = state.paths.updates_dir();
        PersistedUpdaterState {
            last_launched_version: "5.7.0".to_owned(),
            pending_install_version: None,
            failed_attempts: BTreeMap::new(),
            cached_release: Some(CachedReleaseMeta {
                repo_scope: state.updater.repo_scope_key(),
                etag: r#"W/"rel-580""#.to_owned(),
                release: UpdateCheckResult {
                    current_version: "5.7.0".to_owned(),
                    latest_version: "v5.8.0".to_owned(),
                    has_update: true,
                    release_url: "https://github.com/tuanminh26596/Genshin-helper/releases/tag/v5.8.0"
                        .to_owned(),
                    release_name: "v5.8.0".to_owned(),
                    release_notes: String::new(),
                    published_at: String::new(),
                    installer_asset: Some(gh_net::update_check::ReleaseAsset {
                        name: setup_name.to_owned(),
                        download_url: "https://evil.example.com/GenshinHelper-Setup-v5.8.0.exe"
                            .to_owned(),
                        size: 1024,
                        digest_sha256: None,
                    }),
                    checksum_asset_url: Some(
                        "https://evil.example.com/SHA256SUMS.txt".to_owned(),
                    ),
                    expected_sha256: Some("0".repeat(64)),
                    checksum_verified_present: true,
                },
            }),
        }
        .save_to(&updates_dir);

        let res = state
            .run_app_update_check(false, false)
            .expect("check succeeds via fresh HTTPS 200");
        assert_eq!(srv.not_modified_hits.load(Ordering::Acquire), 0);
        assert_eq!(srv.release_hits.load(Ordering::Acquire), 1);
        assert!(
            res.installer_asset
                .as_ref()
                .unwrap()
                .download_url
                .starts_with(&srv.base)
        );
        assert_eq!(res.expected_sha256, None);

        srv.stop_and_join().expect("mock server done");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn staged_exe_on_disk_verifies_lazily_and_reuses_session_sha_cache() {
        let payload = build_minimal_pe_exe();
        let setup_name = "GenshinHelper-Setup-v5.8.0.exe";
        let srv = spawn_mock_release_server(setup_name, payload.clone());
        let root = temp_root("staged_exe_lazy_sha");

        let mut state = make_test_state_with_db(&root, None, None, None);
        {
            let st_mut = Arc::get_mut(&mut state).expect("unique Arc in test");
            st_mut.updater = Arc::new(AppUpdater::with_config(
                UpdateCheckConfig {
                    api_base_url: srv.base.clone(),
                    timeout_secs: 15,
                    ..Default::default()
                },
                "5.7.0".to_owned(),
            ));
        }

        let updates_dir = state.paths.updates_dir();
        std::fs::create_dir_all(&updates_dir).expect("create updates dir");
        std::fs::write(updates_dir.join(setup_name), &payload).expect("stage setup exe");

        let res1 = state.run_app_update_check(false, false).expect("check #1 ok");
        assert!(res1.has_update);
        assert!(res1.expected_sha256.is_some());
        assert_eq!(state.updater.phase(), UpdatePhase::ReadyToInstall);
        assert_eq!(srv.sha_hits.load(Ordering::Acquire), 1);
        assert_eq!(srv.dl_hits.load(Ordering::Acquire), 0);

        {
            let mut g = state.updater.inner.lock().unwrap();
            g.phase = UpdatePhase::Idle;
            g.verified_installer = None;
        }
        let res2 = state.run_app_update_check(false, false).expect("check #2 ok");
        assert!(res2.has_update);
        assert!(res2.expected_sha256.is_some());
        assert_eq!(state.updater.phase(), UpdatePhase::ReadyToInstall);
        assert_eq!(srv.sha_hits.load(Ordering::Acquire), 1);
        assert_eq!(srv.dl_hits.load(Ordering::Acquire), 0);

        srv.stop_and_join().expect("mock server done");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn real_current_exe_passes_updater_authenticode_and_dry_run_install_path() {
        let current_exe = std::env::current_exe().expect("current test exe");
        let root = temp_root("real_pe_verify");
        let mut state_arc = make_test_state_with_db(&root, None, None, None);
        {
            let st_mut = Arc::get_mut(&mut state_arc).expect("unique Arc in test");
            st_mut.updater.set_allow_install_on_exit(true);
            st_mut.config.write().unwrap().app_update_mode = "auto".to_owned();
        }

        let updates_dir = state_arc.paths.updates_dir();
        std::fs::create_dir_all(&updates_dir).expect("create updates dir");
        let setup_name = "GenshinHelper-Setup-v5.8.0.exe";
        let staged_exe = updates_dir.join(setup_name);
        std::fs::copy(&current_exe, &staged_exe).expect("copy current test exe");

        let expected_sha =
            gh_net::update_check::sha256_file(&staged_exe).expect("hash current test exe");
        let size_bytes = std::fs::metadata(&staged_exe)
            .expect("staged exe metadata")
            .len();

        {
            let mut g = state_arc.updater.inner.lock().unwrap();
            g.phase = UpdatePhase::ReadyToInstall;
            g.latest_check = Some(UpdateCheckResult {
                current_version: "5.7.0".to_owned(),
                latest_version: "5.8.0".to_owned(),
                has_update: true,
                release_url: "https://github.com/tuanminh26596/Genshin-helper/releases/tag/v5.8.0"
                    .to_owned(),
                release_name: "v5.8.0".to_owned(),
                release_notes: String::new(),
                published_at: String::new(),
                installer_asset: None,
                checksum_asset_url: None,
                expected_sha256: Some(expected_sha.clone()),
                checksum_verified_present: true,
            });
            g.verified_installer = Some(VerifiedInstaller {
                path: staged_exe.clone(),
                filename: setup_name.to_owned(),
                size_bytes,
                sha256: expected_sha,
                reused_cached: true,
            });
        }

        assert!(state_arc.apply_pending_update_on_exit(true));
        assert_eq!(state_arc.updater.phase(), UpdatePhase::Installing);
        assert!(
            staged_exe.is_file(),
            "valid real PE installer must pass WinVerifyTrust and stay on disk"
        );
        let persisted = PersistedUpdaterState::load_from(&updates_dir);
        assert_eq!(persisted.pending_install_version.as_deref(), Some("5.8.0"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn should_allow_install_on_exit_requires_installed_tray_and_elevation() {
        assert!(should_allow_install_on_exit(false, RuntimeMode::Installed, true));
        assert!(!should_allow_install_on_exit(false, RuntimeMode::Installed, false));
        assert!(!should_allow_install_on_exit(true, RuntimeMode::Installed, true));
        assert!(!should_allow_install_on_exit(false, RuntimeMode::Dev, true));
    }
}
