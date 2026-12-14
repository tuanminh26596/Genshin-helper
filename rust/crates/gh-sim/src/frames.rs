//! Data-driven still-frame regression fixtures (`gh-sim frames`).
//!
//! Validates:
//! - Production [`gh_core::ui_layout::compute_ui_layout`] and the tracker HUD crop formula
//!   against real user-reported screenshots.
//! - Production [`gh_cv::locator::MapLocator::locate_player_frame`] (original + deterministic
//!   +/-2 LSB perturbed variants) against recorded M-Map screenshots.
//! - Production [`gh_cv::global_relocator::TeyvatGlobalRelocator`] against cropped minimap
//!   frames decoded from recorded QA video sessions (`session_frame` + `global_relocate`).
//! - Production [`gh_cv::heading360`] (`minimap_heading`) against real and synthetic minimap
//!   crops.
//!
//! Screenshots and QA videos live outside git (`scratch/`). Missing media, missing map datasets,
//! or omitted `--ffmpeg` for video fixtures are reported as `skipped` (never `pass`).

use crate::qa_cache::{
    CV_SRC_SHA256, RELOCATOR_CHECKSUMS_FILENAME, default_relocator_cache_dir,
    record_relocator_cache_checksums, relocator_cache_index_path,
    verify_and_prune_relocator_cache_dir,
};
use gh_core::atomic_io::{write_bytes_atomic, write_json_atomic};
use gh_core::frame::{FrameBuf, FrameView, PixelFormat, RectI32};
use gh_core::sha256::{sha256_bytes, sha256_file, sha256_hex};
use gh_core::traits::OcrProvider;
pub use gh_core::ui_layout::compute_tracker_hud_crop;
use gh_core::ui_layout::compute_ui_layout;
use gh_cv::global_relocator::{
    DEFAULT_MIN_BIN_SCORE, DEFAULT_TOP_K, GLOBAL_INDEX_FILENAME, INDEX_VERSION,
    TeyvatGlobalRelocator, VoteBins, load_map2_raster_from_npz,
};
use gh_cv::heading360::{
    extract_camera_view_cone_frame_with_prior, extract_player_arrow_360_frame,
    shortest_angle_delta,
};
use gh_cv::locator::{LocateResult, LocatorPaths, MapLocator};
use gh_cv::rayon;
use gh_platform::win_ocr::WindowsOcrService;
use image::ImageReader;
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, UNIX_EPOCH};

pub const FRAME_FIXTURE_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_FRAME_FIXTURES_DIR: &str = "tests/frame_fixtures";
pub const DEFAULT_DATA_DIR: &str = "data";
pub const FRAMES_CROP_CACHE_DIR_NAME: &str = "gh_sim_frames_crop_cache_v1";
const CROP_CACHE_SCHEMA_VERSION: u32 = 1;
const CROP_CACHE_MAGIC: &[u8; 8] = b"GHFRMC01";
const CROP_CACHE_HEADER_LEN: usize = 92;
const FULL_VIDEO_HASH_MAX_BYTES: u64 = 16 * 1024 * 1024;
const VIDEO_SAMPLE_BYTES: usize = 64 * 1024;
const FFMPEG_VERSION_CACHE_FILENAME: &str = "ffmpeg_version.json";

pub fn default_frames_crop_cache_dir() -> PathBuf {
    std::env::temp_dir().join(FRAMES_CROP_CACHE_DIR_NAME)
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("gh_sim_frames_{prefix}_{pid}_{n}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl FixtureRect {
    fn from_rect_i32(r: RectI32) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        }
    }
}

impl fmt::Display for FixtureRect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({},{},{}x{})", self.x, self.y, self.width, self.height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureCircle {
    pub cx: f64,
    pub cy: f64,
    pub radius: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrevWorldHint {
    pub map_id: i32,
    pub world_x: f64,
    pub world_y: f64,
    /// Repo-relative anchor frame used to prime `MapLocator`'s internal
    /// `last_known_pos`/`last_map_id` state via public `locate_player_frame`.
    pub prime_image: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MMapLocateExpectation {
    pub expected_map_id: i32,
    pub expected_world_x: f64,
    pub expected_world_y: f64,
    pub pos_tolerance_w: f64,
    #[serde(default)]
    pub prev_hint: Option<PrevWorldHint>,
    #[serde(default)]
    pub perturb_seeds: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MinimapHeadingExpectation {
    #[serde(default)]
    pub expected_body_deg: Option<f64>,
    #[serde(default)]
    pub body_tolerance_deg: Option<f64>,
    #[serde(default)]
    pub expected_cone_deg: Option<f64>,
    #[serde(default)]
    pub cone_tolerance_deg: Option<f64>,
    #[serde(default)]
    pub cone_prior_deg: Option<f64>,
    #[serde(default = "default_true")]
    pub require_trusted_cone: bool,
    #[serde(default)]
    pub perturb_seeds: Vec<u64>,
}

fn default_true() -> bool {
    true
}

fn default_min_bin_score() -> f64 {
    DEFAULT_MIN_BIN_SCORE
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionFrameSource {
    pub session: String,
    pub frame: usize,
    #[serde(default = "default_true")]
    pub crop_minimap: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalRelocateExpectation {
    #[serde(default)]
    pub expected_world_x: Option<f64>,
    #[serde(default)]
    pub expected_world_y: Option<f64>,
    #[serde(default)]
    pub pos_tolerance_w: Option<f64>,
    #[serde(default = "default_min_bin_score")]
    pub min_bin_score: f64,
    #[serde(default)]
    pub min_votes_near_target: usize,
    #[serde(default)]
    pub expect_no_match: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameFixture {
    pub schema_version: u32,
    pub name: String,
    pub description: String,
    pub notes: String,
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub session_frame: Option<SessionFrameSource>,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub is_gamepad: bool,
    #[serde(default)]
    pub known_bug: Option<String>,
    #[serde(default)]
    pub expected_minimap_rect: Option<FixtureRect>,
    #[serde(default)]
    pub expected_paimon_rect: Option<FixtureRect>,
    #[serde(default)]
    pub tolerance_px: Option<i32>,
    #[serde(default)]
    pub true_minimap_circle: Option<FixtureCircle>,
    #[serde(default = "default_true")]
    pub expect_circle_in_crop: bool,
    #[serde(default)]
    pub mmap_locate: Option<MMapLocateExpectation>,
    #[serde(default)]
    pub global_relocate: Option<GlobalRelocateExpectation>,
    #[serde(default)]
    pub minimap_heading: Option<MinimapHeadingExpectation>,
}

impl FrameFixture {
    pub fn has_layout_check(&self) -> bool {
        self.expected_minimap_rect.is_some()
            && self.expected_paimon_rect.is_some()
            && self.tolerance_px.is_some()
            && self.true_minimap_circle.is_some()
    }

    pub fn validate(&self, source_label: &str) -> Result<(), String> {
        if self.schema_version != FRAME_FIXTURE_SCHEMA_VERSION {
            return Err(format!(
                "{source_label}: unsupported schema_version {} (expected {FRAME_FIXTURE_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.name.trim().is_empty() {
            return Err(format!("{source_label}: name must be non-empty"));
        }
        match (&self.image, &self.session_frame) {
            (Some(_), Some(_)) => {
                return Err(format!(
                    "{source_label}: specify either image or session_frame, not both"
                ));
            }
            (None, None) => {
                return Err(format!(
                    "{source_label}: fixture must specify either image or session_frame"
                ));
            }
            (Some(img), None) => {
                if img.trim().is_empty() {
                    return Err(format!("{source_label}: image must be non-empty"));
                }
                let img_path = Path::new(img);
                if img_path.is_absolute()
                    || img_path
                        .components()
                        .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
                {
                    return Err(format!(
                        "{source_label}: image must be a safe repo-relative path, got '{img}'"
                    ));
                }
            }
            (None, Some(sf)) => {
                if sf.session.trim().is_empty() {
                    return Err(format!(
                        "{source_label}: session_frame.session must be non-empty"
                    ));
                }
                let mut comps = Path::new(&sf.session).components();
                match (comps.next(), comps.next()) {
                    (Some(Component::Normal(_)), None) => {}
                    _ => {
                        return Err(format!(
                            "{source_label}: session_frame.session must be a safe single directory name, got '{}'",
                            sf.session
                        ));
                    }
                }
                if sf.frame == 0 {
                    return Err(format!(
                        "{source_label}: session_frame.frame is 1-based and must be >= 1"
                    ));
                }
            }
        }
        if self.width == 0 || self.height == 0 {
            return Err(format!(
                "{source_label}: invalid fixture dimensions {}x{}",
                self.width, self.height
            ));
        }

        let layout_field_count = usize::from(self.expected_minimap_rect.is_some())
            + usize::from(self.expected_paimon_rect.is_some())
            + usize::from(self.tolerance_px.is_some())
            + usize::from(self.true_minimap_circle.is_some());
        if layout_field_count != 0 && layout_field_count != 4 {
            return Err(format!(
                "{source_label}: layout fields (expected_minimap_rect, expected_paimon_rect, tolerance_px, true_minimap_circle) must all be present or all omitted"
            ));
        }
        let has_layout = layout_field_count == 4;
        if !has_layout
            && self.mmap_locate.is_none()
            && self.global_relocate.is_none()
            && self.minimap_heading.is_none()
        {
            return Err(format!(
                "{source_label}: fixture must specify at least one check mode (layout fields, mmap_locate, global_relocate, or minimap_heading)"
            ));
        }
        if let Some(sf) = &self.session_frame
            && sf.crop_minimap
            && (has_layout || self.mmap_locate.is_some())
        {
            return Err(format!(
                "{source_label}: session_frame with crop_minimap=true only supports global_relocate or minimap_heading"
            ));
        }

        if has_layout {
            let tol = self.tolerance_px.unwrap();
            let mm = self.expected_minimap_rect.unwrap();
            let pm = self.expected_paimon_rect.unwrap();
            let c = self.true_minimap_circle.unwrap();
            if tol < 0 {
                return Err(format!(
                    "{source_label}: tolerance_px must be >= 0, got {tol}"
                ));
            }
            if mm.width <= 0 || mm.height <= 0 {
                return Err(format!(
                    "{source_label}: expected_minimap_rect must have positive size, got {mm}"
                ));
            }
            if pm.width <= 0 || pm.height <= 0 {
                return Err(format!(
                    "{source_label}: expected_paimon_rect must have positive size, got {pm}"
                ));
            }
            if !c.cx.is_finite() || !c.cy.is_finite() || !c.radius.is_finite() || c.radius <= 0.0 {
                return Err(format!(
                    "{source_label}: true_minimap_circle must be finite with radius > 0, got ({}, {}, r={})",
                    c.cx, c.cy, c.radius
                ));
            }
        }

        if let Some(m) = &self.mmap_locate {
            if !m.expected_world_x.is_finite() || !m.expected_world_y.is_finite() {
                return Err(format!(
                    "{source_label}: mmap_locate expected_world_x/y must be finite, got ({}, {})",
                    m.expected_world_x, m.expected_world_y
                ));
            }
            if !m.pos_tolerance_w.is_finite() || m.pos_tolerance_w <= 0.0 {
                return Err(format!(
                    "{source_label}: mmap_locate pos_tolerance_w must be finite and > 0, got {}",
                    m.pos_tolerance_w
                ));
            }
            if let Some(hint) = &m.prev_hint {
                if !hint.world_x.is_finite() || !hint.world_y.is_finite() {
                    return Err(format!(
                        "{source_label}: mmap_locate.prev_hint world_x/y must be finite, got ({}, {})",
                        hint.world_x, hint.world_y
                    ));
                }
                if hint.prime_image.trim().is_empty() {
                    return Err(format!(
                        "{source_label}: mmap_locate.prev_hint.prime_image must be non-empty"
                    ));
                }
                let p_path = Path::new(&hint.prime_image);
                if p_path.is_absolute()
                    || p_path
                        .components()
                        .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
                {
                    return Err(format!(
                        "{source_label}: mmap_locate.prev_hint.prime_image must be a safe repo-relative path, got '{}'",
                        hint.prime_image
                    ));
                }
            }
        }

        if let Some(g) = &self.global_relocate {
            if !g.min_bin_score.is_finite() || g.min_bin_score <= 0.0 {
                return Err(format!(
                    "{source_label}: global_relocate.min_bin_score must be finite and > 0, got {}",
                    g.min_bin_score
                ));
            }
            if g.expect_no_match {
                if let Some(tol) = g.pos_tolerance_w
                    && (!tol.is_finite() || tol <= 0.0)
                {
                    return Err(format!(
                        "{source_label}: global_relocate.pos_tolerance_w must be finite and > 0, got {tol}"
                    ));
                }
            } else {
                let (Some(wx), Some(wy)) = (g.expected_world_x, g.expected_world_y) else {
                    return Err(format!(
                        "{source_label}: global_relocate requires expected_world_x and expected_world_y when expect_no_match is false"
                    ));
                };
                if !wx.is_finite() || !wy.is_finite() {
                    return Err(format!(
                        "{source_label}: global_relocate expected_world_x/y must be finite, got ({wx}, {wy})"
                    ));
                }
                let Some(tol) = g.pos_tolerance_w else {
                    return Err(format!(
                        "{source_label}: global_relocate requires pos_tolerance_w when expect_no_match is false"
                    ));
                };
                if !tol.is_finite() || tol <= 0.0 {
                    return Err(format!(
                        "{source_label}: global_relocate.pos_tolerance_w must be finite and > 0, got {tol}"
                    ));
                }
            }
        }

        if let Some(mh) = &self.minimap_heading {
            if mh.expected_body_deg.is_none() && mh.expected_cone_deg.is_none() {
                return Err(format!(
                    "{source_label}: minimap_heading must specify expected_body_deg and/or expected_cone_deg"
                ));
            }
            match (mh.expected_body_deg, mh.body_tolerance_deg) {
                (Some(exp), Some(tol)) => {
                    if !exp.is_finite() {
                        return Err(format!(
                            "{source_label}: minimap_heading expected_body_deg must be finite, got {exp}"
                        ));
                    }
                    if !tol.is_finite() || tol <= 0.0 {
                        return Err(format!(
                            "{source_label}: minimap_heading body_tolerance_deg must be finite and > 0, got {tol}"
                        ));
                    }
                }
                (Some(_), None) | (None, Some(_)) => {
                    return Err(format!(
                        "{source_label}: minimap_heading expected_body_deg and body_tolerance_deg must both be present"
                    ));
                }
                (None, None) => {}
            }
            match (mh.expected_cone_deg, mh.cone_tolerance_deg) {
                (Some(exp), Some(tol)) => {
                    if !exp.is_finite() {
                        return Err(format!(
                            "{source_label}: minimap_heading expected_cone_deg must be finite, got {exp}"
                        ));
                    }
                    if !tol.is_finite() || tol <= 0.0 {
                        return Err(format!(
                            "{source_label}: minimap_heading cone_tolerance_deg must be finite and > 0, got {tol}"
                        ));
                    }
                }
                (Some(_), None) | (None, Some(_)) => {
                    return Err(format!(
                        "{source_label}: minimap_heading expected_cone_deg and cone_tolerance_deg must both be present"
                    ));
                }
                (None, None) => {}
            }
            if let Some(prior) = mh.cone_prior_deg
                && !prior.is_finite()
            {
                return Err(format!(
                    "{source_label}: minimap_heading cone_prior_deg must be finite, got {prior}"
                ));
            }
        }

        if let Some(bug) = &self.known_bug
            && bug.trim().is_empty()
        {
            return Err(format!(
                "{source_label}: known_bug must be omitted/null or a non-empty string"
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FrameOutcome {
    Pass,
    Fail,
    KnownFail,
    Xpass,
    Skipped,
}

impl FrameOutcome {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::KnownFail => "KNOWN-FAIL",
            Self::Xpass => "XPASS",
            Self::Skipped => "SKIPPED",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameCheckResult {
    pub name: String,
    pub fixture_path: String,
    pub resolved_image: Option<String>,
    pub outcome: FrameOutcome,
    pub known_bug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub failures: Vec<String>,
    pub skip_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FramesReport {
    pub pass: usize,
    pub fail: usize,
    pub known_fail: usize,
    pub xpass: usize,
    pub skipped: usize,
    pub results: Vec<FrameCheckResult>,
}

impl FramesReport {
    pub fn summary_line(&self) -> String {
        format!(
            "Frames: pass {} | fail {} | known-fail {} | xpass {} | skipped {}",
            self.pass, self.fail, self.known_fail, self.xpass, self.skipped
        )
    }
}

#[derive(Debug, Clone)]
pub struct FramesOptions {
    pub dir: PathBuf,
    pub repo_root: Option<PathBuf>,
    pub data_dir: PathBuf,
    pub sessions_dir: Option<PathBuf>,
    pub ffmpeg_path: Option<PathBuf>,
    pub jobs: Option<usize>,
    pub no_cache: bool,
    pub crop_cache_dir: Option<PathBuf>,
    pub relocator_cache_dir: Option<PathBuf>,
    pub json_out: Option<PathBuf>,
}

impl Default for FramesOptions {
    fn default() -> Self {
        Self {
            dir: PathBuf::from(DEFAULT_FRAME_FIXTURES_DIR),
            repo_root: None,
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            sessions_dir: None,
            ffmpeg_path: None,
            jobs: None,
            no_cache: false,
            crop_cache_dir: None,
            relocator_cache_dir: None,
            json_out: None,
        }
    }
}

#[inline]
fn splitmix64_next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Generates a deterministic perturbed copy of a BGRA8 frame by adding independent
/// pseudo-random `[-2, +2]` LSB noise to each B, G, R channel (saturating) and
/// preserving `alpha = 255`.
pub fn perturb_bgra_frame(src: &FrameBuf, seed: u64) -> FrameBuf {
    debug_assert_eq!(src.format, PixelFormat::Bgra8);
    let mut out = FrameBuf::new_zeroed(src.width, src.height, PixelFormat::Bgra8);
    let mut state = seed;
    for (sp, dp) in src
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .zip(out.data.as_chunks_mut::<4>().0.iter_mut())
    {
        let r = splitmix64_next(&mut state);
        let db = ((r & 0xFFFF) % 5) as i8 - 2;
        let dg = (((r >> 16) & 0xFFFF) % 5) as i8 - 2;
        let dr = (((r >> 32) & 0xFFFF) % 5) as i8 - 2;
        dp[0] = sp[0].saturating_add_signed(db);
        dp[1] = sp[1].saturating_add_signed(dg);
        dp[2] = sp[2].saturating_add_signed(dr);
        dp[3] = 255;
    }
    out
}

fn load_png_as_bgra(path: &Path) -> Result<FrameBuf, String> {
    let dyn_img = ImageReader::open(path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))?
        .decode()
        .map_err(|e| format!("failed to decode {}: {e}", path.display()))?;
    let rgba = dyn_img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = FrameBuf::new_zeroed(w, h, PixelFormat::Bgra8);
    for (src, dst) in rgba
        .as_raw()
        .as_chunks::<4>()
        .0
        .iter()
        .zip(out.data.as_chunks_mut::<4>().0.iter_mut())
    {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 255;
    }
    Ok(out)
}

fn resolve_main_checkout(repo_root: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("worktree ") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    None
}

fn resolve_fixture_image(
    repo_root: &Path,
    main_checkout: Option<&Path>,
    rel_image: &str,
) -> Option<PathBuf> {
    let local = repo_root.join(rel_image);
    if local.is_file() {
        return Some(local);
    }
    if let Some(main_root) = main_checkout {
        let candidate = main_root.join(rel_image);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn has_required_locator_datasets(dir: &Path) -> bool {
    gh_core::assets::REQUIRED_ASSETS
        .iter()
        .all(|name| dir.join(name).is_file())
}

fn has_terrain_n2_dataset(dir: &Path) -> bool {
    dir.join("terrain_n2_v4.npz").is_file()
}

fn resolve_data_dir_with_check(
    repo_root: &Path,
    main_checkout: Option<&Path>,
    data_dir: &Path,
    pred: fn(&Path) -> bool,
) -> Option<PathBuf> {
    if data_dir.is_absolute() {
        return pred(data_dir).then(|| data_dir.to_path_buf());
    }
    let local = repo_root.join(data_dir);
    if pred(&local) {
        return Some(local);
    }
    if let Some(main_root) = main_checkout {
        let candidate = main_root.join(data_dir);
        if pred(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn resolve_data_dir(
    repo_root: &Path,
    main_checkout: Option<&Path>,
    data_dir: &Path,
) -> Option<PathBuf> {
    resolve_data_dir_with_check(repo_root, main_checkout, data_dir, has_required_locator_datasets)
}

fn resolve_sessions_dir(
    repo_root: &Path,
    main_checkout: Option<&Path>,
    sessions_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(sdir) = sessions_dir {
        if sdir.is_absolute() {
            return sdir.is_dir().then(|| sdir.to_path_buf());
        }
        let local = repo_root.join(sdir);
        if local.is_dir() {
            return Some(local);
        }
        if let Some(main_root) = main_checkout {
            let candidate = main_root.join(sdir);
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
        return None;
    }
    let local = repo_root.join("scratch").join("qa_sessions");
    if local.is_dir() {
        return Some(local);
    }
    if let Some(main_root) = main_checkout {
        let candidate = main_root.join("scratch").join("qa_sessions");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct BatchCropKey {
    video_path: PathBuf,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DecodedFrameKey {
    batch: BatchCropKey,
    frame_1based: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum VideoContentKey {
    FullSha256 {
        len: u64,
        sha256: String,
    },
    SampledSha256 {
        len: u64,
        mtime_ns: u128,
        head_sha256: String,
        mid_sha256: String,
        tail_sha256: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FfmpegVersionInfo {
    path: String,
    len: u64,
    mtime_ns: u128,
    version: String,
}

#[derive(Serialize)]
struct CropCacheKeyPayload<'a> {
    schema_version: u32,
    video: &'a VideoContentKey,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    frame_1based: usize,
    pix_fmt: &'static str,
    ffmpeg_version: &'a str,
    ffmpeg_len: u64,
    ffmpeg_mtime_ns: u128,
}

fn file_mtime_ns(meta: &std::fs::Metadata) -> Option<u128> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
}

fn read_chunk_sha256(file: &mut std::fs::File, offset: u64, len: usize) -> std::io::Result<String> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    let mut read_total = 0usize;
    while read_total < len {
        match file.read(&mut buf[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(sha256_hex(&buf[..read_total]))
}

fn fingerprint_video_content(path: &Path) -> Result<VideoContentKey, String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("failed to stat video '{}': {e}", path.display()))?;
    let len = meta.len();
    if len <= FULL_VIDEO_HASH_MAX_BYTES {
        let sha256 = sha256_file(path)
            .map_err(|e| format!("failed to hash video '{}': {e}", path.display()))?;
        return Ok(VideoContentKey::FullSha256 { len, sha256 });
    }
    if let Some(mtime_ns) = file_mtime_ns(&meta) {
        let mut f = std::fs::File::open(path)
            .map_err(|e| format!("failed to open video '{}': {e}", path.display()))?;
        let head_len = VIDEO_SAMPLE_BYTES.min(len as usize);
        let head_sha256 = read_chunk_sha256(&mut f, 0, head_len)
            .map_err(|e| format!("failed to sample video head '{}': {e}", path.display()))?;
        let mid_off = (len / 2).saturating_sub((VIDEO_SAMPLE_BYTES / 2) as u64);
        let mid_len = VIDEO_SAMPLE_BYTES.min((len - mid_off) as usize);
        let mid_sha256 = read_chunk_sha256(&mut f, mid_off, mid_len)
            .map_err(|e| format!("failed to sample video mid '{}': {e}", path.display()))?;
        let tail_off = len.saturating_sub(VIDEO_SAMPLE_BYTES as u64);
        let tail_len = VIDEO_SAMPLE_BYTES.min((len - tail_off) as usize);
        let tail_sha256 = read_chunk_sha256(&mut f, tail_off, tail_len)
            .map_err(|e| format!("failed to sample video tail '{}': {e}", path.display()))?;
        return Ok(VideoContentKey::SampledSha256 {
            len,
            mtime_ns,
            head_sha256,
            mid_sha256,
            tail_sha256,
        });
    }
    let sha256 = sha256_file(path)
        .map_err(|e| format!("failed to hash video '{}': {e}", path.display()))?;
    Ok(VideoContentKey::FullSha256 { len, sha256 })
}

fn resolve_ffmpeg_version(
    ffmpeg_abs: &Path,
    crop_cache_dir: Option<&Path>,
) -> Result<FfmpegVersionInfo, String> {
    if !ffmpeg_abs.is_absolute() || !ffmpeg_abs.is_file() {
        return Err(format!(
            "--ffmpeg must be an existing absolute file path (never resolved from PATH): {}",
            ffmpeg_abs.display()
        ));
    }
    let meta = std::fs::metadata(ffmpeg_abs)
        .map_err(|e| format!("failed to stat ffmpeg '{}': {e}", ffmpeg_abs.display()))?;
    let len = meta.len();
    let mtime_ns = file_mtime_ns(&meta).unwrap_or(0);
    let path_str = ffmpeg_abs.to_string_lossy().into_owned();

    if let Some(dir) = crop_cache_dir {
        let ver_path = dir.join(FFMPEG_VERSION_CACHE_FILENAME);
        if let Ok(raw) = std::fs::read_to_string(&ver_path)
            && let Ok(cached) = serde_json::from_str::<FfmpegVersionInfo>(&raw)
            && cached.path == path_str
            && cached.len == len
            && cached.mtime_ns == mtime_ns
            && !cached.version.is_empty()
        {
            return Ok(cached);
        }
    }

    let output = Command::new(ffmpeg_abs)
        .arg("-version")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to launch ffmpeg ({}): {e}", ffmpeg_abs.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffmpeg -version failed ({}): {}",
            ffmpeg_abs.display(),
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let version = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(2)
        .collect::<Vec<_>>()
        .join("\n");
    let info = FfmpegVersionInfo {
        path: path_str,
        len,
        mtime_ns,
        version,
    };
    if let Some(dir) = crop_cache_dir
        && std::fs::create_dir_all(dir).is_ok()
    {
        let _ = write_json_atomic(&dir.join(FFMPEG_VERSION_CACHE_FILENAME), &info);
    }
    Ok(info)
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn crop_frame_cache_key(
    video: &VideoContentKey,
    batch: &BatchCropKey,
    frame_1based: usize,
    ffmpeg_info: &FfmpegVersionInfo,
) -> ([u8; 32], String) {
    let payload = CropCacheKeyPayload {
        schema_version: CROP_CACHE_SCHEMA_VERSION,
        video,
        x: batch.x,
        y: batch.y,
        w: batch.w,
        h: batch.h,
        frame_1based,
        pix_fmt: "bgr24",
        ffmpeg_version: &ffmpeg_info.version,
        ffmpeg_len: ffmpeg_info.len,
        ffmpeg_mtime_ns: ffmpeg_info.mtime_ns,
    };
    let bytes = serde_json::to_vec(&payload).expect("serialize crop cache key");
    let digest = sha256_bytes(&bytes);
    let hex = encode_hex_lower(&digest);
    (digest, hex)
}

fn crop_cache_file_path(cache_dir: &Path, key_hex: &str) -> PathBuf {
    cache_dir.join(format!("crop_{key_hex}.bin"))
}

fn parse_cached_crop_blob(
    bytes: &[u8],
    key_digest: &[u8; 32],
    expected_w: u32,
    expected_h: u32,
) -> Option<FrameBuf> {
    if bytes.len() < CROP_CACHE_HEADER_LEN {
        return None;
    }
    if &bytes[0..8] != CROP_CACHE_MAGIC || &bytes[8..40] != key_digest {
        return None;
    }
    let w = u32::from_le_bytes(bytes[40..44].try_into().ok()?);
    let h = u32::from_le_bytes(bytes[44..48].try_into().ok()?);
    if w != expected_w || h != expected_h || bytes[48] != 1 {
        return None;
    }
    let payload_len = usize::try_from(u64::from_le_bytes(bytes[52..60].try_into().ok()?)).ok()?;
    let expected_payload_len = (expected_w as usize)
        .checked_mul(expected_h as usize)?
        .checked_mul(3)?;
    if payload_len != expected_payload_len || bytes.len() != CROP_CACHE_HEADER_LEN + payload_len {
        return None;
    }
    let payload = &bytes[CROP_CACHE_HEADER_LEN..];
    if sha256_bytes(payload) != bytes[60..92] {
        return None;
    }
    let mut frame = FrameBuf::new_zeroed(expected_w, expected_h, PixelFormat::Bgr8);
    frame.data.copy_from_slice(payload);
    Some(frame)
}

fn load_cached_crop_frame(
    cache_dir: &Path,
    key_digest: &[u8; 32],
    key_hex: &str,
    expected_w: u32,
    expected_h: u32,
) -> Option<FrameBuf> {
    let path = crop_cache_file_path(cache_dir, key_hex);
    if !path.is_file() {
        return None;
    }
    match std::fs::read(&path) {
        Ok(bytes) => {
            if let Some(frame) = parse_cached_crop_blob(&bytes, key_digest, expected_w, expected_h)
            {
                return Some(frame);
            }
            let _ = std::fs::remove_file(&path);
            None
        }
        Err(_) => {
            let _ = std::fs::remove_file(&path);
            None
        }
    }
}

fn store_cached_crop_frame(
    cache_dir: &Path,
    key_digest: &[u8; 32],
    key_hex: &str,
    frame: &FrameBuf,
) {
    if frame.format != PixelFormat::Bgr8 {
        return;
    }
    if std::fs::create_dir_all(cache_dir).is_err() {
        return;
    }
    let payload_sha = sha256_bytes(&frame.data);
    let mut blob = Vec::with_capacity(CROP_CACHE_HEADER_LEN + frame.data.len());
    blob.extend_from_slice(CROP_CACHE_MAGIC);
    blob.extend_from_slice(key_digest);
    blob.extend_from_slice(&frame.width.to_le_bytes());
    blob.extend_from_slice(&frame.height.to_le_bytes());
    blob.push(1u8);
    blob.extend_from_slice(&[0u8; 3]);
    blob.extend_from_slice(&(frame.data.len() as u64).to_le_bytes());
    blob.extend_from_slice(&payload_sha);
    blob.extend_from_slice(&frame.data);
    let _ = write_bytes_atomic(&crop_cache_file_path(cache_dir, key_hex), &blob);
}

fn decode_video_crop_batch(
    ffmpeg_abs: &Path,
    batch: &BatchCropKey,
    frames_1based: &BTreeSet<usize>,
    ffmpeg_threads: Option<usize>,
) -> Result<HashMap<DecodedFrameKey, FrameBuf>, String> {
    if !ffmpeg_abs.is_absolute() || !ffmpeg_abs.is_file() {
        return Err(format!(
            "--ffmpeg must be an existing absolute file path (never resolved from PATH): {}",
            ffmpeg_abs.display()
        ));
    }
    if frames_1based.is_empty() {
        return Ok(HashMap::new());
    }
    let select_expr = frames_1based
        .iter()
        .map(|&f| format!("eq(n,{})", f - 1))
        .collect::<Vec<_>>()
        .join("+");
    let vf = format!(
        "select='{select_expr}',crop={}:{}:{}:{}",
        batch.w, batch.h, batch.x, batch.y
    );
    let count = frames_1based.len();
    let count_str = count.to_string();
    let mut cmd = Command::new(ffmpeg_abs);
    cmd.args(["-v", "error"]);
    if let Some(threads) = ffmpeg_threads.filter(|&n| n > 0) {
        cmd.args(["-threads", &threads.to_string()]);
    }
    let output = cmd
        .arg("-i")
        .arg(&batch.video_path)
        .args([
            "-vf",
            &vf,
            "-vsync",
            "0",
            "-frames:v",
            &count_str,
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgr24",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to launch ffmpeg ({}): {e}", ffmpeg_abs.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffmpeg frame decode failed on '{}' (exit {:?}): {}",
            batch.video_path.display(),
            output.status.code(),
            stderr.trim()
        ));
    }
    let w = batch.w as usize;
    let h = batch.h as usize;
    let frame_bytes = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| "decoded frame byte size overflow".to_owned())?;
    let expected_bytes = count * frame_bytes;
    if output.stdout.len() != expected_bytes {
        return Err(format!(
            "ffmpeg decoded {} bytes from '{}' (expected {expected_bytes} bytes for {count} frame(s) of {w}x{h})",
            output.stdout.len(),
            batch.video_path.display()
        ));
    }
    let mut decoded = HashMap::with_capacity(count);
    for (idx, &f_1based) in frames_1based.iter().enumerate() {
        let start = idx * frame_bytes;
        let end = start + frame_bytes;
        let mut buf = FrameBuf::new_zeroed(batch.w as u32, batch.h as u32, PixelFormat::Bgr8);
        buf.data.copy_from_slice(&output.stdout[start..end]);
        decoded.insert(
            DecodedFrameKey {
                batch: batch.clone(),
                frame_1based: f_1based,
            },
            buf,
        );
    }
    Ok(decoded)
}

thread_local! {
    static THREAD_OCR_TIMING: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

#[derive(Default)]
struct OcrTimingCounters {
    calls: AtomicU64,
    elapsed_ns: AtomicU64,
}

impl OcrTimingCounters {
    fn stats(&self) -> (u64, f64) {
        (
            self.calls.load(Ordering::Relaxed),
            self.elapsed_ns.load(Ordering::Relaxed) as f64 / 1e9,
        )
    }
}

struct TimingOcrProvider {
    inner: Arc<dyn OcrProvider>,
    counters: Arc<OcrTimingCounters>,
}

impl TimingOcrProvider {
    fn new(inner: Arc<dyn OcrProvider>, counters: Arc<OcrTimingCounters>) -> Self {
        Self { inner, counters }
    }
}

impl OcrProvider for TimingOcrProvider {
    fn recognize_text(&self, frame: FrameView<'_>) -> gh_core::CoreResult<String> {
        let t0 = Instant::now();
        let res = self.inner.recognize_text(frame);
        let dt = t0.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        self.counters.calls.fetch_add(1, Ordering::Relaxed);
        self.counters.elapsed_ns.fetch_add(dt, Ordering::Relaxed);
        THREAD_OCR_TIMING.with(|cell| {
            let (c, ns) = cell.get();
            cell.set((c.saturating_add(1), ns.saturating_add(dt)));
        });
        res
    }
}

fn fixture_kind_label(f: &FrameFixture) -> &'static str {
    if f.mmap_locate.is_some() {
        if f.mmap_locate
            .as_ref()
            .and_then(|m| m.prev_hint.as_ref())
            .is_some()
        {
            "mmap+hint"
        } else {
            "mmap"
        }
    } else if f.global_relocate.is_some() {
        "global_reloc"
    } else if f.minimap_heading.is_some() {
        "heading360"
    } else if f.has_layout_check() {
        "layout"
    } else {
        "other"
    }
}

fn build_frame_locator_template(data_dir: &Path) -> MapLocator {
    let [db, terrain, cave_masks] = gh_core::assets::REQUIRED_ASSETS;
    let [ui_anchors] = gh_core::assets::OPTIONAL_ASSETS;
    MapLocator::with_paths(
        LocatorPaths {
            db_path: Some(data_dir.join(db)),
            terrain_npz_path: Some(data_dir.join(terrain)),
            cave_masks_npz_path: Some(data_dir.join(cave_masks)),
            ui_anchors_npz_path: Some(data_dir.join(ui_anchors)),
            legacy_underground_db_path: None,
        },
        None,
    )
}

fn try_create_timing_ocr(counters: &Arc<OcrTimingCounters>) -> Option<Arc<dyn OcrProvider>> {
    WindowsOcrService::try_new().ok().map(|s| {
        Arc::new(TimingOcrProvider::new(Arc::new(s), Arc::clone(counters))) as Arc<dyn OcrProvider>
    })
}

fn classify_outcome(all_passed: bool, has_known_bug: bool) -> FrameOutcome {
    match (all_passed, has_known_bug) {
        (true, false) => FrameOutcome::Pass,
        (false, false) => FrameOutcome::Fail,
        (false, true) => FrameOutcome::KnownFail,
        (true, true) => FrameOutcome::Xpass,
    }
}

fn check_rect_within_tol(
    label: &str,
    actual: FixtureRect,
    expected: FixtureRect,
    tol: i32,
    failures: &mut Vec<String>,
) {
    let dx = (actual.x - expected.x).abs();
    let dy = (actual.y - expected.y).abs();
    let dw = (actual.width - expected.width).abs();
    let dh = (actual.height - expected.height).abs();
    if dx > tol || dy > tol || dw > tol || dh > tol {
        failures.push(format!(
            "{label} mismatch: got {actual}, expected {expected} (dx={dx}, dy={dy}, dw={dw}, dh={dh}, tol={tol})"
        ));
    }
}

fn check_circle_inside_box(
    box_label: &str,
    circle: FixtureCircle,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    failures: &mut Vec<String>,
) {
    let c_left = circle.cx - circle.radius;
    let c_right = circle.cx + circle.radius;
    let c_top = circle.cy - circle.radius;
    let c_bottom = circle.cy + circle.radius;
    let mut clips = Vec::new();
    if c_left < left {
        clips.push(format!("left clipped by {:.1}px ({c_left:.1} < {left:.1})", left - c_left));
    }
    if c_right > right {
        clips.push(format!("right clipped by {:.1}px ({c_right:.1} > {right:.1})", c_right - right));
    }
    if c_top < top {
        clips.push(format!("top clipped by {:.1}px ({c_top:.1} < {top:.1})", top - c_top));
    }
    if c_bottom > bottom {
        clips.push(format!("bottom clipped by {:.1}px ({c_bottom:.1} > {bottom:.1})", c_bottom - bottom));
    }
    if !clips.is_empty() {
        failures.push(format!(
            "true_minimap_circle ({:.1},{:.1},r={:.1}) outside {box_label} [{left:.0},{right:.0}]x[{top:.0},{bottom:.0}]: {}",
            circle.cx,
            circle.cy,
            circle.radius,
            clips.join("; ")
        ));
    }
}

fn check_locate_result(
    variant_label: &str,
    res: Option<&LocateResult>,
    exp: &MMapLocateExpectation,
    failures: &mut Vec<String>,
) {
    let Some(r) = res else {
        failures.push(format!(
            "mmap_locate[{variant_label}]: locate_player_frame returned None (arrow not detected); exp map_id={} ({:.1}, {:.1}) tol={:.1}w",
            exp.expected_map_id, exp.expected_world_x, exp.expected_world_y, exp.pos_tolerance_w
        ));
        return;
    };
    let inliers_str = r
        .inliers_count
        .map(|n| n.to_string())
        .unwrap_or_else(|| "none".to_owned());
    if !r.has_world_coords {
        failures.push(format!(
            "mmap_locate[{variant_label}]: map_id={:?}, pos=none, inliers={inliers_str}, has_world_coords=false (detected={}); exp map_id={} ({:.1}, {:.1}) tol={:.1}w",
            r.map_id, r.detected, exp.expected_map_id, exp.expected_world_x, exp.expected_world_y, exp.pos_tolerance_w
        ));
        return;
    }
    let (actual_x, actual_y) = match (r.world_x, r.world_y) {
        (Some(x), Some(y)) if x.is_finite() && y.is_finite() => (x, y),
        _ => {
            failures.push(format!(
                "mmap_locate[{variant_label}]: map_id={:?}, non-finite world coords ({:?}, {:?}), inliers={inliers_str}, has_world_coords={}",
                r.map_id, r.world_x, r.world_y, r.has_world_coords
            ));
            return;
        }
    };
    let dist_w = (actual_x - exp.expected_world_x).hypot(actual_y - exp.expected_world_y);
    let map_ok = r.map_id == Some(exp.expected_map_id);
    let pos_ok = dist_w <= exp.pos_tolerance_w;
    if !map_ok || !pos_ok {
        failures.push(format!(
            "mmap_locate[{variant_label}]: map_id={:?} (exp {}), pos=({actual_x:.1}, {actual_y:.1}) vs ({:.1}, {:.1}), dist_w={dist_w:.1} (tol {:.1}), inliers={inliers_str}, has_world_coords={}",
            r.map_id,
            exp.expected_map_id,
            exp.expected_world_x,
            exp.expected_world_y,
            exp.pos_tolerance_w,
            r.has_world_coords
        ));
    }
}

fn check_global_relocate_result(
    reloc: &TeyvatGlobalRelocator,
    frame: &FrameBuf,
    exp: &GlobalRelocateExpectation,
    failures: &mut Vec<String>,
) -> String {
    let mut bins = VoteBins::new();
    let cands = reloc.query_candidates_frame(
        frame.as_view(),
        Some(&mut bins),
        DEFAULT_TOP_K,
        exp.min_bin_score,
    );
    let total_votes: usize = bins.values().map(Vec::len).sum();
    let num_des = reloc.num_descriptors();

    if exp.expect_no_match {
        let top_score = cands.first().map_or(0.0, |c| c.score);
        let detail = format!(
            "des={num_des} cands={} total_votes={total_votes} top_score={top_score:.1}",
            cands.len()
        );
        if let Some(top) = cands.first() {
            failures.push(format!(
                "global_relocate[expect_no_match]: unexpected match at ({:.1}, {:.1}) ({detail})",
                top.world_x, top.world_y
            ));
        }
        return detail;
    }

    let tx = exp.expected_world_x.expect("validated expected_world_x");
    let ty = exp.expected_world_y.expect("validated expected_world_y");
    let tol = exp.pos_tolerance_w.expect("validated pos_tolerance_w");
    let votes_near = bins
        .values()
        .flatten()
        .filter(|v| (v.world_x - tx).hypot(v.world_y - ty) <= tol)
        .count();

    let detail = if let Some(top) = cands.first() {
        let dist_w = (top.world_x - tx).hypot(top.world_y - ty);
        format!(
            "des={num_des} votes_near={votes_near}/{total_votes} top_score={:.1} best=({:.1},{:.1}) dist={dist_w:.1}w",
            top.score, top.world_x, top.world_y
        )
    } else {
        format!(
            "des={num_des} votes_near={votes_near}/{total_votes} cands=0 (min_score={:.1})",
            exp.min_bin_score
        )
    };

    match cands.first() {
        None => {
            failures.push(format!(
                "global_relocate: 0 candidates ({detail}; exp=({tx:.1},{ty:.1}) tol={tol:.1}w)"
            ));
        }
        Some(top) => {
            let dist_w = (top.world_x - tx).hypot(top.world_y - ty);
            if dist_w > tol {
                failures.push(format!(
                    "global_relocate: top candidate out of tolerance ({detail}; exp=({tx:.1},{ty:.1}) tol={tol:.1}w)"
                ));
            }
        }
    }
    if votes_near < exp.min_votes_near_target {
        failures.push(format!(
            "global_relocate: votes_near {votes_near} < min_votes_near_target {} ({detail})",
            exp.min_votes_near_target
        ));
    }

    detail
}

fn ensure_bgra8(src: &FrameBuf) -> std::borrow::Cow<'_, FrameBuf> {
    if src.format == PixelFormat::Bgra8 {
        return std::borrow::Cow::Borrowed(src);
    }
    assert_eq!(
        src.format,
        PixelFormat::Bgr8,
        "expected Bgr8 or Bgra8 frame, got {:?}",
        src.format
    );
    let mut out = FrameBuf::new_zeroed(src.width, src.height, PixelFormat::Bgra8);
    let w = src.width as usize;
    for y in 0..src.height as usize {
        let srow = &src.data[y * src.stride..y * src.stride + w * 3];
        let drow = &mut out.data[y * out.stride..y * out.stride + w * 4];
        for (sp, dp) in srow
            .as_chunks::<3>()
            .0
            .iter()
            .zip(drow.as_chunks_mut::<4>().0.iter_mut())
        {
            dp[0] = sp[0];
            dp[1] = sp[1];
            dp[2] = sp[2];
            dp[3] = 255;
        }
    }
    std::borrow::Cow::Owned(out)
}

fn check_minimap_heading_variant(
    variant_label: &str,
    frame: &FrameBuf,
    exp: &MinimapHeadingExpectation,
    failures: &mut Vec<String>,
) {
    if let (Some(exp_b), Some(tol_b)) = (exp.expected_body_deg, exp.body_tolerance_deg) {
        let det = extract_player_arrow_360_frame(frame.as_view());
        match det.heading_deg {
            Some(got) if got.is_finite() => {
                let err = shortest_angle_delta(exp_b, got).abs();
                if err > tol_b {
                    failures.push(format!(
                        "minimap_heading[{variant_label}]: body got {got:.1} deg vs exp {exp_b:.1} deg (err={err:.1} > tol {tol_b:.1}, conf={:.2})",
                        det.confidence
                    ));
                }
            }
            _ => {
                failures.push(format!(
                    "minimap_heading[{variant_label}]: body returned None (exp {exp_b:.1} +/- {tol_b:.1} deg)"
                ));
            }
        }
    }
    if let (Some(exp_c), Some(tol_c)) = (exp.expected_cone_deg, exp.cone_tolerance_deg) {
        let det = extract_camera_view_cone_frame_with_prior(frame.as_view(), exp.cone_prior_deg);
        match det.heading_deg {
            Some(got) if got.is_finite() => {
                let err = shortest_angle_delta(exp_c, got).abs();
                let trust_ok = !exp.require_trusted_cone || det.method.is_trusted();
                if !trust_ok || err > tol_c {
                    failures.push(format!(
                        "minimap_heading[{variant_label}]: cone got {got:.1} deg ({}) vs exp {exp_c:.1} deg (err={err:.1}, tol={tol_c:.1}, conf={:.2}, require_trusted={})",
                        det.method.as_str(),
                        det.confidence,
                        exp.require_trusted_cone
                    ));
                }
            }
            _ => {
                failures.push(format!(
                    "minimap_heading[{variant_label}]: cone returned None ({}, exp {exp_c:.1} +/- {tol_c:.1} deg)",
                    det.method.as_str()
                ));
            }
        }
    }
}

fn build_skipped_result(
    fixture: &FrameFixture,
    fixture_path_str: String,
    resolved_image: Option<String>,
    skip_reason: String,
) -> FrameCheckResult {
    FrameCheckResult {
        name: fixture.name.clone(),
        fixture_path: fixture_path_str,
        resolved_image,
        outcome: FrameOutcome::Skipped,
        known_bug: fixture.known_bug.clone(),
        detail: None,
        failures: Vec::new(),
        skip_reason: Some(skip_reason),
    }
}

fn resolve_png_slot<'a>(
    path: &Path,
    predecoded_pngs: Option<&HashMap<PathBuf, Result<Arc<FrameBuf>, String>>>,
    slot: &'a mut Option<Arc<FrameBuf>>,
    png_decode_ns: &AtomicU64,
) -> Result<&'a FrameBuf, String> {
    if let Some(ref arc) = *slot {
        return Ok(arc.as_ref());
    }
    if let Some(map) = predecoded_pngs
        && let Some(entry) = map.get(path)
    {
        return match entry {
            Ok(arc) => {
                *slot = Some(Arc::clone(arc));
                Ok(slot.as_ref().expect("just set").as_ref())
            }
            Err(err) => Err(err.clone()),
        };
    }
    let t0 = Instant::now();
    let dec = load_png_as_bgra(path);
    png_decode_ns.fetch_add(
        t0.elapsed().as_nanos().min(u64::MAX as u128) as u64,
        Ordering::Relaxed,
    );
    let arc = Arc::new(dec?);
    *slot = Some(arc);
    Ok(slot.as_ref().expect("just set").as_ref())
}

fn resolve_eval_frame<'a>(
    session_buf: Option<&'a FrameBuf>,
    decoded_png_buf: &'a mut Option<Arc<FrameBuf>>,
    resolved_png_path: Option<&Path>,
    predecoded_pngs: Option<&HashMap<PathBuf, Result<Arc<FrameBuf>, String>>>,
    mode_label: &str,
    failures: &mut Vec<String>,
    png_decode_ns: &AtomicU64,
) -> Option<&'a FrameBuf> {
    if let Some(buf) = session_buf {
        return Some(buf);
    }
    if let Some(path) = resolved_png_path {
        if decoded_png_buf.is_none()
            && let Err(err) = resolve_png_slot(path, predecoded_pngs, decoded_png_buf, png_decode_ns)
        {
            failures.push(format!("failed to decode PNG for {mode_label}: {err}"));
            return None;
        }
        return decoded_png_buf.as_deref();
    }
    None
}

pub fn evaluate_fixture(
    fixture: &FrameFixture,
    fixture_path: &Path,
    repo_root: &Path,
    main_checkout: Option<&Path>,
    locator: Option<&MapLocator>,
    missing_data_reason: Option<&str>,
) -> FrameCheckResult {
    let png_decode_ns = AtomicU64::new(0);
    evaluate_fixture_with_sources(
        fixture,
        fixture_path,
        repo_root,
        main_checkout,
        locator,
        missing_data_reason,
        None,
        None,
        None,
        None,
        None,
        &png_decode_ns,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_fixture_with_sources(
    fixture: &FrameFixture,
    fixture_path: &Path,
    repo_root: &Path,
    main_checkout: Option<&Path>,
    locator: Option<&MapLocator>,
    missing_data_reason: Option<&str>,
    predecoded_session_frame: Option<(&Path, &FrameBuf)>,
    session_skip_reason: Option<&str>,
    relocator: Option<&TeyvatGlobalRelocator>,
    relocator_skip_reason: Option<&str>,
    predecoded_pngs: Option<&HashMap<PathBuf, Result<Arc<FrameBuf>, String>>>,
    png_decode_ns: &AtomicU64,
) -> FrameCheckResult {
    let fixture_path_str = fixture_path.display().to_string();
    let mut resolved_image_str: Option<String> = None;
    let mut resolved_png_path: Option<PathBuf> = None;
    let mut session_buf: Option<&FrameBuf> = None;

    if let Some(ref img_rel) = fixture.image {
        let Some(path) = resolve_fixture_image(repo_root, main_checkout, img_rel) else {
            return build_skipped_result(
                fixture,
                fixture_path_str,
                None,
                format!("image not found: {img_rel}"),
            );
        };
        resolved_image_str = Some(path.display().to_string());
        resolved_png_path = Some(path);
    } else if let Some(sf) = &fixture.session_frame {
        if let Some(reason) = session_skip_reason {
            return build_skipped_result(fixture, fixture_path_str, None, reason.to_owned());
        }
        let Some((video_path, buf)) = predecoded_session_frame else {
            return build_skipped_result(
                fixture,
                fixture_path_str,
                None,
                format!(
                    "session frame {}:{} not available",
                    sf.session, sf.frame
                ),
            );
        };
        resolved_image_str = Some(format!("{}#f{}", video_path.display(), sf.frame));
        session_buf = Some(buf);
    }

    if fixture.mmap_locate.is_some() && locator.is_none() {
        return build_skipped_result(
            fixture,
            fixture_path_str,
            resolved_image_str,
            missing_data_reason
                .unwrap_or("required map datasets missing in data_dir")
                .to_owned(),
        );
    }

    if fixture.global_relocate.is_some() && relocator.is_none() {
        return build_skipped_result(
            fixture,
            fixture_path_str,
            resolved_image_str,
            relocator_skip_reason
                .unwrap_or("terrain_n2_v4.npz missing for global_relocate")
                .to_owned(),
        );
    }

    let resolved_prime_image = if let Some(hint) = fixture
        .mmap_locate
        .as_ref()
        .and_then(|m| m.prev_hint.as_ref())
    {
        match resolve_fixture_image(repo_root, main_checkout, &hint.prime_image) {
            Some(p) => Some(p),
            None => {
                return build_skipped_result(
                    fixture,
                    fixture_path_str,
                    resolved_image_str,
                    format!("prime_image not found: {}", hint.prime_image),
                );
            }
        }
    } else {
        None
    };

    let mut failures = Vec::new();
    let mut detail: Option<String> = None;

    // (a) Verify PNG dimensions match fixture width x height (image fixtures only)
    if let Some(ref resolved_image) = resolved_png_path {
        match image::image_dimensions(resolved_image) {
            Ok((img_w, img_h)) => {
                if img_w != fixture.width || img_h != fixture.height {
                    failures.push(format!(
                        "image dimensions mismatch: PNG is {img_w}x{img_h}, fixture expects {}x{}",
                        fixture.width, fixture.height
                    ));
                }
            }
            Err(err) => {
                failures.push(format!(
                    "failed to read PNG dimensions from '{}': {err}",
                    resolved_image.display()
                ));
            }
        }
    }

    // (b) Optional layout / HUD crop checks
    if fixture.has_layout_check() {
        let exp_mm = fixture.expected_minimap_rect.unwrap();
        let exp_pm = fixture.expected_paimon_rect.unwrap();
        let tol = fixture.tolerance_px.unwrap();
        let true_circle = fixture.true_minimap_circle.unwrap();
        match compute_ui_layout(fixture.width, fixture.height, fixture.is_gamepad) {
            Ok(layout) => {
                check_rect_within_tol(
                    "minimap_rect",
                    FixtureRect::from_rect_i32(layout.minimap_rect),
                    exp_mm,
                    tol,
                    &mut failures,
                );
                check_rect_within_tol(
                    "paimon_rect",
                    FixtureRect::from_rect_i32(layout.paimon_rect),
                    exp_pm,
                    tol,
                    &mut failures,
                );
                if fixture.expect_circle_in_crop {
                    let mm = layout.minimap_rect;
                    check_circle_inside_box(
                        "layout.minimap_rect",
                        true_circle,
                        mm.x as f64,
                        mm.y as f64,
                        (mm.x + mm.width) as f64,
                        (mm.y + mm.height) as f64,
                        &mut failures,
                    );

                    let (hud_w, hud_h) = compute_tracker_hud_crop(&layout);
                    check_circle_inside_box(
                        "tracker hud_crop",
                        true_circle,
                        0.0,
                        0.0,
                        hud_w as f64,
                        hud_h as f64,
                        &mut failures,
                    );
                }
            }
            Err(err) => {
                failures.push(format!("compute_ui_layout failed: {err}"));
            }
        }
    }

    let mut decoded_png_buf: Option<Arc<FrameBuf>> = None;

    // (c) Optional M-Map locate checks (original + deterministic +/-2 LSB perturbations)
    if let (Some(exp), Some(loc)) = (&fixture.mmap_locate, locator) {
        let mut prime_decode_ok = true;
        let mut prime_png_buf: Option<Arc<FrameBuf>> = None;
        if let (Some(_), Some(prime_path)) = (&exp.prev_hint, &resolved_prime_image)
            && let Err(err) = resolve_png_slot(
                prime_path,
                predecoded_pngs,
                &mut prime_png_buf,
                png_decode_ns,
            )
        {
            failures.push(format!("failed to decode prime_image for prev_hint: {err}"));
            prime_decode_ok = false;
        }

        let prepare_locator_state = |loc: &MapLocator, failures: &mut Vec<String>| -> bool {
            loc.reset_tracking_state();
            if let (Some(hint), Some(p_buf)) = (&exp.prev_hint, &prime_png_buf) {
                let _ = loc.locate_player_frame(p_buf.as_view(), false, None);
                let got_map = loc.last_map_id();
                let got_pos = loc.last_known_pos();
                let ok = match (got_map, got_pos) {
                    (Some(mid), Some((wx, wy))) => {
                        mid == hint.map_id && (wx - hint.world_x).hypot(wy - hint.world_y) <= 50.0
                    }
                    _ => false,
                };
                if !ok {
                    failures.push(format!(
                        "mmap_locate[prev_hint]: failed to prime state via '{}' (got map_id={got_map:?}, pos={got_pos:?}; exp map_id={} ({:.1}, {:.1}))",
                        hint.prime_image, hint.map_id, hint.world_x, hint.world_y
                    ));
                    return false;
                }
            }
            true
        };

        if prime_decode_ok {
            let orig_opt: Option<&FrameBuf> = if let Some(buf) = session_buf {
                Some(buf)
            } else if let Some(ref resolved_image) = resolved_png_path {
                match resolve_png_slot(
                    resolved_image,
                    predecoded_pngs,
                    &mut decoded_png_buf,
                    png_decode_ns,
                ) {
                    Ok(_) => decoded_png_buf.as_deref(),
                    Err(err) => {
                        failures.push(format!("failed to decode PNG for mmap_locate: {err}"));
                        None
                    }
                }
            } else {
                None
            };
            if let Some(orig_frame) = orig_opt {
                if prepare_locator_state(loc, &mut failures) {
                    let orig_res = loc.locate_player_frame(orig_frame.as_view(), false, None);
                    check_locate_result("orig", orig_res.as_ref(), exp, &mut failures);
                }

                for &seed in &exp.perturb_seeds {
                    let perturbed = perturb_bgra_frame(orig_frame, seed);
                    if prepare_locator_state(loc, &mut failures) {
                        let pert_res = loc.locate_player_frame(perturbed.as_view(), false, None);
                        check_locate_result(
                            &format!("perturb(seed={seed})"),
                            pert_res.as_ref(),
                            exp,
                            &mut failures,
                        );
                    }
                }
            }
        }
    }

    // (d) Optional TeyvatGlobalRelocator crop checks
    if let (Some(exp), Some(reloc)) = (&fixture.global_relocate, relocator)
        && let Some(frame) = resolve_eval_frame(
            session_buf,
            &mut decoded_png_buf,
            resolved_png_path.as_deref(),
            predecoded_pngs,
            "global_relocate",
            &mut failures,
            png_decode_ns,
        )
    {
        detail = Some(check_global_relocate_result(
            reloc,
            frame,
            exp,
            &mut failures,
        ));
    }

    // (e) Optional minimap heading checks (original + deterministic +/-2 LSB perturbations)
    if let Some(mh) = &fixture.minimap_heading
        && let Some(orig_frame) = resolve_eval_frame(
            session_buf,
            &mut decoded_png_buf,
            resolved_png_path.as_deref(),
            predecoded_pngs,
            "minimap_heading",
            &mut failures,
            png_decode_ns,
        )
    {
        check_minimap_heading_variant("orig", orig_frame, mh, &mut failures);
        if !mh.perturb_seeds.is_empty() {
            let bgra_src = ensure_bgra8(orig_frame);
            for &seed in &mh.perturb_seeds {
                let perturbed = perturb_bgra_frame(bgra_src.as_ref(), seed);
                check_minimap_heading_variant(
                    &format!("perturb(seed={seed})"),
                    &perturbed,
                    mh,
                    &mut failures,
                );
            }
        }
    }

    let outcome = classify_outcome(failures.is_empty(), fixture.known_bug.is_some());

    FrameCheckResult {
        name: fixture.name.clone(),
        fixture_path: fixture_path_str,
        resolved_image: resolved_image_str,
        outcome,
        known_bug: fixture.known_bug.clone(),
        detail,
        failures,
        skip_reason: None,
    }
}

pub fn load_fixtures_from_dir(dir: &Path) -> Result<Vec<(PathBuf, FrameFixture)>, String> {
    if !dir.is_dir() {
        return Err(format!(
            "frame fixtures directory does not exist or is not a directory: {}",
            dir.display()
        ));
    }

    let mut json_paths = Vec::new();
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("failed to read fixtures directory '{}': {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read directory entry: {e}"))?;
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            json_paths.push(path);
        }
    }
    json_paths.sort();

    let mut fixtures = Vec::with_capacity(json_paths.len());
    for path in json_paths {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read fixture '{}': {e}", path.display()))?;
        let fixture: FrameFixture = serde_json::from_str(&raw)
            .map_err(|e| format!("invalid fixture JSON '{}': {e}", path.display()))?;
        fixture.validate(&path.display().to_string())?;
        fixtures.push((path, fixture));
    }
    Ok(fixtures)
}

struct RelocatorBuildTarget {
    terrain_sha: String,
    npz_path: PathBuf,
}

type CropBatchSlot = Mutex<Option<Result<HashMap<DecodedFrameKey, FrameBuf>, String>>>;
type RelocatorBuildSlot = Mutex<Option<(Result<Arc<TeyvatGlobalRelocator>, String>, bool)>>;
type PredecodedPngMap = HashMap<PathBuf, Result<Arc<FrameBuf>, String>>;
type PngDecodeSlot = Mutex<Option<Result<Arc<FrameBuf>, String>>>;

struct MissingCropBatch {
    batch: BatchCropKey,
    frames: BTreeSet<usize>,
    cache_keys: HashMap<usize, ([u8; 32], String)>,
}

struct PreparedCrops {
    decoded: HashMap<DecodedFrameKey, FrameBuf>,
    hits: usize,
    total_frames: usize,
    batches: usize,
    wall_s: f64,
}

struct PreparedRelocators {
    results: Vec<Result<Arc<TeyvatGlobalRelocator>, String>>,
    hits: usize,
    _sandbox: Option<TempDirGuard>,
    wall_s: f64,
}

struct FixtureTimingEntry {
    name: String,
    kind: &'static str,
    wall_s: f64,
    ocr_s: f64,
    ocr_calls: u64,
}

fn fixture_eval_weight(f: &FrameFixture) -> u8 {
    if let Some(ref m) = f.mmap_locate {
        if m.prev_hint.is_some() { 4 } else { 3 }
    } else if f.global_relocate.is_some() {
        2
    } else if f.minimap_heading.is_some() {
        1
    } else {
        0
    }
}

fn prepare_session_crops(
    ffmpeg_path: Option<&Path>,
    batch_requests: &BTreeMap<BatchCropKey, BTreeSet<usize>>,
    no_cache: bool,
    crop_cache_dir: &Path,
    effective_jobs: usize,
    cpus: usize,
) -> Result<PreparedCrops, String> {
    let t0 = Instant::now();
    let batches = batch_requests.len();
    let total_frames: usize = batch_requests.values().map(BTreeSet::len).sum();
    let Some(ff) = ffmpeg_path else {
        return Ok(PreparedCrops {
            decoded: HashMap::new(),
            hits: 0,
            total_frames,
            batches,
            wall_s: t0.elapsed().as_secs_f64(),
        });
    };
    if batch_requests.is_empty() {
        return Ok(PreparedCrops {
            decoded: HashMap::new(),
            hits: 0,
            total_frames,
            batches,
            wall_s: t0.elapsed().as_secs_f64(),
        });
    }

    let mut decoded = HashMap::with_capacity(total_frames);
    let mut hits = 0usize;
    let mut missing_batches: Vec<MissingCropBatch> = Vec::new();

    if no_cache {
        for (batch, frames) in batch_requests {
            missing_batches.push(MissingCropBatch {
                batch: batch.clone(),
                frames: frames.clone(),
                cache_keys: HashMap::new(),
            });
        }
    } else {
        let ffmpeg_info = resolve_ffmpeg_version(ff, Some(crop_cache_dir))?;
        let mut video_keys: HashMap<PathBuf, VideoContentKey> = HashMap::new();
        for batch in batch_requests.keys() {
            if !video_keys.contains_key(&batch.video_path) {
                let vk = fingerprint_video_content(&batch.video_path)?;
                video_keys.insert(batch.video_path.clone(), vk);
            }
        }
        for (batch, frames) in batch_requests {
            let vk = &video_keys[&batch.video_path];
            let mut miss_frames = BTreeSet::new();
            let mut miss_keys = HashMap::new();
            for &f in frames {
                let (digest, hex) = crop_frame_cache_key(vk, batch, f, &ffmpeg_info);
                if let Some(frame) = load_cached_crop_frame(
                    crop_cache_dir,
                    &digest,
                    &hex,
                    batch.w as u32,
                    batch.h as u32,
                ) {
                    decoded.insert(
                        DecodedFrameKey {
                            batch: batch.clone(),
                            frame_1based: f,
                        },
                        frame,
                    );
                    hits += 1;
                } else {
                    miss_frames.insert(f);
                    miss_keys.insert(f, (digest, hex));
                }
            }
            if !miss_frames.is_empty() {
                missing_batches.push(MissingCropBatch {
                    batch: batch.clone(),
                    frames: miss_frames,
                    cache_keys: miss_keys,
                });
            }
        }
    }

    if !missing_batches.is_empty() {
        let ff_workers = if effective_jobs > 1 {
            effective_jobs.min(missing_batches.len())
        } else {
            1
        };
        let per_ff_threads = if ff_workers > 4 {
            Some((cpus / ff_workers).max(2))
        } else {
            None
        };

        if ff_workers > 1 {
            let cursor = AtomicUsize::new(0);
            let slot_results: Vec<CropBatchSlot> =
                (0..missing_batches.len()).map(|_| Mutex::new(None)).collect();
            std::thread::scope(|scope| {
                for _ in 0..ff_workers {
                    scope.spawn(|| {
                        loop {
                            let i = cursor.fetch_add(1, Ordering::Relaxed);
                            if i >= missing_batches.len() {
                                break;
                            }
                            let item = &missing_batches[i];
                            let res = decode_video_crop_batch(
                                ff,
                                &item.batch,
                                &item.frames,
                                per_ff_threads,
                            );
                            if !no_cache
                                && let Ok(ref chunk) = res
                            {
                                for (k, frame) in chunk {
                                    if let Some((digest, hex)) = item.cache_keys.get(&k.frame_1based)
                                    {
                                        store_cached_crop_frame(crop_cache_dir, digest, hex, frame);
                                    }
                                }
                            }
                            *slot_results[i].lock().expect("crop slot lock") = Some(res);
                        }
                    });
                }
            });
            for slot in slot_results {
                let res = slot
                    .into_inner()
                    .expect("crop slot unwrap")
                    .expect("missing batch evaluated");
                decoded.extend(res?);
            }
        } else {
            for item in &missing_batches {
                let chunk = decode_video_crop_batch(ff, &item.batch, &item.frames, None)?;
                if !no_cache {
                    for (k, frame) in &chunk {
                        if let Some((digest, hex)) = item.cache_keys.get(&k.frame_1based) {
                            store_cached_crop_frame(crop_cache_dir, digest, hex, frame);
                        }
                    }
                }
                decoded.extend(chunk);
            }
        }
    }

    Ok(PreparedCrops {
        decoded,
        hits,
        total_frames,
        batches,
        wall_s: t0.elapsed().as_secs_f64(),
    })
}

fn build_single_relocator(
    idx: usize,
    target: &RelocatorBuildTarget,
    no_cache: bool,
    relocator_cache_root: &Path,
    sandbox_dir: Option<&Path>,
) -> (Result<Arc<TeyvatGlobalRelocator>, String>, bool) {
    if !no_cache {
        let idx_path = relocator_cache_index_path(
            relocator_cache_root,
            &target.terrain_sha,
            INDEX_VERSION,
            CV_SRC_SHA256,
        );
        let cache_dir = idx_path
            .parent()
            .expect("relocator cache index path has parent dir")
            .to_path_buf();
        let _ = std::fs::create_dir_all(&cache_dir);
        verify_and_prune_relocator_cache_dir(&cache_dir);

        if idx_path.is_file() {
            let fast = TeyvatGlobalRelocator::new_with_fallback(
                None,
                Some(idx_path.clone()),
                false,
                false,
            );
            if fast.is_ready() {
                if !fast.loaded_from_cache()
                    || !cache_dir.join(RELOCATOR_CHECKSUMS_FILENAME).is_file()
                {
                    record_relocator_cache_checksums(&cache_dir);
                }
                let hit = fast.loaded_from_cache();
                return (Ok(Arc::new(fast)), hit);
            }
        }

        let Some(raster) = load_map2_raster_from_npz(&target.npz_path) else {
            return (
                Err(format!(
                    "failed to load map_2_gray/map_2_meta from {}",
                    target.npz_path.display()
                )),
                false,
            );
        };
        let reloc = TeyvatGlobalRelocator::new_with_fallback(
            Some(raster),
            Some(idx_path),
            false,
            false,
        );
        if !reloc.is_ready() {
            return (
                Err(format!(
                    "failed to build global relocator index from {}",
                    target.npz_path.display()
                )),
                false,
            );
        }
        if !reloc.loaded_from_cache()
            || !cache_dir.join(RELOCATOR_CHECKSUMS_FILENAME).is_file()
        {
            record_relocator_cache_checksums(&cache_dir);
        }
        let hit = reloc.loaded_from_cache();
        (Ok(Arc::new(reloc)), hit)
    } else {
        let Some(raster) = load_map2_raster_from_npz(&target.npz_path) else {
            return (
                Err(format!(
                    "failed to load map_2_gray/map_2_meta from {}",
                    target.npz_path.display()
                )),
                false,
            );
        };
        let sb = sandbox_dir.expect("no_cache relocator sandbox must exist");
        let idx_path = sb.join(format!("idx_{idx}_{GLOBAL_INDEX_FILENAME}"));
        let reloc = TeyvatGlobalRelocator::new_with_fallback(
            Some(raster),
            Some(idx_path),
            false,
            false,
        );
        if !reloc.is_ready() {
            return (
                Err(format!(
                    "failed to build global relocator index from {}",
                    target.npz_path.display()
                )),
                false,
            );
        }
        let hit = reloc.loaded_from_cache();
        (Ok(Arc::new(reloc)), hit)
    }
}

fn prepare_relocators(
    targets: &[RelocatorBuildTarget],
    no_cache: bool,
    relocator_cache_root: &Path,
    effective_jobs: usize,
) -> PreparedRelocators {
    let t0 = Instant::now();
    if targets.is_empty() {
        return PreparedRelocators {
            results: Vec::new(),
            hits: 0,
            _sandbox: None,
            wall_s: t0.elapsed().as_secs_f64(),
        };
    }
    let sandbox = if no_cache {
        Some(TempDirGuard::new("reloc_idx"))
    } else {
        None
    };
    let sb_path = sandbox.as_ref().map(|g| g.path.as_path());

    let mut results = Vec::with_capacity(targets.len());
    let mut hits = 0usize;

    if targets.len() > 1 && effective_jobs > 1 {
        let workers = effective_jobs.min(targets.len());
        let cursor = AtomicUsize::new(0);
        let slots: Vec<RelocatorBuildSlot> =
            (0..targets.len()).map(|_| Mutex::new(None)).collect();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let i = cursor.fetch_add(1, Ordering::Relaxed);
                        if i >= targets.len() {
                            break;
                        }
                        let res = build_single_relocator(
                            i,
                            &targets[i],
                            no_cache,
                            relocator_cache_root,
                            sb_path,
                        );
                        *slots[i].lock().expect("reloc slot lock") = Some(res);
                    }
                });
            }
        });
        for slot in slots {
            let (res, hit) = slot
                .into_inner()
                .expect("reloc slot unwrap")
                .expect("relocator target evaluated");
            if hit {
                hits += 1;
            }
            results.push(res);
        }
    } else {
        for (i, target) in targets.iter().enumerate() {
            let (res, hit) =
                build_single_relocator(i, target, no_cache, relocator_cache_root, sb_path);
            if hit {
                hits += 1;
            }
            results.push(res);
        }
    }

    PreparedRelocators {
        results,
        hits,
        _sandbox: sandbox,
        wall_s: t0.elapsed().as_secs_f64(),
    }
}

fn predecode_png_paths(
    paths: &[PathBuf],
    effective_jobs: usize,
) -> (PredecodedPngMap, f64, f64) {
    let wall_t0 = Instant::now();
    if paths.is_empty() {
        return (HashMap::new(), 0.0, 0.0);
    }
    let workers = if effective_jobs > 1 && paths.len() > 1 {
        effective_jobs.min(paths.len())
    } else {
        1
    };
    let sum_ns = AtomicU64::new(0);
    let mut map = HashMap::with_capacity(paths.len());

    if workers > 1 {
        let cursor = AtomicUsize::new(0);
        let slots: Vec<PngDecodeSlot> =
            (0..paths.len()).map(|_| Mutex::new(None)).collect();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let i = cursor.fetch_add(1, Ordering::Relaxed);
                        if i >= paths.len() {
                            break;
                        }
                        let t0 = Instant::now();
                        let dec = load_png_as_bgra(&paths[i]).map(Arc::new);
                        sum_ns.fetch_add(
                            t0.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                            Ordering::Relaxed,
                        );
                        *slots[i].lock().expect("png slot lock") = Some(dec);
                    }
                });
            }
        });
        for (p, slot) in paths.iter().zip(slots) {
            let res = slot
                .into_inner()
                .expect("png slot unwrap")
                .expect("png path decoded");
            map.insert(p.clone(), res);
        }
    } else {
        for p in paths {
            let t0 = Instant::now();
            let dec = load_png_as_bgra(p).map(Arc::new);
            sum_ns.fetch_add(
                t0.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                Ordering::Relaxed,
            );
            map.insert(p.clone(), dec);
        }
    }

    (
        map,
        wall_t0.elapsed().as_secs_f64(),
        sum_ns.load(Ordering::Relaxed) as f64 / 1e9,
    )
}

fn record_and_print_result(report: &mut FramesReport, res: FrameCheckResult, fixture: &FrameFixture) {
    match res.outcome {
        FrameOutcome::Pass => {
            report.pass += 1;
            if let Some(ref det) = res.detail {
                println!(
                    "[{}] {} ({}x{}) -- {det}",
                    res.outcome.tag(),
                    res.name,
                    fixture.width,
                    fixture.height
                );
            } else {
                println!(
                    "[{}] {} ({}x{})",
                    res.outcome.tag(),
                    res.name,
                    fixture.width,
                    fixture.height
                );
            }
        }
        FrameOutcome::Fail => {
            report.fail += 1;
            println!(
                "[{}] {} ({}x{}) -- {}",
                res.outcome.tag(),
                res.name,
                fixture.width,
                fixture.height,
                res.failures.join(" | ")
            );
        }
        FrameOutcome::KnownFail => {
            report.known_fail += 1;
            println!(
                "[{}] {} ({}x{}) -- bug: {} | {}",
                res.outcome.tag(),
                res.name,
                fixture.width,
                fixture.height,
                res.known_bug.as_deref().unwrap_or(""),
                res.failures.join(" | ")
            );
        }
        FrameOutcome::Xpass => {
            report.xpass += 1;
            println!(
                "[{}] {} ({}x{}) -- known_bug unexpectedly passed: {}",
                res.outcome.tag(),
                res.name,
                fixture.width,
                fixture.height,
                res.known_bug.as_deref().unwrap_or("")
            );
        }
        FrameOutcome::Skipped => {
            report.skipped += 1;
            println!(
                "[{}] {} ({}x{}) -- {}",
                res.outcome.tag(),
                res.name,
                fixture.width,
                fixture.height,
                res.skip_reason.as_deref().unwrap_or("missing image")
            );
        }
    }
    report.results.push(res);
}

pub fn run_frames(opts: &FramesOptions) -> Result<FramesReport, String> {
    if opts.jobs == Some(0) {
        return Err("--jobs must be >= 1".to_owned());
    }
    let run_t0 = Instant::now();
    let cpus = std::thread::available_parallelism()
        .map(NonZeroUsize::get)
        .unwrap_or(1);
    let effective_jobs = opts
        .jobs
        .unwrap_or_else(|| (cpus / 2).clamp(2, 12))
        .min(cpus.max(1))
        .max(1);

    let repo_root = match &opts.repo_root {
        Some(p) => p.clone(),
        None => std::env::current_dir()
            .map_err(|e| format!("failed to resolve current directory: {e}"))?,
    };
    let fixtures_dir = if opts.dir.is_absolute() {
        opts.dir.clone()
    } else {
        repo_root.join(&opts.dir)
    };
    let load_t0 = Instant::now();
    let fixtures = load_fixtures_from_dir(&fixtures_dir)?;
    let main_checkout = resolve_main_checkout(&repo_root);
    let load_fixtures_s = load_t0.elapsed().as_secs_f64();

    let needs_locator = fixtures.iter().any(|(_, f)| f.mmap_locate.is_some());
    let has_session_fixtures = fixtures.iter().any(|(_, f)| f.session_frame.is_some());
    let sessions_dir = if has_session_fixtures {
        resolve_sessions_dir(&repo_root, main_checkout.as_deref(), opts.sessions_dir.as_deref())
    } else {
        None
    };

    if has_session_fixtures
        && let Some(ref ff) = opts.ffmpeg_path
        && (!ff.is_absolute() || !ff.is_file())
    {
        return Err(format!(
            "--ffmpeg must be an existing absolute file path (never resolved from PATH): {}",
            ff.display()
        ));
    }

    // Batch-decode plan grouped by (video_path, crop_rect).
    let mut batch_requests: BTreeMap<BatchCropKey, BTreeSet<usize>> = BTreeMap::new();
    let mut fixture_session_keys: Vec<Option<DecodedFrameKey>> = vec![None; fixtures.len()];
    let mut fixture_session_skips: Vec<Option<String>> = vec![None; fixtures.len()];

    for (idx, (_, fixture)) in fixtures.iter().enumerate() {
        let Some(sf) = &fixture.session_frame else {
            continue;
        };
        if opts.ffmpeg_path.is_none() {
            fixture_session_skips[idx] =
                Some("ffmpeg path not provided (--ffmpeg) for session_frame".to_owned());
            continue;
        }
        let Some(ref sdir) = sessions_dir else {
            fixture_session_skips[idx] = Some(format!(
                "sessions directory not found for '{}'",
                sf.session
            ));
            continue;
        };
        let video_path = sdir.join(&sf.session).join("video.mkv");
        if !video_path.is_file() {
            fixture_session_skips[idx] = Some(format!(
                "session video not found: {}",
                video_path.display()
            ));
            continue;
        }
        let crop_rect = if sf.crop_minimap {
            let lay = compute_ui_layout(fixture.width, fixture.height, fixture.is_gamepad)
                .map_err(|e| format!("compute_ui_layout failed: {e}"))?;
            lay.minimap_rect
        } else {
            RectI32 {
                x: 0,
                y: 0,
                width: fixture.width as i32,
                height: fixture.height as i32,
            }
        };
        let batch_key = BatchCropKey {
            video_path,
            x: crop_rect.x,
            y: crop_rect.y,
            w: crop_rect.width,
            h: crop_rect.height,
        };
        batch_requests
            .entry(batch_key.clone())
            .or_default()
            .insert(sf.frame);
        fixture_session_keys[idx] = Some(DecodedFrameKey {
            batch: batch_key,
            frame_1based: sf.frame,
        });
    }

    // Relocator build plan deduplicated by terrain_n2_v4.npz content hash.
    let fallback_terrain_dir = resolve_data_dir_with_check(
        &repo_root,
        main_checkout.as_deref(),
        &opts.data_dir,
        has_terrain_n2_dataset,
    );
    let mut fixture_relocator_skips: Vec<Option<String>> = vec![None; fixtures.len()];
    let mut fixture_reloc_target_idx: Vec<Option<usize>> = vec![None; fixtures.len()];
    let mut dir_sha_cache: HashMap<PathBuf, Result<String, String>> = HashMap::new();
    let mut target_idx_by_sha: HashMap<String, usize> = HashMap::new();
    let mut reloc_targets: Vec<RelocatorBuildTarget> = Vec::new();

    for (idx, (_, fixture)) in fixtures.iter().enumerate() {
        if fixture.global_relocate.is_none() || fixture_session_skips[idx].is_some() {
            continue;
        }
        let mut candidate_dir: Option<PathBuf> = None;
        if let (Some(sf), Some(sdir)) = (&fixture.session_frame, &sessions_dir) {
            let sess_data = sdir.join(&sf.session).join("assets_cache").join("data");
            if has_terrain_n2_dataset(&sess_data) {
                candidate_dir = Some(sess_data);
            }
        }
        let eff_dir = candidate_dir.or_else(|| fallback_terrain_dir.clone());
        let Some(data_dir) = eff_dir else {
            fixture_relocator_skips[idx] = Some(format!(
                "terrain_n2_v4.npz missing in data_dir '{}'",
                opts.data_dir.display()
            ));
            continue;
        };
        let npz_path = data_dir.join("terrain_n2_v4.npz");
        let sha_res = dir_sha_cache
            .entry(data_dir)
            .or_insert_with(|| {
                sha256_file(&npz_path).map_err(|e| {
                    format!(
                        "failed to hash terrain dataset '{}': {e}",
                        npz_path.display()
                    )
                })
            })
            .clone();
        match sha_res {
            Ok(terrain_sha) => {
                let target_idx = match target_idx_by_sha.get(&terrain_sha) {
                    Some(&existing) => existing,
                    None => {
                        let new_idx = reloc_targets.len();
                        target_idx_by_sha.insert(terrain_sha.clone(), new_idx);
                        reloc_targets.push(RelocatorBuildTarget {
                            terrain_sha,
                            npz_path,
                        });
                        new_idx
                    }
                };
                fixture_reloc_target_idx[idx] = Some(target_idx);
            }
            Err(err) => {
                fixture_relocator_skips[idx] = Some(err);
            }
        }
    }

    // Collect unique PNG paths needed for pixel-level checks.
    let mut unique_png_set: BTreeSet<PathBuf> = BTreeSet::new();
    for (idx, (_, fixture)) in fixtures.iter().enumerate() {
        if fixture_session_skips[idx].is_some() {
            continue;
        }
        let needs_pixels = fixture.mmap_locate.is_some()
            || fixture.global_relocate.is_some()
            || fixture.minimap_heading.is_some();
        if !needs_pixels {
            continue;
        }
        if let Some(ref img_rel) = fixture.image
            && let Some(p) = resolve_fixture_image(&repo_root, main_checkout.as_deref(), img_rel)
        {
            unique_png_set.insert(p);
        }
        if let Some(hint) = fixture
            .mmap_locate
            .as_ref()
            .and_then(|m| m.prev_hint.as_ref())
            && let Some(p) =
                resolve_fixture_image(&repo_root, main_checkout.as_deref(), &hint.prime_image)
        {
            unique_png_set.insert(p);
        }
    }
    let unique_png_paths: Vec<PathBuf> = unique_png_set.into_iter().collect();

    let crop_cache_dir = opts
        .crop_cache_dir
        .clone()
        .unwrap_or_else(default_frames_crop_cache_dir);
    let relocator_cache_root = opts
        .relocator_cache_dir
        .clone()
        .unwrap_or_else(default_relocator_cache_dir);

    // Overlapped setup: locator init + ffmpeg crop cache/decode + relocator index + PNG decode.
    let setup_t0 = Instant::now();
    let (locator_res, crops_res, reloc_res, png_res) = if effective_jobs > 1 {
        std::thread::scope(|scope| {
            let loc_handle = scope.spawn(|| -> (Option<MapLocator>, Option<String>, f64) {
                let t0 = Instant::now();
                if !needs_locator {
                    return (None, None, 0.0);
                }
                match resolve_data_dir(&repo_root, main_checkout.as_deref(), &opts.data_dir) {
                    Some(resolved_data) => (
                        Some(build_frame_locator_template(&resolved_data)),
                        None,
                        t0.elapsed().as_secs_f64(),
                    ),
                    None => (
                        None,
                        Some(format!(
                            "required map datasets missing in data_dir '{}' (need {})",
                            opts.data_dir.display(),
                            gh_core::assets::REQUIRED_ASSETS.join(", ")
                        )),
                        t0.elapsed().as_secs_f64(),
                    ),
                }
            });
            let crop_handle = scope.spawn(|| {
                prepare_session_crops(
                    opts.ffmpeg_path.as_deref(),
                    &batch_requests,
                    opts.no_cache,
                    &crop_cache_dir,
                    effective_jobs,
                    cpus,
                )
            });
            let reloc_handle = scope.spawn(|| {
                prepare_relocators(
                    &reloc_targets,
                    opts.no_cache,
                    &relocator_cache_root,
                    effective_jobs,
                )
            });
            let png_handle =
                scope.spawn(|| predecode_png_paths(&unique_png_paths, effective_jobs));

            (
                loc_handle.join().expect("locator setup worker panicked"),
                crop_handle.join().expect("crop setup worker panicked"),
                reloc_handle.join().expect("relocator setup worker panicked"),
                png_handle.join().expect("png decode setup worker panicked"),
            )
        })
    } else {
        let loc_tuple = {
            let t0 = Instant::now();
            if !needs_locator {
                (None, None, 0.0)
            } else {
                match resolve_data_dir(&repo_root, main_checkout.as_deref(), &opts.data_dir) {
                    Some(resolved_data) => (
                        Some(build_frame_locator_template(&resolved_data)),
                        None,
                        t0.elapsed().as_secs_f64(),
                    ),
                    None => (
                        None,
                        Some(format!(
                            "required map datasets missing in data_dir '{}' (need {})",
                            opts.data_dir.display(),
                            gh_core::assets::REQUIRED_ASSETS.join(", ")
                        )),
                        t0.elapsed().as_secs_f64(),
                    ),
                }
            }
        };
        let crops = prepare_session_crops(
            opts.ffmpeg_path.as_deref(),
            &batch_requests,
            opts.no_cache,
            &crop_cache_dir,
            1,
            cpus,
        );
        let relocs = prepare_relocators(&reloc_targets, opts.no_cache, &relocator_cache_root, 1);
        let pngs = predecode_png_paths(&unique_png_paths, 1);
        (loc_tuple, crops, relocs, pngs)
    };
    let setup_wall_s = setup_t0.elapsed().as_secs_f64();

    let (locator_template, missing_data_reason, locator_init_s) = locator_res;
    let prepared_crops = crops_res?;
    let prepared_relocs = reloc_res;
    let (predecoded_pngs, png_wall_s, png_sum_s) = png_res;

    let mut fixture_relocators: Vec<Option<Arc<TeyvatGlobalRelocator>>> =
        vec![None; fixtures.len()];
    for (idx, target_opt) in fixture_reloc_target_idx.iter().enumerate() {
        let Some(t_idx) = *target_opt else {
            continue;
        };
        match &prepared_relocs.results[t_idx] {
            Ok(reloc) => fixture_relocators[idx] = Some(Arc::clone(reloc)),
            Err(err) => fixture_relocator_skips[idx] = Some(err.clone()),
        }
    }

    let ocr_counters = Arc::new(OcrTimingCounters::default());
    let png_decode_ns = AtomicU64::new(0);
    let eval_t0 = Instant::now();

    let eval_slots: Vec<(FrameCheckResult, FixtureTimingEntry)> = if effective_jobs == 1
        || fixtures.len() <= 1
    {
        let serial_loc = locator_template
            .as_ref()
            .map(|tpl| tpl.clone_for_session(try_create_timing_ocr(&ocr_counters)));
        fixtures
            .iter()
            .enumerate()
            .map(|(idx, (path, fixture))| {
                let predecoded = fixture_session_keys[idx].as_ref().and_then(|k| {
                    prepared_crops
                        .decoded
                        .get(k)
                        .map(|buf| (k.batch.video_path.as_path(), buf))
                });
                let (ocr_c0, ocr_ns0) = THREAD_OCR_TIMING.with(|c| c.get());
                let fx_t0 = Instant::now();
                let res = evaluate_fixture_with_sources(
                    fixture,
                    path,
                    &repo_root,
                    main_checkout.as_deref(),
                    serial_loc.as_ref(),
                    missing_data_reason.as_deref(),
                    predecoded,
                    fixture_session_skips[idx].as_deref(),
                    fixture_relocators[idx].as_deref(),
                    fixture_relocator_skips[idx].as_deref(),
                    Some(&predecoded_pngs),
                    &png_decode_ns,
                );
                let fx_s = fx_t0.elapsed().as_secs_f64();
                let (ocr_c1, ocr_ns1) = THREAD_OCR_TIMING.with(|c| c.get());
                let timing = FixtureTimingEntry {
                    name: res.name.clone(),
                    kind: fixture_kind_label(fixture),
                    wall_s: fx_s,
                    ocr_s: (ocr_ns1 - ocr_ns0) as f64 / 1e9,
                    ocr_calls: ocr_c1 - ocr_c0,
                };
                (res, timing)
            })
            .collect()
    } else {
        let mut work_order: Vec<usize> = (0..fixtures.len()).collect();
        work_order.sort_by(|&a, &b| {
            fixture_eval_weight(&fixtures[b].1)
                .cmp(&fixture_eval_weight(&fixtures[a].1))
                .then_with(|| a.cmp(&b))
        });
        let eval_workers = effective_jobs.min(fixtures.len());
        let worker_cv_threads = (cpus / eval_workers).max(1);
        let cursor = AtomicUsize::new(0);
        let slots: Vec<Mutex<Option<(FrameCheckResult, FixtureTimingEntry)>>> =
            (0..fixtures.len()).map(|_| Mutex::new(None)).collect();

        std::thread::scope(|scope| {
            for _ in 0..eval_workers {
                scope.spawn(|| {
                    let pool = rayon::ThreadPoolBuilder::new()
                        .num_threads(worker_cv_threads)
                        .build()
                        .ok();
                    let run_worker = || {
                        let worker_loc = locator_template.as_ref().map(|tpl| {
                            tpl.clone_for_session(try_create_timing_ocr(&ocr_counters))
                        });
                        loop {
                            let pos = cursor.fetch_add(1, Ordering::Relaxed);
                            if pos >= work_order.len() {
                                break;
                            }
                            let idx = work_order[pos];
                            let (ref path, ref fixture) = fixtures[idx];
                            let predecoded = fixture_session_keys[idx].as_ref().and_then(|k| {
                                prepared_crops
                                    .decoded
                                    .get(k)
                                    .map(|buf| (k.batch.video_path.as_path(), buf))
                            });
                            let (ocr_c0, ocr_ns0) = THREAD_OCR_TIMING.with(|c| c.get());
                            let fx_t0 = Instant::now();
                            let res = evaluate_fixture_with_sources(
                                fixture,
                                path,
                                &repo_root,
                                main_checkout.as_deref(),
                                worker_loc.as_ref(),
                                missing_data_reason.as_deref(),
                                predecoded,
                                fixture_session_skips[idx].as_deref(),
                                fixture_relocators[idx].as_deref(),
                                fixture_relocator_skips[idx].as_deref(),
                                Some(&predecoded_pngs),
                                &png_decode_ns,
                            );
                            let fx_s = fx_t0.elapsed().as_secs_f64();
                            let (ocr_c1, ocr_ns1) = THREAD_OCR_TIMING.with(|c| c.get());
                            let timing = FixtureTimingEntry {
                                name: res.name.clone(),
                                kind: fixture_kind_label(fixture),
                                wall_s: fx_s,
                                ocr_s: (ocr_ns1 - ocr_ns0) as f64 / 1e9,
                                ocr_calls: ocr_c1 - ocr_c0,
                            };
                            *slots[idx].lock().expect("eval slot lock") = Some((res, timing));
                        }
                    };
                    if let Some(ref p) = pool {
                        p.install(run_worker);
                    } else {
                        run_worker();
                    }
                });
            }
        });

        slots
            .into_iter()
            .map(|s| {
                s.into_inner()
                    .expect("eval slot unwrap")
                    .expect("fixture evaluated")
            })
            .collect()
    };

    let eval_wall_s = eval_t0.elapsed().as_secs_f64();
    let eval_mode = if effective_jobs == 1 || fixtures.len() <= 1 {
        "serial"
    } else {
        "per-thread"
    };

    let mut report = FramesReport {
        pass: 0,
        fail: 0,
        known_fail: 0,
        xpass: 0,
        skipped: 0,
        results: Vec::with_capacity(fixtures.len()),
    };
    let mut fixture_timings: Vec<FixtureTimingEntry> = Vec::with_capacity(fixtures.len());
    for ((res, timing), (_, fixture)) in eval_slots.into_iter().zip(fixtures.iter()) {
        record_and_print_result(&mut report, res, fixture);
        fixture_timings.push(timing);
    }

    if let Some(ref out_path) = opts.json_out {
        write_json_atomic(out_path, &report)
            .map_err(|e| format!("failed to write json report '{}': {e}", out_path.display()))?;
    }

    let eval_sum_s: f64 = fixture_timings.iter().map(|x| x.wall_s).sum();
    let fallback_png_s = png_decode_ns.load(Ordering::Relaxed) as f64 / 1e9;
    let png_decode_s = png_wall_s + fallback_png_s;
    let (ocr_calls, ocr_s) = ocr_counters.stats();
    let total_s = run_t0.elapsed().as_secs_f64();

    println!("{}", report.summary_line());
    println!("=== Frames Timing Breakdown ===");
    println!(
        "Phases: total={total_s:.2}s | load_fixtures={load_fixtures_s:.2}s | setup_wall={setup_wall_s:.2}s | locator_init={locator_init_s:.2}s | ffmpeg_crops={:.2}s (batches={}, frames={}, hit={}/{}) | relocator_index={:.2}s (hit={}/{}) | png_decode={png_decode_s:.2}s (sum={png_sum_s:.2}s, unique={}) | eval_wall={eval_wall_s:.2}s (sum={eval_sum_s:.2}s, jobs={effective_jobs}) | ocr={ocr_s:.2}s (calls={ocr_calls}, mode={eval_mode})",
        prepared_crops.wall_s,
        prepared_crops.batches,
        prepared_crops.total_frames,
        prepared_crops.hits,
        prepared_crops.total_frames,
        prepared_relocs.wall_s,
        prepared_relocs.hits,
        prepared_relocs.results.len(),
        unique_png_paths.len(),
    );
    fixture_timings.sort_by(|a, b| {
        b.wall_s
            .total_cmp(&a.wall_s)
            .then_with(|| a.name.cmp(&b.name))
    });
    println!("Slowest fixtures (top 10):");
    for entry in fixture_timings.iter().take(10) {
        println!(
            "  {:<12} {:<44} wall={:>5.2}s  ocr={:>5.2}s ({} calls)",
            entry.kind, entry.name, entry.wall_s, entry.ocr_s, entry.ocr_calls
        );
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gh_cv::locator::TerrainRaster;
    use image::{ImageBuffer, Rgb};

    fn write_solid_png(path: &Path, width: u32, height: u32) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::new(width, height);
        img.save(path).expect("save png");
    }

    fn write_fixture_json(dir: &Path, filename: &str, fixture: &FrameFixture) -> PathBuf {
        std::fs::create_dir_all(dir).expect("create fixtures dir");
        let path = dir.join(filename);
        let text = serde_json::to_string_pretty(fixture).expect("serialize fixture");
        std::fs::write(&path, text).expect("write fixture json");
        path
    }

    fn base_1080p_fixture(name: &str, image_rel: &str) -> FrameFixture {
        FrameFixture {
            schema_version: FRAME_FIXTURE_SCHEMA_VERSION,
            name: name.to_owned(),
            description: "1080p control".to_owned(),
            notes: "synthetic unit test fixture".to_owned(),
            image: Some(image_rel.to_owned()),
            session_frame: None,
            width: 1920,
            height: 1080,
            is_gamepad: false,
            known_bug: None,
            expected_minimap_rect: Some(FixtureRect {
                x: 59,
                y: 15,
                width: 218,
                height: 218,
            }),
            expected_paimon_rect: Some(FixtureRect {
                x: 25,
                y: 12,
                width: 68,
                height: 77,
            }),
            tolerance_px: Some(2),
            true_minimap_circle: Some(FixtureCircle {
                cx: 168.0,
                cy: 124.0,
                radius: 107.0,
            }),
            expect_circle_in_crop: true,
            mmap_locate: None,
            global_relocate: None,
            minimap_heading: None,
        }
    }

    fn base_mmap_fixture(name: &str, image_rel: &str) -> FrameFixture {
        FrameFixture {
            schema_version: FRAME_FIXTURE_SCHEMA_VERSION,
            name: name.to_owned(),
            description: "mmap locate unit test".to_owned(),
            notes: "synthetic mmap fixture".to_owned(),
            image: Some(image_rel.to_owned()),
            session_frame: None,
            width: 2560,
            height: 1440,
            is_gamepad: false,
            known_bug: None,
            expected_minimap_rect: None,
            expected_paimon_rect: None,
            tolerance_px: None,
            true_minimap_circle: None,
            expect_circle_in_crop: true,
            mmap_locate: Some(MMapLocateExpectation {
                expected_map_id: 40,
                expected_world_x: 5072.0,
                expected_world_y: -174.0,
                pos_tolerance_w: 50.0,
                prev_hint: None,
                perturb_seeds: vec![101, 202],
            }),
            global_relocate: None,
            minimap_heading: None,
        }
    }

    fn mock_locate_result(
        has_world_coords: bool,
        map_id: Option<i32>,
        world_x: Option<f64>,
        world_y: Option<f64>,
        inliers_count: Option<usize>,
    ) -> LocateResult {
        LocateResult {
            detected: true,
            has_world_coords,
            map_id,
            map_name: None,
            area_id: None,
            area_name: None,
            world_x,
            world_y,
            lat: world_y,
            lng: world_x,
            pixel_x: 1280.0,
            pixel_y: 720.0,
            heading: 0.0,
            scale: Some(1.0),
            inliers_count,
            rmse: Some(1.0),
            is_underground: false,
            in_game_is_underground: Some(false),
            floor_idx: 0,
            total_floors: 1,
            active_floor_idx: 0,
            surface_idx: 0,
            floor_name: "G".to_owned(),
            floor_short: "G".to_owned(),
            hoyolab_floor_name: None,
            group_id: None,
            group_name: None,
            floor_id: None,
            has_layers: false,
            zoom_ratio_t: Some(0.5),
            candidates: None,
            inliers: None,
            slider_res: None,
            region_text: None,
            target_map_id: None,
            target_area_id: None,
            slot_types: None,
            reason: None,
            debug_included: false,
        }
    }

    #[test]
    fn outcome_pass_on_matching_1080p_fixture() {
        let tmp = TempDirGuard::new("pass");
        let img_rel = "scratch/test_1080p.png";
        write_solid_png(&tmp.path.join(img_rel), 1920, 1080);
        let fixtures_dir = tmp.path.join("tests/frame_fixtures");
        let f = base_1080p_fixture("pass_case", img_rel);
        write_fixture_json(&fixtures_dir, "01_pass.json", &f);

        let report = run_frames(&FramesOptions {
            dir: fixtures_dir,
            repo_root: Some(tmp.path.clone()),
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            ..FramesOptions::default()
        })
        .expect("run_frames");
        assert_eq!(report.pass, 1);
        assert_eq!(report.fail, 0);
        assert_eq!(report.known_fail, 0);
        assert_eq!(report.xpass, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(
            report.summary_line(),
            "Frames: pass 1 | fail 0 | known-fail 0 | xpass 0 | skipped 0"
        );
    }

    #[test]
    fn outcome_fail_when_rect_exceeds_tolerance() {
        let tmp = TempDirGuard::new("fail");
        let img_rel = "scratch/test_fail.png";
        write_solid_png(&tmp.path.join(img_rel), 1920, 1080);
        let fixtures_dir = tmp.path.join("tests/frame_fixtures");
        let mut f = base_1080p_fixture("fail_case", img_rel);
        f.expected_paimon_rect.as_mut().unwrap().x = 97;
        write_fixture_json(&fixtures_dir, "01_fail.json", &f);

        let report = run_frames(&FramesOptions {
            dir: fixtures_dir,
            repo_root: Some(tmp.path.clone()),
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            ..FramesOptions::default()
        })
        .expect("run_frames");
        assert_eq!(report.fail, 1);
        assert_eq!(report.results[0].outcome, FrameOutcome::Fail);
        assert!(
            report.results[0]
                .failures
                .iter()
                .any(|m| m.contains("paimon_rect mismatch"))
        );
    }

    #[test]
    fn outcome_known_fail_when_failing_fixture_has_known_bug() {
        let tmp = TempDirGuard::new("known_fail");
        let img_rel = "scratch/test_known_fail.png";
        write_solid_png(&tmp.path.join(img_rel), 1920, 1080);
        let fixtures_dir = tmp.path.join("tests/frame_fixtures");
        let mut f = base_1080p_fixture("known_fail_case", img_rel);
        f.known_bug = Some("synthetic mismatch for known-fail classification".to_owned());
        f.expected_minimap_rect.as_mut().unwrap().x = 200;
        f.expected_paimon_rect.as_mut().unwrap().x = 166;
        write_fixture_json(&fixtures_dir, "01_known_fail.json", &f);

        let report = run_frames(&FramesOptions {
            dir: fixtures_dir,
            repo_root: Some(tmp.path.clone()),
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            ..FramesOptions::default()
        })
        .expect("run_frames");
        assert_eq!(report.fail, 0);
        assert_eq!(report.known_fail, 1);
        assert_eq!(report.results[0].outcome, FrameOutcome::KnownFail);
    }

    #[test]
    fn outcome_xpass_when_known_bug_fixture_passes() {
        let tmp = TempDirGuard::new("xpass");
        let img_rel = "scratch/test_xpass.png";
        write_solid_png(&tmp.path.join(img_rel), 1920, 1080);
        let fixtures_dir = tmp.path.join("tests/frame_fixtures");
        let mut f = base_1080p_fixture("xpass_case", img_rel);
        f.known_bug = Some("bug already fixed".to_owned());
        write_fixture_json(&fixtures_dir, "01_xpass.json", &f);

        let report = run_frames(&FramesOptions {
            dir: fixtures_dir,
            repo_root: Some(tmp.path.clone()),
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            ..FramesOptions::default()
        })
        .expect("run_frames");
        assert_eq!(report.xpass, 1);
        assert_eq!(report.fail, 0);
        assert_eq!(report.results[0].outcome, FrameOutcome::Xpass);
    }

    #[test]
    fn outcome_skipped_when_image_is_missing() {
        let tmp = TempDirGuard::new("skipped");
        let fixtures_dir = tmp.path.join("tests/frame_fixtures");
        let f = base_1080p_fixture("missing_img_case", "scratch/does_not_exist.png");
        write_fixture_json(&fixtures_dir, "01_missing.json", &f);

        let report = run_frames(&FramesOptions {
            dir: fixtures_dir,
            repo_root: Some(tmp.path.clone()),
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            ..FramesOptions::default()
        })
        .expect("run_frames");
        assert_eq!(report.skipped, 1);
        assert_eq!(report.pass, 0);
        assert_eq!(report.fail, 0);
        assert_eq!(report.results[0].outcome, FrameOutcome::Skipped);
        assert!(report.results[0].skip_reason.is_some());
    }

    #[test]
    fn outcome_fail_when_true_minimap_circle_is_clipped_by_layout_or_hud_crop() {
        let tmp = TempDirGuard::new("circle_clip");
        let img_rel = "scratch/test_circle_clip.png";
        write_solid_png(&tmp.path.join(img_rel), 1920, 1080);
        let fixtures_dir = tmp.path.join("tests/frame_fixtures");
        let mut f = base_1080p_fixture("circle_clip_case", img_rel);
        // Rects still match 1080p layout, but circle extends past minimap_rect (277) and hud_crop (325)
        f.true_minimap_circle = Some(FixtureCircle {
            cx: 241.0,
            cy: 124.0,
            radius: 106.5,
        });
        write_fixture_json(&fixtures_dir, "01_circle_clip.json", &f);

        let report = run_frames(&FramesOptions {
            dir: fixtures_dir,
            repo_root: Some(tmp.path.clone()),
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            ..FramesOptions::default()
        })
        .expect("run_frames");
        assert_eq!(report.fail, 1);
        assert_eq!(report.results[0].outcome, FrameOutcome::Fail);
        let joined = report.results[0].failures.join(" | ");
        assert!(
            joined.contains("layout.minimap_rect") && joined.contains("tracker hud_crop"),
            "expected both minimap_rect and hud_crop clip failures, got: {joined}"
        );
    }

    #[test]
    fn schema_rejects_unknown_fields() {
        let tmp = TempDirGuard::new("unknown_field");
        let fixtures_dir = tmp.path.join("tests/frame_fixtures");
        std::fs::create_dir_all(&fixtures_dir).expect("create dir");
        let bad_json = r#"{
            "schema_version": 1,
            "name": "bad",
            "description": "bad",
            "notes": "bad",
            "image": "scratch/a.png",
            "width": 1920,
            "height": 1080,
            "expected_minimap_rect": { "x": 59, "y": 15, "width": 218, "height": 218 },
            "expected_paimon_rect": { "x": 25, "y": 12, "width": 68, "height": 77 },
            "tolerance_px": 2,
            "true_minimap_circle": { "cx": 168.0, "cy": 124.0, "radius": 107.0 },
            "unexpected_extra": true
        }"#;
        std::fs::write(fixtures_dir.join("bad.json"), bad_json).expect("write bad json");

        let err = load_fixtures_from_dir(&fixtures_dir).expect_err("unknown field must fail");
        assert!(err.contains("unknown field"));
    }

    #[test]
    fn schema_validates_mmap_locate_and_check_modes() {
        // Missing both layout and mmap_locate
        let mut neither = base_mmap_fixture("neither", "scratch/a.png");
        neither.mmap_locate = None;
        let err = neither.validate("neither.json").expect_err("must reject empty check mode");
        assert!(err.contains("at least one check mode"), "unexpected error: {err}");

        // Partial layout fields
        let mut partial = base_mmap_fixture("partial", "scratch/a.png");
        partial.tolerance_px = Some(4);
        let err = partial.validate("partial.json").expect_err("must reject partial layout fields");
        assert!(err.contains("must all be present or all omitted"), "unexpected error: {err}");

        // Non-positive pos_tolerance_w
        let mut bad_tol = base_mmap_fixture("bad_tol", "scratch/a.png");
        bad_tol.mmap_locate.as_mut().unwrap().pos_tolerance_w = 0.0;
        let err = bad_tol.validate("bad_tol.json").expect_err("must reject zero tolerance");
        assert!(err.contains("pos_tolerance_w"), "unexpected error: {err}");

        // Non-finite pos_tolerance_w
        let mut nan_tol = base_mmap_fixture("nan_tol", "scratch/a.png");
        nan_tol.mmap_locate.as_mut().unwrap().pos_tolerance_w = f64::NAN;
        let err = nan_tol.validate("nan_tol.json").expect_err("must reject NaN tolerance");
        assert!(err.contains("pos_tolerance_w"), "unexpected error: {err}");

        // Bad prev_hint (empty prime_image, traversal path, non-finite coords)
        let mut bad_prime = base_mmap_fixture("bad_prime", "scratch/a.png");
        bad_prime.mmap_locate.as_mut().unwrap().prev_hint = Some(PrevWorldHint {
            map_id: 40,
            world_x: 5072.0,
            world_y: -174.0,
            prime_image: "../outside.png".to_owned(),
        });
        let err = bad_prime
            .validate("bad_prime.json")
            .expect_err("must reject traversal prime_image");
        assert!(err.contains("prev_hint.prime_image"), "unexpected error: {err}");

        let mut bad_hint_xy = base_mmap_fixture("bad_hint_xy", "scratch/a.png");
        bad_hint_xy.mmap_locate.as_mut().unwrap().prev_hint = Some(PrevWorldHint {
            map_id: 40,
            world_x: f64::INFINITY,
            world_y: -174.0,
            prime_image: "scratch/prime.png".to_owned(),
        });
        let err = bad_hint_xy
            .validate("bad_hint_xy.json")
            .expect_err("must reject non-finite prev_hint coords");
        assert!(err.contains("prev_hint world_x/y"), "unexpected error: {err}");

        // Valid mmap-only fixture
        let valid = base_mmap_fixture("valid_mmap", "scratch/a.png");
        valid.validate("valid.json").expect("valid mmap fixture should pass");
    }

    #[test]
    fn perturb_bgra_frame_is_deterministic_and_bounded_within_2_lsb() {
        let mut src = FrameBuf::new_zeroed(16, 16, PixelFormat::Bgra8);
        for (i, px) in src.data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            // Include boundary values 0, 1, 254, 255 to exercise saturation
            px[0] = (i % 256) as u8;
            px[1] = if i % 4 == 0 { 0 } else if i % 4 == 1 { 255 } else { 128 };
            px[2] = ((i * 7) % 256) as u8;
            px[3] = 200; // non-255 input alpha must become 255
        }

        let p1 = perturb_bgra_frame(&src, 101);
        let p2 = perturb_bgra_frame(&src, 101);
        let p3 = perturb_bgra_frame(&src, 202);

        assert_eq!(p1.data, p2.data, "same seed must produce bit-exact output");
        assert_ne!(p1.data, p3.data, "different seeds must produce distinct output");

        let mut any_nonzero_delta = false;
        for (sp, dp) in src
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .zip(p1.data.as_chunks::<4>().0.iter())
        {
            for ch in 0..3 {
                let delta = dp[ch] as i16 - sp[ch] as i16;
                assert!(
                    (-2..=2).contains(&delta),
                    "channel {ch} delta {delta} outside [-2, 2] (src={}, dst={})",
                    sp[ch],
                    dp[ch]
                );
                if delta != 0 {
                    any_nonzero_delta = true;
                }
            }
            assert_eq!(dp[3], 255, "alpha must be preserved at 255");
        }
        assert!(any_nonzero_delta, "perturbation must modify pixel values");
    }

    #[test]
    fn mmap_locate_outcome_classification_handles_pass_fail_known_fail_xpass() {
        let exp = MMapLocateExpectation {
            expected_map_id: 40,
            expected_world_x: 5072.0,
            expected_world_y: -174.0,
            pos_tolerance_w: 50.0,
            prev_hint: None,
            perturb_seeds: vec![101, 202],
        };

        // Pass (within tolerance & matching map_id)
        let mut f = Vec::new();
        let good = mock_locate_result(true, Some(40), Some(5080.0), Some(-170.0), Some(11));
        check_locate_result("orig", Some(&good), &exp, &mut f);
        assert!(f.is_empty(), "expected pass, got {f:?}");
        assert_eq!(classify_outcome(f.is_empty(), false), FrameOutcome::Pass);
        assert_eq!(classify_outcome(f.is_empty(), true), FrameOutcome::Xpass);

        // Fail on position drift -> KnownFail when known_bug is set
        let mut f = Vec::new();
        let bad_pos = mock_locate_result(true, Some(40), Some(4889.0), Some(-186.0), Some(3));
        check_locate_result("orig", Some(&bad_pos), &exp, &mut f);
        assert_eq!(f.len(), 1);
        assert!(f[0].contains("dist_w=") && f[0].contains("inliers=3"));
        assert_eq!(classify_outcome(f.is_empty(), false), FrameOutcome::Fail);
        assert_eq!(classify_outcome(f.is_empty(), true), FrameOutcome::KnownFail);

        // Fail on wrong map_id even if coords match
        let mut f = Vec::new();
        let bad_map = mock_locate_result(true, Some(2), Some(5072.0), Some(-174.0), Some(5));
        check_locate_result("perturb(seed=101)", Some(&bad_map), &exp, &mut f);
        assert_eq!(f.len(), 1);
        assert!(f[0].contains("perturb(seed=101)") && f[0].contains("map_id=Some(2)"));

        // Fail on has_world_coords = false and None
        let mut f = Vec::new();
        let no_world = mock_locate_result(false, None, None, None, None);
        check_locate_result("orig", Some(&no_world), &exp, &mut f);
        check_locate_result("perturb(seed=202)", None, &exp, &mut f);
        assert_eq!(f.len(), 2);
        assert!(f[0].contains("has_world_coords=false"));
        assert!(f[1].contains("returned None"));
    }

    #[test]
    fn outcome_skipped_when_mmap_data_dir_is_missing() {
        let tmp = TempDirGuard::new("missing_data");
        let img_rel = "scratch/test_mmap.png";
        write_solid_png(&tmp.path.join(img_rel), 2560, 1440);
        let fixtures_dir = tmp.path.join("tests/frame_fixtures");
        let f = base_mmap_fixture("mmap_missing_data", img_rel);
        write_fixture_json(&fixtures_dir, "01_mmap.json", &f);

        let report = run_frames(&FramesOptions {
            dir: fixtures_dir,
            repo_root: Some(tmp.path.clone()),
            data_dir: tmp.path.join("nonexistent_data"),
            ..FramesOptions::default()
        })
        .expect("run_frames");
        assert_eq!(report.skipped, 1);
        assert_eq!(report.pass, 0);
        assert_eq!(report.fail, 0);
        assert_eq!(report.results[0].outcome, FrameOutcome::Skipped);
        assert!(
            report.results[0]
                .skip_reason
                .as_deref()
                .unwrap_or("")
                .contains("datasets missing")
        );
    }

    #[test]
    fn schema_validates_session_frame_and_global_relocate() {
        let mut both_sources = base_mmap_fixture("both", "scratch/a.png");
        both_sources.session_frame = Some(SessionFrameSource {
            session: "sess_demo".to_owned(),
            frame: 1,
            crop_minimap: true,
        });
        assert!(both_sources.validate("both.json").is_err());

        let mut traversal = FrameFixture {
            schema_version: FRAME_FIXTURE_SCHEMA_VERSION,
            name: "trav".to_owned(),
            description: "bad".to_owned(),
            notes: "bad".to_owned(),
            image: None,
            session_frame: Some(SessionFrameSource {
                session: "../escape".to_owned(),
                frame: 1,
                crop_minimap: true,
            }),
            width: 2560,
            height: 1440,
            is_gamepad: false,
            known_bug: None,
            expected_minimap_rect: None,
            expected_paimon_rect: None,
            tolerance_px: None,
            true_minimap_circle: None,
            expect_circle_in_crop: true,
            mmap_locate: None,
            global_relocate: Some(GlobalRelocateExpectation {
                expected_world_x: None,
                expected_world_y: None,
                pos_tolerance_w: None,
                min_bin_score: 3.5,
                min_votes_near_target: 0,
                expect_no_match: true,
            }),
            minimap_heading: None,
        };
        assert!(traversal.validate("trav.json").is_err());

        traversal.session_frame.as_mut().unwrap().session = "sess_demo".to_owned();
        traversal.session_frame.as_mut().unwrap().frame = 0;
        assert!(traversal.validate("zero_frame.json").is_err());

        traversal.session_frame.as_mut().unwrap().frame = 5;
        traversal.validate("ok_neg.json").expect("valid negative global_relocate");

        let mut missing_coords = traversal.clone();
        missing_coords.global_relocate.as_mut().unwrap().expect_no_match = false;
        assert!(missing_coords.validate("missing_coords.json").is_err());
    }

    fn make_synthetic_terrain_and_crop_128() -> (Vec<u8>, Arc<TerrainRaster>, FrameBuf) {
        // Synthetic textured 128x128 raster centered at world (5426, 4402)
        let mut gray_vec = vec![0u8; 128 * 128];
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next_u64 = || {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        for y in 0..128 {
            for x in 0..128 {
                let xf = x as f64;
                let yf = y as f64;
                let base = 115.0
                    + 45.0 * (xf * 0.17).sin() * (yf * 0.13).cos()
                    + 35.0 * (xf * 0.29 - yf * 0.23).cos();
                gray_vec[y * 128 + x] = base.clamp(15.0, 235.0) as u8;
            }
        }
        for _ in 0..70 {
            let cx = (next_u64() % 96 + 16) as isize;
            let cy = (next_u64() % 96 + 16) as isize;
            let rad = (next_u64() % 5 + 3) as isize;
            let col = (next_u64() % 180 + 40) as u8;
            for dy in -rad..=rad {
                for dx in -rad..=rad {
                    if dx * dx + dy * dy <= rad * rad {
                        gray_vec[(cy + dy) as usize * 128 + (cx + dx) as usize] = col;
                    }
                }
            }
        }
        let full_gray = FrameBuf {
            width: 128,
            height: 128,
            stride: 128,
            format: PixelFormat::Gray8,
            data: gray_vec.clone(),
        };
        let gray = gh_cv::ops::color::frame_view_to_gray_array(full_gray.as_view())
            .expect("gray array");
        let raster = Arc::new(TerrainRaster {
            gray,
            meta: [7.0, 6.0, -2.0, 2000.0, 2000.0],
        });
        let mut crop = FrameBuf::new_zeroed(90, 90, PixelFormat::Bgr8);
        for y in 0..90 {
            for x in 0..90 {
                let v = gray_vec[(y + 19) * 128 + (x + 19)];
                let off = (y * 90 + x) * 3;
                crop.data[off] = v;
                crop.data[off + 1] = v;
                crop.data[off + 2] = v;
            }
        }
        (gray_vec, raster, crop)
    }

    #[test]
    fn global_relocate_check_handles_pass_fail_neg_and_skipped() {
        let (_gray_vec, raster, crop) = make_synthetic_terrain_and_crop_128();
        let tmp = TempDirGuard::new("gr_eval");
        let idx_path = tmp.path.join(GLOBAL_INDEX_FILENAME);
        let reloc = TeyvatGlobalRelocator::new(Some(raster), Some(idx_path), false);
        assert!(reloc.is_ready());

        let exp_match = GlobalRelocateExpectation {
            expected_world_x: Some(5426.0),
            expected_world_y: Some(4402.0),
            pos_tolerance_w: Some(240.0),
            min_bin_score: 1.0,
            min_votes_near_target: 1,
            expect_no_match: false,
        };
        let mut failures = Vec::new();
        let det_pass = check_global_relocate_result(&reloc, &crop, &exp_match, &mut failures);
        assert!(failures.is_empty(), "expected pass, got {failures:?} ({det_pass})");

        let flat = FrameBuf::new_zeroed(90, 90, PixelFormat::Bgr8);
        let exp_neg = GlobalRelocateExpectation {
            expected_world_x: None,
            expected_world_y: None,
            pos_tolerance_w: None,
            min_bin_score: DEFAULT_MIN_BIN_SCORE,
            min_votes_near_target: 0,
            expect_no_match: true,
        };
        let mut neg_failures = Vec::new();
        let _ = check_global_relocate_result(&reloc, &flat, &exp_neg, &mut neg_failures);
        assert!(neg_failures.is_empty(), "flat negative failed: {neg_failures:?}");

        let mut fail_flat = Vec::new();
        let _ = check_global_relocate_result(&reloc, &flat, &exp_match, &mut fail_flat);
        assert!(!fail_flat.is_empty(), "flat frame must fail positive match");

        // session_frame fixture without --ffmpeg must report Skipped (never Pass)
        let fixtures_dir = tmp.path.join("tests/frame_fixtures");
        let sf_fix = FrameFixture {
            schema_version: FRAME_FIXTURE_SCHEMA_VERSION,
            name: "session_skipped".to_owned(),
            description: "skip without ffmpeg".to_owned(),
            notes: "unit test".to_owned(),
            image: None,
            session_frame: Some(SessionFrameSource {
                session: "sess_missing".to_owned(),
                frame: 1,
                crop_minimap: true,
            }),
            width: 2560,
            height: 1440,
            is_gamepad: false,
            known_bug: None,
            expected_minimap_rect: None,
            expected_paimon_rect: None,
            tolerance_px: None,
            true_minimap_circle: None,
            expect_circle_in_crop: true,
            mmap_locate: None,
            global_relocate: Some(exp_neg),
            minimap_heading: None,
        };
        write_fixture_json(&fixtures_dir, "01_sf.json", &sf_fix);
        let skip_report = run_frames(&FramesOptions {
            dir: fixtures_dir,
            repo_root: Some(tmp.path.clone()),
            data_dir: tmp.path.join("nonexistent_data"),
            ..FramesOptions::default()
        })
        .expect("run_frames");
        assert_eq!(skip_report.skipped, 1);
        assert_eq!(skip_report.pass, 0);
        assert_eq!(skip_report.fail, 0);
    }

    #[test]
    fn schema_validates_minimap_heading_fields() {
        let mut f = base_mmap_fixture("mh_empty", "scratch/a.png");
        f.mmap_locate = None;
        f.width = 291;
        f.height = 291;
        f.minimap_heading = Some(MinimapHeadingExpectation {
            expected_body_deg: None,
            body_tolerance_deg: None,
            expected_cone_deg: None,
            cone_tolerance_deg: None,
            cone_prior_deg: None,
            require_trusted_cone: true,
            perturb_seeds: vec![],
        });
        assert!(
            f.validate("mh_empty.json")
                .expect_err("empty minimap_heading must fail")
                .contains("expected_body_deg")
        );

        let mut f_missing_tol = f.clone();
        f_missing_tol.minimap_heading.as_mut().unwrap().expected_body_deg = Some(90.0);
        assert!(
            f_missing_tol
                .validate("mh_tol.json")
                .expect_err("missing body_tolerance_deg must fail")
                .contains("body_tolerance_deg")
        );

        let mut f_bad_cone_tol = f.clone();
        f_bad_cone_tol.minimap_heading.as_mut().unwrap().expected_cone_deg = Some(120.0);
        f_bad_cone_tol
            .minimap_heading
            .as_mut()
            .unwrap()
            .cone_tolerance_deg = Some(-1.0);
        assert!(
            f_bad_cone_tol
                .validate("mh_cone_tol.json")
                .expect_err("non-positive cone_tolerance_deg must fail")
                .contains("cone_tolerance_deg")
        );
    }

    #[test]
    fn minimap_heading_outcome_pass_and_fail_on_synthetic_crop() {
        let tmp = TempDirGuard::new("minimap_heading");
        let img_rel = "scratch/mh_crop.png";
        let sz = 212u32;
        write_synthetic_minimap_heading_png(&tmp.path.join(img_rel), sz);

        let fixtures_dir = tmp.path.join("tests/frame_fixtures");
        let pass_fx = FrameFixture {
            schema_version: FRAME_FIXTURE_SCHEMA_VERSION,
            name: "mh_pass".to_owned(),
            description: "synthetic crop pass".to_owned(),
            notes: "arrow=0, cone=90".to_owned(),
            image: Some(img_rel.to_owned()),
            session_frame: None,
            width: sz,
            height: sz,
            is_gamepad: false,
            known_bug: None,
            expected_minimap_rect: None,
            expected_paimon_rect: None,
            tolerance_px: None,
            true_minimap_circle: None,
            expect_circle_in_crop: true,
            mmap_locate: None,
            global_relocate: None,
            minimap_heading: Some(MinimapHeadingExpectation {
                expected_body_deg: Some(0.0),
                body_tolerance_deg: Some(6.0),
                expected_cone_deg: Some(90.0),
                cone_tolerance_deg: Some(5.0),
                cone_prior_deg: None,
                require_trusted_cone: true,
                perturb_seeds: vec![101],
            }),
        };
        write_fixture_json(&fixtures_dir, "01_pass.json", &pass_fx);

        let rep_pass = run_frames(&FramesOptions {
            dir: fixtures_dir.clone(),
            repo_root: Some(tmp.path.clone()),
            data_dir: tmp.path.join("no_data_needed"),
            ..FramesOptions::default()
        })
        .expect("run_frames pass");
        assert_eq!(rep_pass.pass, 1, "failures: {:?}", rep_pass.results[0].failures);

        let mut fail_fx = pass_fx;
        fail_fx.name = "mh_fail".to_owned();
        fail_fx
            .minimap_heading
            .as_mut()
            .unwrap()
            .expected_body_deg = Some(180.0);
        write_fixture_json(&fixtures_dir, "01_pass.json", &fail_fx);
        let rep_fail = run_frames(&FramesOptions {
            dir: fixtures_dir,
            repo_root: Some(tmp.path.clone()),
            data_dir: tmp.path.join("no_data_needed"),
            ..FramesOptions::default()
        })
        .expect("run_frames fail");
        assert_eq!(rep_fail.fail, 1);
    }

    fn write_synthetic_minimap_heading_png(path: &Path, sz: u32) {
        let c = sz as f64 * 0.5;
        let mut img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::new(sz, sz);
        for y in 0..sz {
            for x in 0..sz {
                let dx = x as f64 - c;
                let dy = y as f64 - c;
                let r = dx.hypot(dy);
                let ang = ((dx.atan2(-dy).to_degrees()) + 360.0) % 360.0;
                let mut rgb = [
                    (55.0 + 14.0 * ((x + y) as f64 / 21.0).sin()) as u8,
                    (75.0 + 18.0 * (x as f64 / 13.0).cos()) as u8,
                    (45.0 + 16.0 * (x as f64 / 17.0).sin()) as u8,
                ];
                let d_cone = ((ang - 90.0 + 180.0).rem_euclid(360.0) - 180.0).abs();
                if r >= 20.0 && r <= c * 0.92 && d_cone <= 45.0 {
                    for ch in &mut rgb {
                        *ch = (0.75 * (*ch as f64) + 63.75).round() as u8;
                    }
                }
                let in_left = (-8.5..=0.0).contains(&dx)
                    && dy >= (-13.0 + (22.0 / 8.5) * (-dx))
                    && dy <= (4.0 - (5.0 / 8.5) * dx);
                let in_right = (0.0..=8.5).contains(&dx)
                    && dy >= (-13.0 + (22.0 / 8.5) * dx)
                    && dy <= (4.0 - (5.0 / 8.5) * (-dx));
                if in_left || in_right {
                    rgb = [0, 240, 255];
                }
                img.put_pixel(x, y, Rgb(rgb));
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        img.save(path).expect("save synthetic minimap png");
    }

    #[test]
    fn crop_cache_roundtrip_key_sensitivity_and_corruption_recovery() {
        let tmp = TempDirGuard::new("crop_cache");
        let cache_dir = tmp.path.join("crop_cache");
        let video_path = tmp.path.join("video.mkv");
        std::fs::write(&video_path, b"synthetic-video-payload-v1").expect("write video");

        let mut frame = FrameBuf::new_zeroed(16, 12, PixelFormat::Bgr8);
        for (i, b) in frame.data.iter_mut().enumerate() {
            *b = ((i * 17 + 5) % 256) as u8;
        }
        let batch = BatchCropKey {
            video_path: video_path.clone(),
            x: 78,
            y: 20,
            w: 16,
            h: 12,
        };
        let ff_info = FfmpegVersionInfo {
            path: "ffmpeg-test.exe".to_owned(),
            len: 123_456,
            mtime_ns: 999_999,
            version: "ffmpeg-test-build-a".to_owned(),
        };

        let vk1 = fingerprint_video_content(&video_path).expect("fingerprint video 1");
        let (digest1, hex1) = crop_frame_cache_key(&vk1, &batch, 1, &ff_info);
        assert!(load_cached_crop_frame(&cache_dir, &digest1, &hex1, 16, 12).is_none());

        store_cached_crop_frame(&cache_dir, &digest1, &hex1, &frame);
        let hit = load_cached_crop_frame(&cache_dir, &digest1, &hex1, 16, 12)
            .expect("expected exact crop cache hit");
        assert_eq!(hit.width, frame.width);
        assert_eq!(hit.height, frame.height);
        assert_eq!(hit.format, frame.format);
        assert_eq!(hit.data, frame.data);

        // Mutating video content, crop rect, frame index, or ffmpeg version must miss.
        std::fs::write(&video_path, b"synthetic-video-payload-v2").expect("mutate video");
        let vk2 = fingerprint_video_content(&video_path).expect("fingerprint video 2");
        let (digest_v2, hex_v2) = crop_frame_cache_key(&vk2, &batch, 1, &ff_info);
        assert_ne!(digest1, digest_v2);
        assert!(load_cached_crop_frame(&cache_dir, &digest_v2, &hex_v2, 16, 12).is_none());

        let mut batch_crop_diff = batch.clone();
        batch_crop_diff.x += 1;
        let (digest_rect, _) = crop_frame_cache_key(&vk1, &batch_crop_diff, 1, &ff_info);
        assert_ne!(digest1, digest_rect);

        let (digest_frame, _) = crop_frame_cache_key(&vk1, &batch, 2, &ff_info);
        assert_ne!(digest1, digest_frame);

        let mut ff_v2 = ff_info.clone();
        ff_v2.version = "ffmpeg-test-build-b".to_owned();
        let (digest_ff, _) = crop_frame_cache_key(&vk1, &batch, 1, &ff_v2);
        assert_ne!(digest1, digest_ff);

        // 1-byte flip in payload -> cache miss + corrupt file deleted.
        let cached_path = crop_cache_file_path(&cache_dir, &hex1);
        let mut blob = std::fs::read(&cached_path).expect("read cached crop");
        let last = blob.len() - 1;
        blob[last] ^= 0x01;
        std::fs::write(&cached_path, &blob).expect("corrupt payload byte");
        assert!(load_cached_crop_frame(&cache_dir, &digest1, &hex1, 16, 12).is_none());
        assert!(!cached_path.exists(), "corrupt crop file must be deleted");

        // Bad magic, truncation, and mismatched key digest -> deleted.
        store_cached_crop_frame(&cache_dir, &digest1, &hex1, &frame);
        let mut bad_magic = std::fs::read(&cached_path).expect("read cached crop");
        bad_magic[0] = b'X';
        std::fs::write(&cached_path, &bad_magic).expect("corrupt magic");
        assert!(load_cached_crop_frame(&cache_dir, &digest1, &hex1, 16, 12).is_none());
        assert!(!cached_path.exists());

        store_cached_crop_frame(&cache_dir, &digest1, &hex1, &frame);
        let mut truncated = std::fs::read(&cached_path).expect("read cached crop");
        truncated.truncate(40);
        std::fs::write(&cached_path, &truncated).expect("truncate crop");
        assert!(load_cached_crop_frame(&cache_dir, &digest1, &hex1, 16, 12).is_none());
        assert!(!cached_path.exists());

        store_cached_crop_frame(&cache_dir, &digest1, &hex1, &frame);
        assert!(load_cached_crop_frame(&cache_dir, &digest_v2, &hex1, 16, 12).is_none());
        assert!(!cached_path.exists());
    }

    #[test]
    fn relocator_cache_persists_hits_and_rebuilds_after_corruption() {
        let (gray_vec, _raster, crop) = make_synthetic_terrain_and_crop_128();
        let tmp = TempDirGuard::new("reloc_cache_persist");
        let data_dir = tmp.path.join("data");
        std::fs::create_dir_all(&data_dir).expect("create data dir");
        let npz_path = data_dir.join("terrain_n2_v4.npz");
        let mut npz = gh_core::npz::NpzArchive::new();
        npz.insert(
            "map_2_gray",
            gh_core::npz::NpyArray::from_u8(vec![128, 128], gray_vec).expect("gray array"),
        );
        npz.insert(
            "map_2_meta",
            gh_core::npz::NpyArray::from_f32(vec![5], vec![7.0, 6.0, -2.0, 2000.0, 2000.0])
                .expect("meta array"),
        );
        npz.write_file_atomic(&npz_path).expect("write terrain npz");

        let img_rel = "scratch/crop_90x90.png";
        let img_abs = tmp.path.join(img_rel);
        std::fs::create_dir_all(img_abs.parent().unwrap()).expect("create img dir");
        let mut rgb_img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::new(90, 90);
        for y in 0..90u32 {
            for x in 0..90u32 {
                let off = ((y as usize) * 90 + (x as usize)) * 3;
                rgb_img.put_pixel(
                    x,
                    y,
                    Rgb([crop.data[off + 2], crop.data[off + 1], crop.data[off]]),
                );
            }
        }
        rgb_img.save(&img_abs).expect("save crop png");

        let fixtures_dir = tmp.path.join("tests/frame_fixtures");
        let fx = FrameFixture {
            schema_version: FRAME_FIXTURE_SCHEMA_VERSION,
            name: "synthetic_global_reloc".to_owned(),
            description: "synthetic persistent relocator cache test".to_owned(),
            notes: "test".to_owned(),
            image: Some(img_rel.to_owned()),
            session_frame: None,
            width: 90,
            height: 90,
            is_gamepad: false,
            known_bug: None,
            expected_minimap_rect: None,
            expected_paimon_rect: None,
            tolerance_px: None,
            true_minimap_circle: None,
            expect_circle_in_crop: true,
            mmap_locate: None,
            global_relocate: Some(GlobalRelocateExpectation {
                expected_world_x: Some(5426.0),
                expected_world_y: Some(4402.0),
                pos_tolerance_w: Some(240.0),
                min_bin_score: 1.0,
                min_votes_near_target: 1,
                expect_no_match: false,
            }),
            minimap_heading: None,
        };
        write_fixture_json(&fixtures_dir, "01_reloc.json", &fx);

        let cache_root = tmp.path.join("reloc_cache");
        let terrain_sha = sha256_file(&npz_path).expect("hash terrain npz");
        let idx_path =
            relocator_cache_index_path(&cache_root, &terrain_sha, INDEX_VERSION, CV_SRC_SHA256);
        let cache_dir = idx_path.parent().unwrap().to_path_buf();

        let opts = FramesOptions {
            dir: fixtures_dir,
            repo_root: Some(tmp.path.clone()),
            data_dir,
            relocator_cache_dir: Some(cache_root),
            ..FramesOptions::default()
        };

        let rep_cold = run_frames(&opts).expect("cold run_frames");
        assert_eq!(rep_cold.pass, 1, "cold failures: {:?}", rep_cold.results);
        assert!(idx_path.is_file(), "cached index must be persisted");
        assert!(
            cache_dir.join(RELOCATOR_CHECKSUMS_FILENAME).is_file(),
            "checksums.json must be recorded"
        );

        let rep_warm = run_frames(&opts).expect("warm run_frames");
        assert_eq!(rep_warm.pass, 1);
        assert_eq!(rep_warm.results[0].detail, rep_cold.results[0].detail);
        let verify_warm = TeyvatGlobalRelocator::new_with_fallback(
            None,
            Some(idx_path.clone()),
            false,
            false,
        );
        assert!(verify_warm.is_ready());
        assert!(verify_warm.loaded_from_cache());

        // Corrupt 1 byte of cached index -> verify_and_prune deletes it, run_frames rebuilds atomically.
        let mut bytes = std::fs::read(&idx_path).expect("read cached index");
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x01;
        std::fs::write(&idx_path, &bytes).expect("corrupt cached index");

        let rep_rebuilt = run_frames(&opts).expect("rebuilt run_frames");
        assert_eq!(rep_rebuilt.pass, 1);
        assert_eq!(rep_rebuilt.results[0].detail, rep_cold.results[0].detail);

        verify_and_prune_relocator_cache_dir(&cache_dir);
        assert!(
            idx_path.is_file(),
            "rebuilt index checksum must match updated checksums.json"
        );
    }

    #[test]
    fn parallel_evaluation_matches_serial_and_ocr_concurrency_is_safe() {
        let tmp = TempDirGuard::new("par_vs_ser");
        let layout_img = "scratch/layout_1920x1080.png";
        write_solid_png(&tmp.path.join(layout_img), 1920, 1080);
        let mm_img = "scratch/mh_212.png";
        write_synthetic_minimap_heading_png(&tmp.path.join(mm_img), 212);

        let fixtures_dir = tmp.path.join("tests/frame_fixtures");
        let layout_pass = base_1080p_fixture("01_layout_pass", layout_img);
        write_fixture_json(&fixtures_dir, "01_layout_pass.json", &layout_pass);

        let mut layout_fail = base_1080p_fixture("02_layout_fail", layout_img);
        layout_fail.expected_paimon_rect.as_mut().unwrap().x = 97;
        write_fixture_json(&fixtures_dir, "02_layout_fail.json", &layout_fail);

        for i in 0..4 {
            let mut mh = base_mmap_fixture(&format!("0{}_mh", i + 3), mm_img);
            mh.mmap_locate = None;
            mh.width = 212;
            mh.height = 212;
            mh.minimap_heading = Some(MinimapHeadingExpectation {
                expected_body_deg: Some(if i == 3 { 180.0 } else { 0.0 }),
                body_tolerance_deg: Some(6.0),
                expected_cone_deg: Some(90.0),
                cone_tolerance_deg: Some(5.0),
                cone_prior_deg: None,
                require_trusted_cone: true,
                perturb_seeds: vec![101, 202],
            });
            write_fixture_json(&fixtures_dir, &format!("0{}_mh.json", i + 3), &mh);
        }

        let rep_serial = run_frames(&FramesOptions {
            dir: fixtures_dir.clone(),
            repo_root: Some(tmp.path.clone()),
            data_dir: tmp.path.join("no_data_needed"),
            jobs: Some(1),
            ..FramesOptions::default()
        })
        .expect("serial run_frames");
        let rep_parallel = run_frames(&FramesOptions {
            dir: fixtures_dir,
            repo_root: Some(tmp.path.clone()),
            data_dir: tmp.path.join("no_data_needed"),
            jobs: Some(4),
            ..FramesOptions::default()
        })
        .expect("parallel run_frames");

        assert_eq!(rep_serial.pass, rep_parallel.pass);
        assert_eq!(rep_serial.fail, rep_parallel.fail);
        assert_eq!(rep_serial.known_fail, rep_parallel.known_fail);
        assert_eq!(rep_serial.xpass, rep_parallel.xpass);
        assert_eq!(rep_serial.skipped, rep_parallel.skipped);
        assert_eq!(rep_serial.results.len(), rep_parallel.results.len());
        for (a, b) in rep_serial.results.iter().zip(rep_parallel.results.iter()) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.outcome, b.outcome);
            assert_eq!(a.failures, b.failures);
            assert_eq!(a.detail, b.detail);
            assert_eq!(a.skip_reason, b.skip_reason);
        }

        // Prove per-thread WindowsOcrService concurrency is error-free and deterministic.
        let Ok(base_svc) = WindowsOcrService::try_new() else {
            return;
        };
        let manifest_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .map(Path::to_path_buf);
        let main_checkout = manifest_root
            .as_deref()
            .and_then(resolve_main_checkout);
        let ocr_sample = manifest_root
            .as_deref()
            .and_then(|root| resolve_fixture_image(root, main_checkout.as_deref(), "scratch/ocr_query_0.png"))
            .and_then(|p| load_png_as_bgra(&p).ok())
            .unwrap_or_else(|| {
                let mut f = FrameBuf::new_zeroed(160, 48, PixelFormat::Bgra8);
                f.data.fill(255);
                f
            });
        let expected_text = base_svc
            .recognize_text(ocr_sample.as_view())
            .expect("baseline WindowsOcrService::recognize_text");

        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..4 {
                handles.push(scope.spawn(|| {
                    let svc = WindowsOcrService::try_new().expect("worker WindowsOcrService");
                    barrier.wait();
                    for _ in 0..4 {
                        let got = svc
                            .recognize_text(ocr_sample.as_view())
                            .expect("concurrent worker recognize_text");
                        assert_eq!(got, expected_text);
                    }
                }));
            }
            for h in handles {
                h.join().expect("OCR concurrency worker panicked");
            }
        });
    }
}
