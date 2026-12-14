//! Hybrid minimap local tracker, 4-state FSM, 2-zoom/floor hysteresis, Paimon auto-bootstrap,
//! Follow-View `-theta_mm_to_ref`, bounded `phaseCorrelate`, and daemon worker (`src/minimap_tracker.py`).

use crate::global_relocator::{TeyvatGlobalRelocator, VoteBins};
use crate::heading360::{
    CONE_STATIC_SECTOR_TOP3_THRESH, CameraHeadingFuser, CircularAngleSmoother, FuserSource,
    InnerConeSectorGrid, extract_camera_view_cone_with_prior, extract_player_arrow_360,
    has_non_opaque_alpha, inner_cone_sector_profile, inner_cone_sector_top3_diff,
    shortest_angle_delta, wrap_angle_360,
};
use crate::image_io::DecodedImage;
use crate::minimap_clean::{
    compute_minimap_icon_mask_with_halo, compute_radial_cave_interior_mask,
    deblend_camera_cone_and_vignette_u8,
};
use crate::ops::color::{bgr_px_to_gray, bgr_to_gray, bgr_to_hsv, frame_view_to_array3};
use crate::ops::filters::clahe_u8;
use crate::ops::flann::{bf_knn_match_l2, lowe_ratio_filter};
use crate::ops::morph::{
    draw_filled_circle_f32, draw_filled_ellipse_sector_f32, draw_filled_ellipse_sector_u8,
};
use crate::ops::ncc::{
    fft2d_c64, match_template_f32, match_template_masked_f32, match_template_masked_u8,
    min_max_loc_f32, next_smooth_fft_len, plan_fft_pair_f64,
};
use crate::ops::orb::{OrbExtractor, OrbParams, bf_knn_match_hamming};
use crate::ops::phase_correlate::create_hanning_window;
use crate::ops::ransac_similarity::estimate_affine_partial_2d_ransac;
use crate::ops::resize::{resize_f32, resize_u8, resize_u8_hwc};
use crate::ops::sift::SiftExtractor;
use crate::ops::sobel::sobel_magnitude_u8_f32;
use crate::ops::warp::{get_rotation_matrix_2d, invert_affine_transform, warp_affine_u8};
use crate::ops::{BorderMode, CvError, CvResult, Interpolation, KeyPoint, TemplateMatchMode};
use crate::tile_cache::{
    ALPHA_TRANSPARENT_CUTOFF, LruTerrainTileCache, OverlayBounds,
    extract_underground_patch_gray, extract_underground_patch_gray_and_alpha,
    overlay_bytes_to_gray_and_alpha,
};
use gh_core::frame::{FrameView, PixelFormat, RectI32};
use gh_core::multimap::{FloorOverlayRecord, MultimapDb};
use gh_core::npz::{NpyArray, NpyData, NpzArchive};
use gh_core::traits::UndergroundOverlaySource;
use gh_core::ui_layout::{GAMEPAD_HUD_SCALE, UiLayout, compute_ui_layout, detect_hdr_clipping};
use ndarray::{Array2, Array3, ArrayView2, ArrayView3, s};
use rustfft::num_complex::Complex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const STATE_LOST: &str = "LOST";
pub const STATE_ACQUIRING: &str = "ACQUIRING";
pub const STATE_TRACKING: &str = "TRACKING";
pub const STATE_RELOCATING: &str = "RELOCATING";

pub const MODE_LOCK_DIRECTION: &str = "lock_direction";
pub const MODE_FOLLOW_VIEW: &str = "follow_view";

pub const ZOOM_OPEN_WORLD: &str = "open_world";
pub const ZOOM_CITY: &str = "city";

/// Measured Genshin cyan player-arrow rotation pivot in 1920x1080 Unity CanvasScaler
/// continuous pixel-edge coordinates (calibrated across 427 real 1440p frames at 0.31 px
/// median residual plus 5 Natlan 1440p captures). `MINIMAP_RECT_DESKTOP_1080P` center is
/// `(168.0, 124.0)`, while the true arrow pivot sits at `(168.0, 124.70)`; integer rect
/// rounding at 1440p shifts the crop center an additional `+0.50 px` in X.
pub const MINIMAP_PIVOT_DESKTOP_1080P: (f64, f64) = (168.0, 124.70);
pub const MINIMAP_PIVOT_GAMEPAD_1080P: (f64, f64) = (208.0, 136.0);

/// Dual-space phase-correlate keyframe promotion threshold (in phase-grid pixels).
/// Smaller shifts keep correlating against the locked keyframe to prevent cumulative
/// frame-to-frame sub-pixel rounding drift across water/desert stretches.
const PHASE_KEYFRAME_STEP_PX: f64 = 2.5;
const PHASE_KEYFRAME_MIN_PROMOTE_RESP: f64 = 0.22;
const PHASE_KEYFRAME_MIN_PROMOTE_PSR: f64 = 6.0;
const PHASE_KEYFRAME_MIN_PROMOTE_RATIO: f64 = 1.60;
const PHASE_MIN_PATCH_STD: f64 = 1.5;
const PHASE_PEAK_MIN_PSR: f64 = 4.8;
const PHASE_PEAK_MIN_RATIO: f64 = 1.35;
const PHASE_PEAK_EXCLUSION_RADIUS: usize = 5;

const PAIMON_LESS_MIN_BORDER_COH: f64 = 0.55;
const PAIMON_LESS_MIN_CYAN_FRAC: f64 = 0.05;
const PAIMON_LESS_MAX_CYAN_FRAC: f64 = 0.40;
const PAIMON_LESS_MIN_ARROW_CONF: f64 = 0.60;
const PAIMON_LESS_MIN_STREAK: u8 = 5;
const PAIMON_LESS_MIN_DURATION_S: f64 = 0.25;
const PAIMON_MISSING_ALT_PROBE_INITIAL: u32 = 2;
const PAIMON_MISSING_ALT_PROBE_PERIOD: u32 = 6;

#[derive(Debug, Clone, Copy)]
struct PhaseCorrelatePeak {
    dx: f64,
    dy: f64,
    response: f64,
    psr: f64,
    peak_to_second_ratio: f64,
}

#[derive(Debug, Clone, Copy)]
struct PhaseFallbackEstimate {
    world_x: f64,
    world_y: f64,
    confidence: f64,
    should_promote: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SobelConeMask {
    FullSector50,
    BoundaryRaysOnly,
}

fn patch_mean_std_f32(patch: ArrayView2<'_, f32>) -> Option<(f64, f64)> {
    let n = patch.len();
    if n == 0 {
        return None;
    }
    let mut sum = 0.0f64;
    let mut sq_sum = 0.0f64;
    for &v in patch.iter() {
        let x = v as f64;
        if !x.is_finite() {
            return None;
        }
        sum += x;
        sq_sum += x * x;
    }
    let nf = n as f64;
    let mean = sum / nf;
    let var = (sq_sum / nf - mean * mean).max(0.0);
    Some((mean, var.sqrt()))
}

/// Zero-mean windowed 2D FFT phase correlation with peak sharpness metrics (PSR + 2x2
/// peak-to-second-peak ratio) so flat, noisy, periodic, or multi-modal shifts are vetoed.
fn phase_correlate_with_peak_quality(
    src1: ArrayView2<'_, f32>,
    src2: ArrayView2<'_, f32>,
    window: Option<ArrayView2<'_, f32>>,
) -> Option<PhaseCorrelatePeak> {
    let (h, w) = src1.dim();
    if h < 16 || w < 16 || src2.dim() != (h, w) {
        return None;
    }
    if let Some(win) = window
        && win.dim() != (h, w)
    {
        return None;
    }
    let (m1, std1) = patch_mean_std_f32(src1)?;
    let (m2, std2) = patch_mean_std_f32(src2)?;
    if std1 < PHASE_MIN_PATCH_STD || std2 < PHASE_MIN_PATCH_STD {
        return None;
    }

    let fh = next_smooth_fft_len(h);
    let fw = next_smooth_fft_len(w);
    let (row_fwd, row_inv) = plan_fft_pair_f64(fw);
    let (col_fwd, col_inv) = plan_fft_pair_f64(fh);

    let mut fa = vec![Complex::new(0.0, 0.0); fh * fw];
    let mut fb = vec![Complex::new(0.0, 0.0); fh * fw];
    for y in 0..h {
        let fa_r = &mut fa[y * fw..y * fw + w];
        let fb_r = &mut fb[y * fw..y * fw + w];
        for x in 0..w {
            let wt = window.map_or(1.0, |win| win[[y, x]] as f64);
            fa_r[x].re = (src1[[y, x]] as f64 - m1) * wt;
            fb_r[x].re = (src2[[y, x]] as f64 - m2) * wt;
        }
    }

    fft2d_c64(&mut fa, fh, fw, &row_fwd, &col_fwd);
    fft2d_c64(&mut fb, fh, fw, &row_fwd, &col_fwd);

    let mut max_mag = 0.0f64;
    let mut mag_sq_sum = 0.0f64;
    for (va, vb) in fa.iter_mut().zip(fb.iter()) {
        let p = *vb * va.conj();
        let mag = p.norm();
        if !mag.is_finite() {
            return None;
        }
        *va = p;
        if mag > max_mag {
            max_mag = mag;
        }
        mag_sq_sum += mag * mag;
    }
    if max_mag <= 1e-15 {
        return None;
    }
    // Wiener-regularized phase whitening (`GCC-PHAT` with RMS spectral floor): preserves sharp
    // broadband correlation peaks on real terrain while preventing tiny Hann-window spectral
    // leakage tails (~1e-4..1e-6 * max) between discrete harmonics of periodic patterns from
    // being amplified to unit magnitude and fabricating a false unique peak.
    let rms_mag = (mag_sq_sum / ((fh * fw) as f64)).sqrt();
    let reg = (0.10 * rms_mag).max(1e-15);
    let mut weight_sum = 0.0f64;
    for va in &mut fa {
        let mag = va.norm();
        if mag > 1e-15 {
            let denom = mag + reg;
            *va /= denom;
            weight_sum += mag / denom;
        } else {
            *va = Complex::new(0.0, 0.0);
        }
    }
    if !weight_sum.is_finite() || weight_sum <= 1.0 {
        return None;
    }

    fft2d_c64(&mut fa, fh, fw, &row_inv, &col_inv);

    // Normalize by active spectral weight so true in-band phase coherence stays on the [0, 1]
    // scale for both smooth and broadband terrain while keeping PSR and peak_to_second_ratio
    // exact for periodic-pattern ambiguity vetoing.
    let norm = 1.0 / (weight_sum + 16.0);
    let hy = fh / 2;
    let hx = fw / 2;
    let mut shifted = vec![0.0f64; fh * fw];
    let mut max_val = f64::NEG_INFINITY;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for y in 0..fh {
        let sy = (y + hy) % fh;
        for x in 0..fw {
            let sx = (x + hx) % fw;
            let v = fa[y * fw + x].re * norm;
            if !v.is_finite() {
                return None;
            }
            shifted[sy * fw + sx] = v;
            if v > max_val {
                max_val = v;
                max_x = sx;
                max_y = sy;
            }
        }
    }
    if !max_val.is_finite() || max_val <= 0.0 {
        return None;
    }

    let x0 = max_x.saturating_sub(2);
    let x1 = (max_x + 2).min(fw - 1);
    let y0 = max_y.saturating_sub(2);
    let y1 = (max_y + 2).min(fh - 1);
    let mut m00 = 0.0f64;
    let mut m10 = 0.0f64;
    let mut m01 = 0.0f64;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let v = shifted[y * fw + x];
            m00 += v;
            m10 += (x as f64) * v;
            m01 += (y as f64) * v;
        }
    }
    if !m00.is_finite() || m00 <= 1e-12 {
        return None;
    }
    let dx = m10 / m00 - hx as f64;
    let dy = m01 / m00 - hy as f64;
    if !dx.is_finite() || !dy.is_finite() {
        return None;
    }

    let box2x2 = |bx: usize, by: usize| -> f64 {
        let bx1 = (bx + 1) % fw;
        let by1 = (by + 1) % fh;
        shifted[by * fw + bx]
            + shifted[by * fw + bx1]
            + shifted[by1 * fw + bx]
            + shifted[by1 * fw + bx1]
    };
    let mx_prev = (max_x + fw - 1) % fw;
    let my_prev = (max_y + fh - 1) % fh;
    let main_2x2 = box2x2(mx_prev, my_prev)
        .max(box2x2(max_x, my_prev))
        .max(box2x2(mx_prev, max_y))
        .max(box2x2(max_x, max_y));

    let mut side_sum = 0.0f64;
    let mut side_sq = 0.0f64;
    let mut side_cnt = 0usize;
    let mut second_2x2 = f64::NEG_INFINITY;
    for y in 0..fh {
        let dy_lin = y.abs_diff(max_y);
        let dy_tor = dy_lin.min(fh - dy_lin);
        for x in 0..fw {
            let dx_lin = x.abs_diff(max_x);
            let dx_tor = dx_lin.min(fw - dx_lin);
            if dx_tor <= PHASE_PEAK_EXCLUSION_RADIUS && dy_tor <= PHASE_PEAK_EXCLUSION_RADIUS {
                continue;
            }
            let v = shifted[y * fw + x];
            side_sum += v;
            side_sq += v * v;
            side_cnt += 1;
            let b2 = box2x2(x, y);
            if b2 > second_2x2 {
                second_2x2 = b2;
            }
        }
    }
    if side_cnt < 16 {
        return None;
    }
    let side_n = side_cnt as f64;
    let mu_side = side_sum / side_n;
    let sigma_side = (side_sq / side_n - mu_side * mu_side).max(0.0).sqrt();
    let psr = if sigma_side > 1e-12 {
        (max_val - mu_side) / sigma_side
    } else {
        f64::INFINITY
    };
    let peak_to_second_ratio = if second_2x2 > 1e-12 {
        main_2x2 / second_2x2
    } else if main_2x2 > 1e-12 {
        f64::INFINITY
    } else {
        0.0
    };

    Some(PhaseCorrelatePeak {
        dx,
        dy,
        response: m00,
        psr,
        peak_to_second_ratio,
    })
}

pub type GlobalLocatorFn =
    Box<dyn Fn(ArrayView3<'_, u8>, Option<i32>) -> Option<(i32, f64, f64, f64)> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TrackerState {
    #[default]
    Lost,
    Acquiring,
    Tracking,
    Relocating,
}

impl TrackerState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lost => STATE_LOST,
            Self::Acquiring => STATE_ACQUIRING,
            Self::Tracking => STATE_TRACKING,
            Self::Relocating => STATE_RELOCATING,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum MinimapMode {
    #[default]
    LockDirection,
    FollowView,
}

impl MinimapMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LockDirection => MODE_LOCK_DIRECTION,
            Self::FollowView => MODE_FOLLOW_VIEW,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ZoomRegime {
    #[default]
    OpenWorld,
    City,
}

impl ZoomRegime {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenWorld => ZOOM_OPEN_WORLD,
            Self::City => ZOOM_CITY,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MinimapTrackerConfig {
    pub min_confidence: f64,
    pub acquire_hits: usize,
    pub relocate_hits: usize,
    pub candidate_radius_world: f64,
    pub max_speed_world_per_second: f64,
    pub jump_margin_world: f64,
    pub smoothing_alpha: f64,
    pub lost_timeout_seconds: f64,

    pub open_world_span_world: float_or_f64!(),
    pub city_span_world: f64,
    pub open_world_patch_px_per_unit: f64,
    pub city_patch_px_per_unit: f64,
    pub search_radius_open_world: f64,
    pub search_radius_city: f64,
    pub match_downscale: f64,

    pub annulus_inner_ratio: f64,
    pub annulus_outer_ratio: f64,

    pub zoom_switch_min_corr: f64,
    pub zoom_switch_margin: f64,
    pub zoom_switch_consecutive_wins: usize,

    pub follow_view_cam_pin_deg: f64,
    pub follow_view_unlock_deg: f64,
    pub follow_view_min_map_rot_deg: f64,
    pub follow_view_min_inliers: usize,

    pub template_min_corr: f64,
    pub phase_min_response: f64,
    pub phase_max_shift_frac: f64,
    pub max_phase_fallback_frames: usize,

    pub floor_switch_margin: f64,
    pub floor_switch_min_score: f64,
    pub floor_switch_consecutive_wins: usize,

    pub gate_min_std: f64,
    pub gate_stationary_diff: f64,
    pub gate_cone_change_diff: f64,
    pub gate_border_coherence: f64,

    pub sift_min_inliers: usize,
    pub sobel_min_corr: f64,
    pub paimon_thresh: f64,
    pub broadcast_min_sift_inliers: usize,
    pub broadcast_min_sobel_corr: f64,
    pub enable_z0_city: bool,
    pub enable_auto_layer: bool,
    pub enable_relocating_guard: bool,
    pub enable_interframe_sobel: bool,
    pub interframe_sobel_k: usize,
    pub interframe_sobel_min_corr: f64,
    pub enable_global_relocate: bool,
    pub hold_on_phase_exhausted: bool,
    pub arrow_gate_change_diff: f64,
    pub enable_kalman_filter: bool,
    pub enable_coarse_to_fine_sobel: bool,
    pub enable_stationary_settle: bool,
    pub enable_subpixel_pivot: bool,
}

macro_rules! float_or_f64 {
    () => {
        f64
    };
}
use float_or_f64;

impl Default for MinimapTrackerConfig {
    fn default() -> Self {
        Self {
            min_confidence: 0.45,
            acquire_hits: 2,
            relocate_hits: 3,
            candidate_radius_world: 35.0,
            max_speed_world_per_second: 120.0,
            jump_margin_world: 25.0,
            smoothing_alpha: 0.4,
            lost_timeout_seconds: 1.5,

            open_world_span_world: 360.0,
            city_span_world: 120.0,
            open_world_patch_px_per_unit: 0.5,
            city_patch_px_per_unit: 1.0,
            search_radius_open_world: 96.0,
            search_radius_city: 48.0,
            match_downscale: 0.5,

            annulus_inner_ratio: 0.20,
            annulus_outer_ratio: 0.85,

            zoom_switch_min_corr: 0.72,
            zoom_switch_margin: 0.08,
            zoom_switch_consecutive_wins: 2,

            follow_view_cam_pin_deg: 12.0,
            follow_view_unlock_deg: 16.0,
            follow_view_min_map_rot_deg: 8.0,
            follow_view_min_inliers: 8,

            template_min_corr: 0.45,
            phase_min_response: 0.15,
            phase_max_shift_frac: 0.25,
            max_phase_fallback_frames: 5,

            floor_switch_margin: 0.08,
            floor_switch_min_score: 0.25,
            floor_switch_consecutive_wins: 3,

            gate_min_std: 12.0,
            gate_stationary_diff: 1.2,
            gate_cone_change_diff: 0.15,
            gate_border_coherence: 0.42,

            sift_min_inliers: 6,
            sobel_min_corr: 0.34,
            paimon_thresh: 0.56,
            broadcast_min_sift_inliers: 6,
            broadcast_min_sobel_corr: 0.38,
            enable_z0_city: true,
            enable_auto_layer: true,
            enable_relocating_guard: true,
            enable_interframe_sobel: true,
            interframe_sobel_k: 3,
            interframe_sobel_min_corr: 0.38,
            enable_global_relocate: true,
            hold_on_phase_exhausted: false,
            arrow_gate_change_diff: 1.8,
            enable_kalman_filter: false,
            enable_coarse_to_fine_sobel: true,
            enable_stationary_settle: false,
            enable_subpixel_pivot: false,
        }
    }
}

impl MinimapTrackerConfig {
    pub fn production_defaults() -> Self {
        Self {
            gate_border_coherence: 0.22,
            template_min_corr: 0.34,
            min_confidence: 0.34,
            relocate_hits: 2,
            candidate_radius_world: 40.0,
            lost_timeout_seconds: 12.0,
            max_phase_fallback_frames: 12,
            max_speed_world_per_second: 135.0,
            jump_margin_world: 30.0,
            smoothing_alpha: 0.55,
            open_world_span_world: 363.6,
            hold_on_phase_exhausted: true,
            enable_kalman_filter: false,
            enable_coarse_to_fine_sobel: false,
            enable_stationary_settle: false,
            enable_subpixel_pivot: true,
            ..Self::default()
        }
    }

    pub fn validate(&self) -> CvResult<()> {
        if !(self.smoothing_alpha > 0.0 && self.smoothing_alpha <= 1.0) {
            return Err(CvError::InvalidArgument(format!(
                "smoothing_alpha must be in (0, 1], got {}",
                self.smoothing_alpha
            )));
        }
        if self.acquire_hits < 1 || self.relocate_hits < 1 {
            return Err(CvError::InvalidArgument(
                "acquire_hits and relocate_hits must be >= 1".into(),
            ));
        }
        if self.lost_timeout_seconds <= 0.0 || !self.lost_timeout_seconds.is_finite() {
            return Err(CvError::InvalidArgument(
                "lost_timeout_seconds must be > 0".into(),
            ));
        }
        if self.max_phase_fallback_frames < 1 {
            return Err(CvError::InvalidArgument(
                "max_phase_fallback_frames must be >= 1".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MinimapGateResult {
    pub valid: bool,
    pub stationary: bool,
    pub frame_diff: f64,
    pub alpha_diff: f64,
    pub center_diff: f64,
    pub inner_std: f64,
    pub border_coherence: f64,
    pub hdr_clipped: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoseMeasurement {
    pub found: bool,
    pub map_id: Option<i32>,
    pub world_x: Option<f64>,
    pub world_y: Option<f64>,
    pub confidence: f64,
    pub is_underground: bool,
    pub floor_id: Option<i32>,
    pub floor_name: String,
    pub match_method: String,
    pub reason: Option<String>,
}

impl Default for PoseMeasurement {
    fn default() -> Self {
        Self {
            found: false,
            map_id: None,
            world_x: None,
            world_y: None,
            confidence: 0.0,
            is_underground: false,
            floor_id: None,
            floor_name: "G".to_owned(),
            match_method: "none".to_owned(),
            reason: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MinimapPose {
    pub state: TrackerState,
    pub map_id: Option<i32>,
    pub world_x: Option<f64>,
    pub world_y: Option<f64>,
    pub lat: Option<f64>,
    pub lng: Option<f64>,
    pub camera_heading: Option<f64>,
    pub body_heading: Option<f64>,
    pub view_heading: Option<f64>,
    pub minimap_mode: MinimapMode,
    pub zoom_regime: ZoomRegime,
    pub is_underground: bool,
    pub floor_id: Option<i32>,
    pub confidence: f64,
    pub timestamp: f64,
    pub hdr_clipped: bool,
    pub floor_name: String,
    pub stationary: bool,
    pub match_method: String,
    pub map_rotation_deg: f64,
    pub reason: Option<String>,
    pub should_broadcast_web: bool,
    pub span_world: f64,
    pub paimon_score: float_or_f64!(),
    pub sift_inliers: usize,
    pub zoom_tier: i32,
    pub cal_dx_px: i32,
    pub cal_dy_px: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FloorCompareResult {
    pub surface_score: f64,
    pub underground_score: f64,
    pub margin: f64,
    pub is_underground: bool,
    pub floor_id: Option<i32>,
    pub floor_name: String,
    pub streak: usize,
    pub switched: bool,
}

#[derive(Clone, Copy)]
pub struct UndergroundOverlayInput<'a> {
    pub image: &'a DecodedImage,
    pub bounds: OverlayBounds,
    pub floor_id: Option<i32>,
    pub floor_name: &'a str,
}

#[derive(Debug, Clone, Copy)]
struct PaimonModeCheck {
    score: f64,
    phys_xy: Option<(i32, i32)>,
    sc_meta: Option<(i32, i32, bool)>,
}

fn mean_f64_u8(vals: &[u8]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let sum: u64 = vals.iter().map(|&v| v as u64).sum();
    sum as f64 / vals.len() as f64
}

fn std_f64_u8(vals: &[u8]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut s = 0u64;
    let mut s2 = 0u64;
    for &v in vals {
        let x = v as u64;
        s += x;
        s2 += x * x;
    }
    let n = vals.len() as f64;
    let m = s as f64 / n;
    (s2 as f64 / n - m * m).max(0.0).sqrt()
}

fn std_f64_f32(vals: &[f32]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut s = 0.0f64;
    let mut s2 = 0.0f64;
    for &v in vals {
        let x = v as f64;
        s += x;
        s2 += x * x;
    }
    let n = vals.len() as f64;
    let m = s / n;
    (s2 / n - m * m).max(0.0).sqrt()
}

fn mean_abs_diff_u8(a: &[u8], b: &[u8]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 255.0;
    }
    let mut sum = 0u64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        sum += x.abs_diff(y) as u64;
    }
    sum as f64 / a.len() as f64
}

fn median_i32_rounded(vals: &[i32]) -> i32 {
    if vals.is_empty() {
        return 0;
    }
    let mut sorted = vals.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        let avg = (sorted[n / 2 - 1] as f64 + sorted[n / 2] as f64) * 0.5;
        avg.round_ties_even() as i32
    }
}

fn round_usize_even(val: f64) -> usize {
    (val.round_ties_even() as isize).max(0) as usize
}

pub struct MinimapGate {
    pub min_std: f64,
    pub stationary_diff: f64,
    pub border_coherence: f64,
    pub require_circular_border: bool,
    disk_indices: Vec<usize>,
    center_indices: Vec<usize>,
    annulus_indices: Vec<usize>,
    annulus_angles_deg: Vec<f32>,
    ring_indices: Vec<usize>,
    sobel96_annulus: Vec<(u8, u8, f32)>,
    keyframe_annulus: Option<Vec<u8>>,
    keyframe_alpha: Option<Vec<u8>>,
    keyframe_center: Option<Vec<u8>>,
    keyframe_cam_deg: Option<f64>,
    keyframe_sobel96: Option<Array2<f32>>,
    last_annulus: Option<Vec<u8>>,
    last_center: Option<Vec<u8>>,
    last_alpha: Option<Vec<u8>>,
}

impl Default for MinimapGate {
    fn default() -> Self {
        Self::new(12.0, 1.2, 0.42, true)
    }
}

impl MinimapGate {
    const SZ: usize = 64;
    const SOBEL_SZ: usize = 96;

    pub fn new(
        min_std: f64,
        stationary_diff: f64,
        border_coherence: f64,
        require_circular_border: bool,
    ) -> Self {
        let sz = Self::SZ;
        let c = (sz - 1) as f64 * 0.5;
        let r_max = sz as f64 * 0.5;
        let mut disk_indices = Vec::new();
        let mut center_indices = Vec::new();
        let mut annulus_indices = Vec::new();
        let mut annulus_angles_deg = Vec::new();

        for y in 0..sz {
            let dy = y as f64 - c;
            for x in 0..sz {
                let dx = x as f64 - c;
                let rr = dx.hypot(dy);
                let idx = y * sz + x;
                if rr <= 0.85 * r_max {
                    disk_indices.push(idx);
                }
                if rr <= 0.24 * r_max {
                    center_indices.push(idx);
                }
                if rr > 0.20 * r_max && rr <= 0.85 * r_max {
                    annulus_indices.push(idx);
                    let ang = dx.atan2(-dy).to_degrees().rem_euclid(360.0) as f32;
                    annulus_angles_deg.push(ang);
                }
            }
        }

        let mut ring_indices = Vec::with_capacity(64 * 13);
        let r0 = 0.75 * r_max;
        let r1 = 0.99 * r_max;
        for t_idx in 0..64 {
            let theta = 2.0 * std::f64::consts::PI * (t_idx as f64) / 64.0;
            let ct = theta.cos();
            let st = theta.sin();
            for r_idx in 0..13 {
                let r = r0 + (r1 - r0) * (r_idx as f64) / 12.0;
                let rx = ((c + ct * r).round_ties_even() as isize).clamp(0, (sz - 1) as isize)
                    as usize;
                let ry = ((c + st * r).round_ties_even() as isize).clamp(0, (sz - 1) as isize)
                    as usize;
                ring_indices.push(ry * sz + rx);
            }
        }

        let s_sz = Self::SOBEL_SZ;
        let s_c = (s_sz - 1) as f64 * 0.5;
        let s_r_half = s_sz as f64 * 0.5;
        let mut sobel96_annulus = Vec::new();
        for y in 0..s_sz {
            let dy = y as f64 - s_c;
            for x in 0..s_sz {
                let dx = x as f64 - s_c;
                let r_norm = dx.hypot(dy) / s_r_half;
                if (0.22..=0.78).contains(&r_norm) {
                    let ang = dx.atan2(-dy).to_degrees().rem_euclid(360.0) as f32;
                    sobel96_annulus.push((y as u8, x as u8, ang));
                }
            }
        }

        Self {
            min_std,
            stationary_diff,
            border_coherence,
            require_circular_border,
            disk_indices,
            center_indices,
            annulus_indices,
            annulus_angles_deg,
            ring_indices,
            sobel96_annulus,
            keyframe_annulus: None,
            keyframe_alpha: None,
            keyframe_center: None,
            keyframe_cam_deg: None,
            keyframe_sobel96: None,
            last_annulus: None,
            last_center: None,
            last_alpha: None,
        }
    }

    pub fn reset_keyframe(&mut self) {
        self.keyframe_annulus = None;
        self.keyframe_alpha = None;
        self.keyframe_center = None;
        self.keyframe_cam_deg = None;
        self.keyframe_sobel96 = None;
        self.last_annulus = None;
        self.last_center = None;
        self.last_alpha = None;
    }

    fn downscale_64_array3(img: ArrayView3<'_, u8>) -> Option<(Array2<u8>, Option<Array2<u8>>)> {
        let (h, w, c) = img.dim();
        if h == 0 || w == 0 {
            return None;
        }
        let sz = Self::SZ;
        if c == 1 {
            let gray = resize_u8(img.slice(s![.., .., 0]), sz, sz, Interpolation::Linear).ok()?;
            return Some((gray, None));
        }
        if c == 3 || c == 4 {
            let small = resize_u8_hwc(img, sz, sz, Interpolation::Linear).ok()?;
            let gray = bgr_to_gray(small.view()).ok()?;
            let alpha = if c == 4 {
                Some(small.slice(s![.., .., 3]).to_owned())
            } else {
                None
            };
            return Some((gray, alpha));
        }
        None
    }

    fn downscale_64_frame(view: FrameView<'_>) -> Option<(Array2<u8>, Option<Array2<u8>>)> {
        let w = view.width as usize;
        let h = view.height as usize;
        if w == 0 || h == 0 {
            return None;
        }
        let sz = Self::SZ;
        match view.format {
            PixelFormat::Gray8 => {
                let mut g = Array2::<u8>::zeros((h, w));
                for y in 0..h {
                    let row = &view.data[y * view.stride..y * view.stride + w];
                    g.row_mut(y).as_slice_mut().unwrap().copy_from_slice(row);
                }
                let gray = resize_u8(g.view(), sz, sz, Interpolation::Linear).ok()?;
                Some((gray, None))
            }
            PixelFormat::Bgr8 | PixelFormat::Bgra8 => {
                let arr = frame_view_to_array3(view).ok()?;
                Self::downscale_64_array3(arr.view())
            }
            PixelFormat::Rgba8 => {
                let arr = frame_view_to_array3(view).ok()?;
                let small = resize_u8_hwc(arr.view(), sz, sz, Interpolation::Linear).ok()?;
                let mut gray = Array2::<u8>::zeros((sz, sz));
                let mut alpha = Array2::<u8>::zeros((sz, sz));
                for y in 0..sz {
                    for x in 0..sz {
                        gray[[y, x]] =
                            bgr_px_to_gray(small[[y, x, 2]], small[[y, x, 1]], small[[y, x, 0]]);
                        alpha[[y, x]] = small[[y, x, 3]];
                    }
                }
                Some((gray, Some(alpha)))
            }
        }
    }

    fn downscale_64_gray(img: ArrayView2<'_, u8>) -> Option<(Array2<u8>, Option<Array2<u8>>)> {
        let (h, w) = img.dim();
        if h == 0 || w == 0 {
            return None;
        }
        let gray = resize_u8(img, Self::SZ, Self::SZ, Interpolation::Linear).ok()?;
        Some((gray, None))
    }

    fn circular_border_coherence(&self, gray64: &[u8], inner_std: f64) -> f64 {
        let thresh = 10.0f64.max(0.35 * inner_std) as f32;
        let mut pos_counts = [0usize; 11];
        let mut neg_counts = [0usize; 11];
        for t in 0..64 {
            let base = t * 13;
            for r in 0..11 {
                let v0 = gray64[self.ring_indices[base + r]] as f32;
                let v2 = gray64[self.ring_indices[base + r + 2]] as f32;
                let d = v2 - v0;
                if d >= thresh {
                    pos_counts[r] += 1;
                } else if d <= -thresh {
                    neg_counts[r] += 1;
                }
            }
        }
        let mut max_net = 0.0f64;
        for r in 0..11 {
            let p = pos_counts[r] as f64 / 64.0;
            let n = neg_counts[r] as f64 / 64.0;
            max_net = max_net.max((p - n).abs());
        }
        max_net
    }

    fn check_downscaled(
        &mut self,
        h: usize,
        w: usize,
        gray64: Array2<u8>,
        alpha64: Option<Array2<u8>>,
        update_keyframe: bool,
    ) -> MinimapGateResult {
        if h.min(w) < 40 || !(0.75..=1.33).contains(&(w as f64 / h as f64)) {
            self.reset_keyframe();
            return MinimapGateResult {
                valid: false,
                stationary: false,
                frame_diff: 255.0,
                alpha_diff: 255.0,
                center_diff: 255.0,
                inner_std: 0.0,
                border_coherence: 0.0,
                hdr_clipped: false,
                reason: Some("invalid_dimensions".to_owned()),
            };
        }

        let g_slice = gray64.as_slice().expect("contiguous gray64");
        let hdr_rep = detect_hdr_clipping(FrameView {
            width: Self::SZ as u32,
            height: Self::SZ as u32,
            stride: Self::SZ,
            format: PixelFormat::Gray8,
            data: g_slice,
        });

        let full_std = std_f64_u8(g_slice);
        let inner_vals: Vec<u8> = self.disk_indices.iter().map(|&i| g_slice[i]).collect();
        let inner_std = std_f64_u8(&inner_vals);
        let inner_mean = mean_f64_u8(&inner_vals);

        if full_std < self.min_std
            || inner_std < self.min_std
            || !(6.0..=249.0).contains(&inner_mean)
        {
            self.reset_keyframe();
            return MinimapGateResult {
                valid: false,
                stationary: false,
                frame_diff: 255.0,
                alpha_diff: 255.0,
                center_diff: 255.0,
                inner_std,
                border_coherence: 0.0,
                hdr_clipped: hdr_rep.clipped,
                reason: Some("blank_or_flash_frame".to_owned()),
            };
        }

        let coherence = self.circular_border_coherence(g_slice, inner_std);
        let low_border_coherence =
            self.require_circular_border && coherence < self.border_coherence;
        if low_border_coherence && update_keyframe {
            self.reset_keyframe();
            return MinimapGateResult {
                valid: false,
                stationary: false,
                frame_diff: 255.0,
                alpha_diff: 255.0,
                center_diff: 255.0,
                inner_std,
                border_coherence: coherence,
                hdr_clipped: hdr_rep.clipped,
                reason: Some("no_circular_minimap_border".to_owned()),
            };
        }

        let curr_annulus: Vec<u8> = self.annulus_indices.iter().map(|&i| g_slice[i]).collect();
        let frame_diff = match &self.keyframe_annulus {
            Some(kf) if kf.len() == curr_annulus.len() => mean_abs_diff_u8(&curr_annulus, kf),
            _ => 255.0,
        };
        self.last_annulus = Some(curr_annulus.clone());

        let curr_center: Vec<u8> = self.center_indices.iter().map(|&i| g_slice[i]).collect();
        let center_diff = match &self.keyframe_center {
            Some(kc) if kc.len() == curr_center.len() => mean_abs_diff_u8(&curr_center, kc),
            _ => 255.0,
        };

        let curr_alpha: Option<Vec<u8>> = alpha64.as_ref().map(|a| {
            let a_slice = a.as_slice().expect("contiguous alpha64");
            self.annulus_indices.iter().map(|&i| a_slice[i]).collect()
        });
        let alpha_diff = match (&curr_alpha, &self.keyframe_alpha) {
            (Some(ca), Some(ka)) if ca.len() == ka.len() => mean_abs_diff_u8(ca, ka),
            (Some(_), None) | (None, Some(_)) => 255.0,
            _ => 0.0,
        };

        self.last_center = Some(curr_center.clone());
        self.last_alpha = curr_alpha.clone();

        if low_border_coherence {
            return MinimapGateResult {
                valid: false,
                stationary: false,
                frame_diff,
                alpha_diff,
                center_diff,
                inner_std,
                border_coherence: coherence,
                hdr_clipped: hdr_rep.clipped,
                reason: Some("no_circular_minimap_border".to_owned()),
            };
        }

        let stationary = frame_diff < self.stationary_diff;
        if update_keyframe && !stationary {
            self.keyframe_annulus = Some(curr_annulus);
            self.keyframe_center = Some(curr_center);
            self.keyframe_alpha = curr_alpha;
        }

        MinimapGateResult {
            valid: true,
            stationary,
            frame_diff,
            alpha_diff,
            center_diff,
            inner_std,
            border_coherence: coherence,
            hdr_clipped: hdr_rep.clipped,
            reason: None,
        }
    }

    fn reject_empty(&mut self, reason: &str) -> MinimapGateResult {
        self.reset_keyframe();
        MinimapGateResult {
            valid: false,
            stationary: false,
            frame_diff: 255.0,
            alpha_diff: 255.0,
            center_diff: 255.0,
            inner_std: 0.0,
            border_coherence: 0.0,
            hdr_clipped: false,
            reason: Some(reason.to_owned()),
        }
    }

    pub fn check(&mut self, frame: Option<FrameView<'_>>, update_keyframe: bool) -> MinimapGateResult {
        let Some(view) = frame else {
            return self.reject_empty("empty_frame");
        };
        let (h, w) = (view.height as usize, view.width as usize);
        if h == 0 || w == 0 {
            return self.reject_empty("empty_frame");
        }
        if h.min(w) < 40 || !(0.75..=1.33).contains(&(w as f64 / h as f64)) {
            return self.reject_empty("invalid_dimensions");
        }
        let Some((g64, a64)) = Self::downscale_64_frame(view) else {
            return self.reject_empty("invalid_channels");
        };
        self.check_downscaled(h, w, g64, a64, update_keyframe)
    }

    pub fn check_array3(
        &mut self,
        minimap_img: Option<ArrayView3<'_, u8>>,
        update_keyframe: bool,
    ) -> MinimapGateResult {
        let Some(img) = minimap_img else {
            return self.reject_empty("empty_frame");
        };
        let (h, w, _) = img.dim();
        if img.is_empty() {
            return self.reject_empty("empty_frame");
        }
        if h.min(w) < 40 || !(0.75..=1.33).contains(&(w as f64 / h as f64)) {
            return self.reject_empty("invalid_dimensions");
        }
        let Some((g64, a64)) = Self::downscale_64_array3(img) else {
            return self.reject_empty("invalid_channels");
        };
        self.check_downscaled(h, w, g64, a64, update_keyframe)
    }

    pub fn check_gray(
        &mut self,
        minimap_gray: Option<ArrayView2<'_, u8>>,
        update_keyframe: bool,
    ) -> MinimapGateResult {
        let Some(img) = minimap_gray else {
            return self.reject_empty("empty_frame");
        };
        let (h, w) = img.dim();
        if img.is_empty() {
            return self.reject_empty("empty_frame");
        }
        if h.min(w) < 40 || !(0.75..=1.33).contains(&(w as f64 / h as f64)) {
            return self.reject_empty("invalid_dimensions");
        }
        let Some((g64, a64)) = Self::downscale_64_gray(img) else {
            return self.reject_empty("invalid_channels");
        };
        self.check_downscaled(h, w, g64, a64, update_keyframe)
    }

    /// Stateless circular-border validity probe that never mutates gate keyframes or state.
    pub fn check_border_stateless(&self, minimap_bgr: ArrayView3<'_, u8>) -> (bool, f64) {
        let (h, w, _) = minimap_bgr.dim();
        if minimap_bgr.is_empty() || h.min(w) < 40 || !(0.75..=1.33).contains(&(w as f64 / h as f64))
        {
            return (false, 0.0);
        }
        let Some((g64, _)) = Self::downscale_64_array3(minimap_bgr) else {
            return (false, 0.0);
        };
        let g_slice = g64.as_slice().expect("contiguous gray64");
        let full_std = std_f64_u8(g_slice);
        let inner_vals: Vec<u8> = self.disk_indices.iter().map(|&i| g_slice[i]).collect();
        let inner_std = std_f64_u8(&inner_vals);
        let inner_mean = mean_f64_u8(&inner_vals);
        if full_std < self.min_std
            || inner_std < self.min_std
            || inner_mean < 6.0
            || inner_mean > 249.0
        {
            return (false, 0.0);
        }
        let coherence = self.circular_border_coherence(g_slice, inner_std);
        (coherence >= self.border_coherence, coherence)
    }

    pub fn commit_keyframe_array3(&mut self, img: ArrayView3<'_, u8>, cam_deg: Option<f64>) {
        let Some((g64, a64)) = Self::downscale_64_array3(img) else {
            self.reset_keyframe();
            return;
        };
        self.commit_downscaled(g64, a64, cam_deg);
    }

    pub fn commit_keyframe_gray(&mut self, img: ArrayView2<'_, u8>, cam_deg: Option<f64>) {
        let Some((g64, a64)) = Self::downscale_64_gray(img) else {
            self.reset_keyframe();
            return;
        };
        self.commit_downscaled(g64, a64, cam_deg);
    }

    fn commit_downscaled(
        &mut self,
        g64: Array2<u8>,
        a64: Option<Array2<u8>>,
        cam_deg: Option<f64>,
    ) {
        let gs = g64.as_slice().expect("contiguous");
        self.keyframe_annulus = Some(self.annulus_indices.iter().map(|&i| gs[i]).collect());
        self.keyframe_center = Some(self.center_indices.iter().map(|&i| gs[i]).collect());
        self.keyframe_alpha = a64.map(|a| {
            let as_ = a.as_slice().expect("contiguous");
            self.annulus_indices.iter().map(|&i| as_[i]).collect()
        });
        self.keyframe_cam_deg = cam_deg.map(wrap_angle_360);
    }

    pub fn commit_last_checked_keyframe_or_array3(
        &mut self,
        img: ArrayView3<'_, u8>,
        cam_deg: Option<f64>,
    ) {
        if let (Some(ann), Some(ctr)) = (self.last_annulus.clone(), self.last_center.clone()) {
            self.keyframe_annulus = Some(ann);
            self.keyframe_center = Some(ctr);
            self.keyframe_alpha = self.last_alpha.clone();
            self.keyframe_cam_deg = cam_deg.map(wrap_angle_360);
        } else {
            self.commit_keyframe_array3(img, cam_deg);
        }
    }

    pub fn commit_last_checked_keyframe_or_gray(
        &mut self,
        img: ArrayView2<'_, u8>,
        cam_deg: Option<f64>,
    ) {
        if let (Some(ann), Some(ctr)) = (self.last_annulus.clone(), self.last_center.clone()) {
            self.keyframe_annulus = Some(ann);
            self.keyframe_center = Some(ctr);
            self.keyframe_alpha = self.last_alpha.clone();
            self.keyframe_cam_deg = cam_deg.map(wrap_angle_360);
        } else {
            self.commit_keyframe_gray(img, cam_deg);
        }
    }

    pub fn commit_heading_keyframe_array3(&mut self, img: ArrayView3<'_, u8>) {
        let Some((g64, a64)) = Self::downscale_64_array3(img) else {
            return;
        };
        let gs = g64.as_slice().expect("contiguous");
        self.keyframe_center = Some(self.center_indices.iter().map(|&i| gs[i]).collect());
        if let Some(a) = a64 {
            let as_ = a.as_slice().expect("contiguous");
            self.keyframe_alpha = Some(self.annulus_indices.iter().map(|&i| as_[i]).collect());
        }
    }

    pub fn commit_heading_keyframe_gray(&mut self, img: ArrayView2<'_, u8>) {
        let Some((g64, _)) = Self::downscale_64_gray(img) else {
            return;
        };
        let gs = g64.as_slice().expect("contiguous");
        self.keyframe_center = Some(self.center_indices.iter().map(|&i| gs[i]).collect());
    }

    pub fn commit_last_checked_heading_keyframe_or_array3(&mut self, img: ArrayView3<'_, u8>) {
        if let Some(ctr) = self.last_center.clone() {
            self.keyframe_center = Some(ctr);
            if let Some(a) = self.last_alpha.clone() {
                self.keyframe_alpha = Some(a);
            }
        } else {
            self.commit_heading_keyframe_array3(img);
        }
    }

    pub fn commit_last_checked_heading_keyframe_or_gray(&mut self, img: ArrayView2<'_, u8>) {
        if let Some(ctr) = self.last_center.clone() {
            self.keyframe_center = Some(ctr);
        } else {
            self.commit_heading_keyframe_gray(img);
        }
    }

    pub fn is_terrain_stationary_excluding_cones(
        &self,
        curr_cam_deg: Option<f64>,
        half_fov_deg: f64,
        diff_thresh: Option<f64>,
    ) -> bool {
        let (Some(kf), Some(last)) = (&self.keyframe_annulus, &self.last_annulus) else {
            return false;
        };
        if kf.len() != last.len() || kf.len() != self.annulus_angles_deg.len() {
            return false;
        }
        let n_ann = self.annulus_angles_deg.len();
        let mut sum_diff = 0u64;
        let mut keep_cnt = 0usize;
        for i in 0..n_ann {
            let ang_px = self.annulus_angles_deg[i] as f64;
            let mut keep = true;
            if let Some(c) = curr_cam_deg
                && shortest_angle_delta(c, ang_px).abs() <= half_fov_deg
            {
                keep = false;
            }
            if keep
                && let Some(k) = self.keyframe_cam_deg
                && shortest_angle_delta(k, ang_px).abs() <= half_fov_deg
            {
                keep = false;
            }
            if keep {
                sum_diff += last[i].abs_diff(kf[i]) as u64;
                keep_cnt += 1;
            }
        }
        let min_keep = 64usize.max((0.22 * n_ann as f64) as usize);
        if keep_cnt < min_keep {
            return false;
        }
        let mean_diff = sum_diff as f64 / keep_cnt as f64;
        let lim = diff_thresh.unwrap_or_else(|| 1.6f64.max(self.stationary_diff * 1.4));
        mean_diff < lim
    }

    pub fn camera_rotated_since_keyframe(&self, curr_cam_deg: f64, min_delta_deg: f64) -> bool {
        self.keyframe_cam_deg
            .is_none_or(|kf_cam| shortest_angle_delta(curr_cam_deg, kf_cam).abs() >= min_delta_deg)
    }

    pub fn compute_sobel96(gray: ArrayView2<'_, u8>) -> Option<Array2<f32>> {
        let (h, w) = gray.dim();
        if h == 0 || w == 0 {
            return None;
        }
        let g96 = resize_u8(gray, Self::SOBEL_SZ, Self::SOBEL_SZ, Interpolation::Area).ok()?;
        sobel_magnitude_u8_f32(g96.view()).ok()
    }

    pub fn commit_keyframe_sobel96(&mut self, sobel96: Array2<f32>) {
        self.keyframe_sobel96 = Some(sobel96);
    }

    pub fn commit_keyframe_sobel96_from_gray(&mut self, gray: ArrayView2<'_, u8>) {
        self.keyframe_sobel96 = Self::compute_sobel96(gray);
    }

    /// Translucent-background-invariant stationary check using a 3x3 zero-mean ZNCC peak over
    /// 96x96 Sobel edge magnitudes, masking only the thin cone boundary rays (`34..=54 deg`).
    pub fn is_terrain_stationary_sobel96(
        &self,
        curr_sobel: &Array2<f32>,
        curr_cam_deg: Option<f64>,
    ) -> bool {
        let sz = Self::SOBEL_SZ;
        let Some(ref kf_sobel) = self.keyframe_sobel96 else {
            return false;
        };
        if kf_sobel.dim() != (sz, sz) || curr_sobel.dim() != (sz, sz) {
            return false;
        }
        let (Some(kf_s), Some(cur_s)) = (kf_sobel.as_slice(), curr_sobel.as_slice()) else {
            return false;
        };

        let mut kept: Vec<(usize, usize)> = Vec::with_capacity(self.sobel96_annulus.len());
        let mut kf_sum = 0.0f64;
        for &(yb, xb, ang) in &self.sobel96_annulus {
            let ang_f = ang as f64;
            if let Some(c) = curr_cam_deg
                && (34.0..=54.0).contains(&shortest_angle_delta(c, ang_f).abs())
            {
                continue;
            }
            if let Some(k) = self.keyframe_cam_deg
                && (34.0..=54.0).contains(&shortest_angle_delta(k, ang_f).abs())
            {
                continue;
            }
            let y = yb as usize;
            let x = xb as usize;
            kept.push((y, x));
            kf_sum += kf_s[y * sz + x] as f64;
        }
        if kept.len() < 200 {
            return false;
        }
        let n = kept.len() as f64;
        let kf_mean = kf_sum / n;
        let mut kf_zm: Vec<f64> = Vec::with_capacity(kept.len());
        let mut kf_var_sum = 0.0f64;
        for &(y, x) in &kept {
            let d = kf_s[y * sz + x] as f64 - kf_mean;
            kf_zm.push(d);
            kf_var_sum += d * d;
        }
        let kf_std = (kf_var_sum / n).max(0.0).sqrt();
        let na = kf_var_sum.max(0.0).sqrt();
        if kf_std < 4.0 || na < 1e-6 {
            return false;
        }

        let mut zmap = [[0.0f64; 3]; 3];
        for (j, oy) in (-1isize..=1).enumerate() {
            for (i, ox) in (-1isize..=1).enumerate() {
                let mut c_sum = 0.0f64;
                for &(y, x) in &kept {
                    let cy = (y as isize + oy) as usize;
                    let cx = (x as isize + ox) as usize;
                    c_sum += cur_s[cy * sz + cx] as f64;
                }
                let c_mean = c_sum / n;
                let mut dot = 0.0f64;
                let mut c_var_sum = 0.0f64;
                for (idx, &(y, x)) in kept.iter().enumerate() {
                    let cy = (y as isize + oy) as usize;
                    let cx = (x as isize + ox) as usize;
                    let dc = cur_s[cy * sz + cx] as f64 - c_mean;
                    dot += kf_zm[idx] * dc;
                    c_var_sum += dc * dc;
                }
                zmap[j][i] = dot / (na * c_var_sum.max(0.0).sqrt() + 1e-9);
            }
        }

        let z0 = zmap[1][1];
        let mut max_neigh = f64::NEG_INFINITY;
        for (j, row) in zmap.iter().enumerate() {
            for (i, &v) in row.iter().enumerate() {
                if (j != 1 || i != 1) && v > max_neigh {
                    max_neigh = v;
                }
            }
        }
        let margin = z0 - max_neigh;
        if z0 < 0.72 || margin < 0.05 {
            return false;
        }

        let denom_x = zmap[1][0] - 2.0 * z0 + zmap[1][2];
        let px = if denom_x < -1e-6 {
            0.5 * (zmap[1][0] - zmap[1][2]) / denom_x
        } else {
            0.0
        };
        let denom_y = zmap[0][1] - 2.0 * z0 + zmap[2][1];
        let py = if denom_y < -1e-6 {
            0.5 * (zmap[0][1] - zmap[2][1]) / denom_y
        } else {
            0.0
        };
        px.hypot(py) <= 0.12
    }
}

pub struct TrackerFSM {
    pub config: MinimapTrackerConfig,
    pub state: TrackerState,
    pub map_id: Option<i32>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub is_underground: bool,
    pub floor_id: Option<i32>,
    pub floor_name: String,
    pub confidence: f64,
    pub last_timestamp: Option<f64>,
    pub last_accepted_timestamp: Option<f64>,
    pub last_absolute_fix_timestamp: Option<f64>,

    candidate_x: Option<f64>,
    candidate_y: Option<f64>,
    candidate_map_id: Option<i32>,
    candidate_is_underground: bool,
    candidate_floor_id: Option<i32>,
    candidate_floor_name: String,
    candidate_confidence: f64,
    candidate_match_method: String,
    candidate_hits: usize,

    vx: f64,
    vy: f64,
    kf_p00: f64,
    kf_p01: f64,
    kf_p11: f64,
}

impl TrackerFSM {
    pub fn new(config: MinimapTrackerConfig) -> CvResult<Self> {
        config.validate()?;
        Ok(Self {
            config,
            state: TrackerState::Lost,
            map_id: None,
            x: None,
            y: None,
            is_underground: false,
            floor_id: None,
            floor_name: "G".to_owned(),
            confidence: 0.0,
            last_timestamp: None,
            last_accepted_timestamp: None,
            last_absolute_fix_timestamp: None,
            candidate_x: None,
            candidate_y: None,
            candidate_map_id: None,
            candidate_is_underground: false,
            candidate_floor_id: None,
            candidate_floor_name: "G".to_owned(),
            candidate_confidence: 0.0,
            candidate_match_method: "none".to_owned(),
            candidate_hits: 0,
            vx: 0.0,
            vy: 0.0,
            kf_p00: 4.0,
            kf_p01: 0.0,
            kf_p11: 25.0,
        })
    }

    #[inline]
    pub fn velocity(&self) -> (f64, f64) {
        (self.vx, self.vy)
    }

    #[inline]
    fn reset_kalman(&mut self, p00: f64, p11: f64) {
        self.vx = 0.0;
        self.vy = 0.0;
        self.kf_p00 = p00;
        self.kf_p01 = 0.0;
        self.kf_p11 = p11;
    }

    fn clear_candidate(&mut self) {
        self.candidate_x = None;
        self.candidate_y = None;
        self.candidate_map_id = None;
        self.candidate_is_underground = false;
        self.candidate_floor_id = None;
        self.candidate_floor_name = "G".to_owned();
        self.candidate_confidence = 0.0;
        self.candidate_match_method = "none".to_owned();
        self.candidate_hits = 0;
    }

    fn valid(&self, m: &PoseMeasurement) -> bool {
        if !(m.found && m.map_id.is_some() && m.world_x.is_some() && m.world_y.is_some()) {
            return false;
        }
        if m.match_method == "motion" {
            m.confidence >= 0.30
        } else {
            m.confidence >= self.config.min_confidence
        }
    }

    fn set_candidate(&mut self, m: &PoseMeasurement) {
        self.candidate_x = m.world_x;
        self.candidate_y = m.world_y;
        self.candidate_map_id = m.map_id;
        self.candidate_is_underground = m.is_underground;
        self.candidate_floor_id = m.floor_id;
        self.candidate_floor_name = if m.floor_name.is_empty() {
            if m.is_underground { "B1" } else { "G" }.to_owned()
        } else {
            m.floor_name.clone()
        };
        self.candidate_confidence = m.confidence;
        self.candidate_match_method = m.match_method.clone();
        self.candidate_hits = 1;
    }

    fn update_candidate(&mut self, m: &PoseMeasurement) -> bool {
        let (Some(x), Some(y), Some(mid)) = (m.world_x, m.world_y, m.map_id) else {
            return false;
        };
        let (Some(cx), Some(cy)) = (self.candidate_x, self.candidate_y) else {
            self.set_candidate(m);
            return false;
        };
        if Some(mid) != self.candidate_map_id
            || m.is_underground != self.candidate_is_underground
            || m.floor_id != self.candidate_floor_id
            || (x - cx).hypot(y - cy) > self.config.candidate_radius_world
        {
            self.set_candidate(m);
            return false;
        }
        let count = self.candidate_hits + 1;
        self.candidate_x = Some(cx + (x - cx) / (count as f64));
        self.candidate_y = Some(cy + (y - cy) / (count as f64));
        self.candidate_confidence = m.confidence;
        self.candidate_match_method = m.match_method.clone();
        self.candidate_hits = count;
        true
    }

    fn accept_candidate(&mut self, timestamp: f64) {
        self.x = self.candidate_x;
        self.y = self.candidate_y;
        self.map_id = self.candidate_map_id;
        self.is_underground = self.candidate_is_underground;
        self.floor_id = self.candidate_floor_id;
        self.floor_name = self.candidate_floor_name.clone();
        self.confidence = self.candidate_confidence;
        self.last_accepted_timestamp = Some(timestamp);
        if self.candidate_match_method != "motion" {
            self.last_absolute_fix_timestamp = Some(timestamp);
        }
        self.clear_candidate();
        self.reset_kalman(0.5, 16.0);
        self.state = TrackerState::Tracking;
    }

    fn check_monotonic(&self, ts: f64) -> CvResult<()> {
        if let Some(prev) = self.last_timestamp
            && ts < prev
        {
            return Err(CvError::InvalidArgument(
                "Tracker timestamps must be monotonic".into(),
            ));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_anchor(
        &mut self,
        map_id: i32,
        world_x: f64,
        world_y: f64,
        timestamp: f64,
        is_underground: bool,
        floor_id: Option<i32>,
        floor_name: &str,
    ) -> CvResult<()> {
        self.check_monotonic(timestamp)?;
        self.last_timestamp = Some(timestamp);
        self.last_accepted_timestamp = Some(timestamp);
        self.last_absolute_fix_timestamp = Some(timestamp);
        self.map_id = Some(map_id);
        self.x = Some(world_x);
        self.y = Some(world_y);
        self.is_underground = is_underground;
        self.floor_id = floor_id;
        self.floor_name = if floor_name.is_empty() {
            if is_underground { "B1" } else { "G" }.to_owned()
        } else {
            floor_name.to_owned()
        };
        self.confidence = 1.0;
        self.clear_candidate();
        self.reset_kalman(0.5, 16.0);
        self.state = TrackerState::Tracking;
        Ok(())
    }

    pub fn set_floor(&mut self, is_underground: bool, floor_id: Option<i32>, floor_name: &str) {
        self.is_underground = is_underground;
        self.floor_id = floor_id;
        self.floor_name = if floor_name.is_empty() {
            if is_underground { "B1" } else { "G" }.to_owned()
        } else {
            floor_name.to_owned()
        };
    }

    pub fn force_lost(&mut self, timestamp: f64) -> CvResult<()> {
        self.check_monotonic(timestamp)?;
        self.last_timestamp = Some(timestamp);
        self.last_accepted_timestamp = None;
        self.state = TrackerState::Lost;
        self.x = None;
        self.y = None;
        self.confidence = 0.0;
        self.clear_candidate();
        self.reset_kalman(4.0, 25.0);
        Ok(())
    }

    pub fn touch_stationary(&mut self, timestamp: f64) -> CvResult<()> {
        self.check_monotonic(timestamp)?;
        self.last_timestamp = Some(timestamp);
        if self.state == TrackerState::Tracking && self.x.is_some() && self.y.is_some() {
            self.last_accepted_timestamp = Some(timestamp);
            self.vx = 0.0;
            self.vy = 0.0;
            self.kf_p01 = 0.0;
            self.kf_p11 = self.kf_p11.max(16.0);
        }
        Ok(())
    }

    /// Snaps the tracked position to a settled static match and zeroes Kalman velocity.
    pub fn settle_position(
        &mut self,
        world_x: f64,
        world_y: f64,
        confidence: f64,
        timestamp: f64,
    ) -> CvResult<()> {
        self.check_monotonic(timestamp)?;
        self.last_timestamp = Some(timestamp);
        if self.state == TrackerState::Tracking && world_x.is_finite() && world_y.is_finite() {
            self.x = Some(world_x);
            self.y = Some(world_y);
            self.confidence = confidence.clamp(0.0, 1.0);
            self.last_accepted_timestamp = Some(timestamp);
            self.last_absolute_fix_timestamp = Some(timestamp);
            self.reset_kalman(0.25, 4.0);
        }
        Ok(())
    }

    pub fn pause(&mut self, timestamp: f64) -> CvResult<()> {
        self.check_monotonic(timestamp)?;
        if let (Some(lt), Some(lat)) = (self.last_timestamp, self.last_accepted_timestamp) {
            self.last_accepted_timestamp = Some(lat + (timestamp - lt));
        }
        self.last_timestamp = Some(timestamp);
        self.vx = 0.0;
        self.vy = 0.0;
        self.kf_p01 = 0.0;
        self.kf_p11 = self.kf_p11.max(16.0);
        Ok(())
    }

    pub fn update(
        &mut self,
        m: &PoseMeasurement,
        timestamp: f64,
    ) -> CvResult<(bool, bool, Option<String>)> {
        self.check_monotonic(timestamp)?;
        let delta = self.last_timestamp.map_or(0.0, |lt| timestamp - lt);
        self.last_timestamp = Some(timestamp);

        if !self.valid(m) {
            let expired = self
                .last_accepted_timestamp
                .is_none_or(|lat| (timestamp - lat) > self.config.lost_timeout_seconds);
            if expired {
                self.state = TrackerState::Lost;
                self.x = None;
                self.y = None;
                self.confidence = 0.0;
                self.clear_candidate();
            } else if matches!(self.state, TrackerState::Acquiring | TrackerState::Relocating) {
                self.state = TrackerState::Tracking;
            }
            let reason = m
                .reason
                .clone()
                .or_else(|| Some("localization_below_threshold".to_owned()));
            return Ok((false, !expired, reason));
        }

        let x = m.world_x.unwrap();
        let y = m.world_y.unwrap();
        let mid = m.map_id.unwrap();

        if self.state == TrackerState::Lost {
            self.set_candidate(m);
            if self.config.acquire_hits <= 1 {
                self.accept_candidate(timestamp);
                return Ok((true, false, None));
            }
            self.state = TrackerState::Acquiring;
            return Ok((false, false, Some("awaiting_confirmation".to_owned())));
        }

        if self.state == TrackerState::Acquiring {
            self.update_candidate(m);
            if self.candidate_hits >= self.config.acquire_hits {
                self.accept_candidate(timestamp);
                return Ok((true, false, None));
            }
            return Ok((false, false, Some("awaiting_confirmation".to_owned())));
        }

        let (Some(cur_x), Some(cur_y)) = (self.x, self.y) else {
            self.set_candidate(m);
            self.state = TrackerState::Acquiring;
            return Ok((false, false, Some("awaiting_confirmation".to_owned())));
        };

        let allowed_distance =
            self.config.max_speed_world_per_second * delta + self.config.jump_margin_world;
        let distance_from_track = (x - cur_x).hypot(y - cur_y);
        let same_layer = Some(mid) == self.map_id
            && m.is_underground == self.is_underground
            && m.floor_id == self.floor_id;

        if same_layer && distance_from_track <= allowed_distance {
            if self.config.enable_kalman_filter {
                let dt_kf = self
                    .last_accepted_timestamp
                    .map_or(0.0, |t0| (timestamp - t0).clamp(0.0, 0.5));
                if dt_kf <= 1e-4 {
                    let a = self.config.smoothing_alpha.max(0.65);
                    self.x = Some(cur_x + a * (x - cur_x));
                    self.y = Some(cur_y + a * (y - cur_y));
                } else {
                    // Decoupled 2D constant-velocity Kalman filter: pure constant-velocity
                    // during live ticks (zero steady-state lag), damping only across long gaps.
                    let damp = if dt_kf > 0.20 {
                        (-(dt_kf - 0.20) / 0.30).exp()
                    } else {
                        1.0
                    };
                    let mut step_x = self.vx * dt_kf;
                    let mut step_y = self.vy * dt_kf;
                    let step_mag = step_x.hypot(step_y);
                    let max_pred = self.config.max_speed_world_per_second * dt_kf;
                    if step_mag > max_pred && step_mag > 1e-9 {
                        let sc = max_pred / step_mag;
                        step_x *= sc;
                        step_y *= sc;
                    }
                    let px = cur_x + step_x;
                    let py = cur_y + step_y;
                    let pvx = self.vx * damp;
                    let pvy = self.vy * damp;

                    let q_accel = 400.0;
                    let dt2 = dt_kf * dt_kf;
                    let dt3 = dt2 * dt_kf;
                    let dt4 = dt2 * dt2;
                    let p00 = self.kf_p00
                        + 2.0 * dt_kf * self.kf_p01
                        + dt2 * self.kf_p11
                        + 0.25 * dt4 * q_accel;
                    let p01 = damp * (self.kf_p01 + dt_kf * self.kf_p11) + 0.5 * dt3 * q_accel;
                    let p11 = damp * damp * self.kf_p11 + dt2 * q_accel;

                    let conf_c = m.confidence.clamp(0.35, 0.98);
                    let conf_scale = (0.85 / conf_c).powi(2);
                    let r_meas = match m.match_method.as_str() {
                        "motion" => 2.5,
                        "hd_sift" | "hd_sobel_fast" | "hd_sobel" | "hd_sobel_resume" => {
                            0.55 * conf_scale
                        }
                        _ => 1.4 * conf_scale,
                    };
                    let s_inn = p00 + r_meas;
                    let k0 = (p00 / s_inn).clamp(0.25, 0.92);
                    let k1 = p01 / s_inn;
                    let ix = x - px;
                    let iy = y - py;
                    let nx = px + k0 * ix;
                    let ny = py + k0 * iy;
                    let mut nvx = pvx + k1 * ix;
                    let mut nvy = pvy + k1 * iy;
                    let spd = nvx.hypot(nvy);
                    if spd > self.config.max_speed_world_per_second && spd > 1e-9 {
                        let sc = self.config.max_speed_world_per_second / spd;
                        nvx *= sc;
                        nvy *= sc;
                    }
                    if nx.is_finite() && ny.is_finite() && nvx.is_finite() && nvy.is_finite() {
                        self.x = Some(nx);
                        self.y = Some(ny);
                        self.vx = nvx;
                        self.vy = nvy;
                        self.kf_p00 = ((1.0 - k0) * p00).max(0.05);
                        self.kf_p01 = (1.0 - k0) * p01;
                        self.kf_p11 = (p11 - k1 * p01).clamp(1.0, 2500.0);
                    } else {
                        self.x = Some(x);
                        self.y = Some(y);
                        self.reset_kalman(0.5, 16.0);
                    }
                }
            } else {
                let alpha = self.config.smoothing_alpha;
                self.x = Some(cur_x + alpha * (x - cur_x));
                self.y = Some(cur_y + alpha * (y - cur_y));
            }
            self.last_accepted_timestamp = Some(timestamp);
            self.clear_candidate();
            self.state = TrackerState::Tracking;
            self.confidence = m.confidence;
            if m.match_method != "motion" {
                self.last_absolute_fix_timestamp = Some(timestamp);
            }
            return Ok((true, false, None));
        }

        if self.state != TrackerState::Relocating {
            self.set_candidate(m);
            self.state = TrackerState::Relocating;
        } else {
            self.update_candidate(m);
        }

        if self.candidate_hits >= self.config.relocate_hits {
            self.accept_candidate(timestamp);
            return Ok((true, false, Some("relocation_confirmed".to_owned())));
        }
        Ok((false, true, Some("possible_relocation".to_owned())))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RefCellKey {
    map_id: i32,
    is_underground: bool,
    floor_id: Option<i32>,
    zoom_tier: i32,
    cx: i64,
    cy: i64,
}

struct RefCellRecord {
    sobel: Array2<f32>,
    sobel_half: Option<Array2<f32>>,
    kp: Vec<KeyPoint>,
    des: Vec<[f32; 128]>,
    ox: f64,
    oy: f64,
    ppu: f64,
    dl_seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct UgOverlayKey {
    map_id: i32,
    group_id: i32,
    floor_id: i32,
}

struct CachedUgOverlay {
    gray: Array2<u8>,
    alpha: Array2<u8>,
    bounds: OverlayBounds,
}

const MAX_UG_OVERLAY_CACHE_BYTES: usize = 128 * 1024 * 1024;

impl CachedUgOverlay {
    fn approx_bytes(&self) -> usize {
        self.gray.len().saturating_add(self.alpha.len())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UgOverlayLoad {
    Ready(usize),
    Pending,
    Missing,
}

#[derive(Debug, Clone, PartialEq)]
struct ManualFloorLock {
    map_id: i32,
    is_underground: bool,
    floor_id: Option<i32>,
    floor_name: String,
    anchor_xy: (f64, f64),
}

pub struct HybridMinimapTracker {
    pub config: MinimapTrackerConfig,
    pub tile_cache: Arc<LruTerrainTileCache>,
    pub gate: MinimapGate,
    pub fsm: TrackerFSM,

    multimap_db: Option<Arc<MultimapDb>>,
    ug_provider: Option<Arc<dyn UndergroundOverlaySource>>,
    global_relocator: Option<Arc<TeyvatGlobalRelocator>>,
    global_locator: Option<GlobalLocatorFn>,

    camera_heading: Option<f64>,
    body_heading: Option<f64>,
    view_heading: Option<f64>,
    camera_conf: f64,
    body_conf: f64,
    body_smoother: CircularAngleSmoother,
    camera_smoother: CircularAngleSmoother,
    camera_fuser: CameraHeadingFuser,
    camera_method: FuserSource,
    cone_raw_heading: Option<f64>,
    cone_sector_ref: Option<InnerConeSectorGrid>,
    cone_sector_prev: Option<InnerConeSectorGrid>,
    cone_static_streak: usize,
    pending_body_heading: Option<(f64, f64)>,

    minimap_mode: MinimapMode,
    map_rotation_deg: f64,

    zoom_regime: ZoomRegime,
    zoom_alt_streak: usize,
    confirmed_span_world: f64,
    span_confirmed: bool,
    last_zoom_tier: i32,

    floor_switch_streak: usize,
    floor_switch_candidate_id: Option<i32>,
    layer_probe_tick: usize,
    pending_layer_key: Option<(bool, Option<i32>, String)>,
    pending_layer_score: usize,
    direct_floor_probe_tick: usize,
    direct_floor_cand: Option<(bool, Option<i32>, String)>,
    direct_floor_streak: usize,
    anchored_while_map_m_open: bool,
    map_m_floor_grace_until_ts: Option<f64>,
    map_m_anchor_xy: Option<(f64, f64)>,
    manual_floor_lock: Option<ManualFloorLock>,
    last_ug_cell_pending: bool,

    pause_start_ts: Option<f64>,
    long_pause_pending: bool,
    just_resumed_from_pause: bool,
    resume_frames_left: usize,
    relocate_tier2_left: usize,
    consecutive_sift_misses: usize,
    sift_interframe_budget: usize,
    global_vote_bins: VoteBins,
    global_vote_map_id: Option<i32>,
    global_query_count: usize,
    global_consec_fails: u32,
    global_next_allowed_ts: f64,
    last_sift_inliers: usize,

    paimon_cache_path: Option<PathBuf>,
    has_paimon_tpl: bool,
    paimon_tpl: Option<Array2<u8>>,
    paimon_mask: Option<Array2<u8>>,
    paimon_mask_indices: Vec<usize>,
    paimon_t_zm: Vec<f32>,
    paimon_t_norm: f32,
    paimon_tpl_half: Option<Array2<u8>>,
    paimon_mask_half: Option<Array2<u8>>,
    paimon_mask_gp: Option<Array2<u8>>,
    paimon_gp_mask_indices: Vec<usize>,
    paimon_gp_t_zm: Vec<f32>,
    paimon_gp_t_norm: f32,
    paimon_mask_gp_half: Option<Array2<u8>>,
    paimon_last_xy_1080: Option<(i32, i32, bool, bool)>,
    paimon_check_tick: usize,
    paimon_bootstrap_streak: usize,
    paimon_missing_streak: u32,
    paimon_hidden_live_streak: u8,
    paimon_hidden_live_since_ts: Option<f64>,
    layout_cache: HashMap<(u32, u32, bool), UiLayout>,
    hud_frame_size: Option<(u32, u32, bool)>,
    active_gamepad_hud: bool,
    last_gamepad_hint: Option<bool>,
    alt_layout_gate_streak: u8,
    cal_offset_samples: Vec<(i32, i32)>,
    cal_dx_px: i32,
    cal_dy_px: i32,
    cal_locked: bool,
    pivot_offset_frac: (f64, f64),
    stationary_settled: bool,

    phase_size: usize,
    hann_window: Array2<f32>,
    prev_phase_gray: Option<Array2<f32>>,
    phase_keyframe_gray: Option<Array2<f32>>,
    phase_keyframe_anchor: Option<(f64, f64)>,
    phase_keyframe_scale: f64,
    prev_mm_gray_for_phase: Option<Array2<u8>>,
    prev_cone_excl_for_phase: Option<f64>,
    motion_fallback_frames: usize,
    anchor_hold_streak: usize,
    anchor_hold_moving_frames: usize,
    unverified_since_ts: Option<f64>,
    last_unverified_reprobe_ts: Option<f64>,

    annulus_masks: HashMap<usize, Array2<u8>>,
    sift_mm: SiftExtractor,
    sift_ref: SiftExtractor,
    cell_cache: VecDeque<(RefCellKey, RefCellRecord)>,
    max_cells: usize,
    ug_overlay_cache: VecDeque<(UgOverlayKey, CachedUgOverlay)>,
    max_ug_overlays: usize,
    ug_overlay_load_seq: u64,
    orb: OrbExtractor,

    matcher_calls: u64,
    stationary_skips: u64,
    last_match_ms: f64,
    last_hdr_clipped: bool,
    last_timestamp: f64,
    start_instant: Instant,
}

#[derive(Clone)]
struct FloorEval {
    is_ug: bool,
    floor_id: Option<i32>,
    floor_name: String,
    score: f64,
    full_zncc: f64,
    in_zncc: f64,
    #[allow(dead_code)]
    in_l1: f64,
    surf_in_zncc: f64,
    eligible_from_surface: bool,
}

enum FloorScoreOutcome {
    Scored(FloorEval),
    RejectedGeometry,
    Unavailable,
}

impl HybridMinimapTracker {
    pub fn new(
        tile_cache: impl Into<Arc<LruTerrainTileCache>>,
        config: MinimapTrackerConfig,
    ) -> CvResult<Self> {
        let fsm = TrackerFSM::new(config.clone())?;
        let gate = MinimapGate::new(
            config.gate_min_std,
            config.gate_stationary_diff,
            config.gate_border_coherence,
            true,
        );
        let phase_size = 96usize;
        let hann_window = create_hanning_window(phase_size, phase_size)?;
        let confirmed_span = config.open_world_span_world;

        Ok(Self {
            config,
            tile_cache: tile_cache.into(),
            gate,
            fsm,
            multimap_db: None,
            ug_provider: None,
            global_relocator: None,
            global_locator: None,
            camera_heading: None,
            body_heading: None,
            view_heading: None,
            camera_conf: 0.0,
            body_conf: 0.0,
            body_smoother: CircularAngleSmoother::new(0.75, 0.6)?,
            camera_smoother: CircularAngleSmoother::new(0.82, 0.5)?,
            camera_fuser: CameraHeadingFuser::default(),
            camera_method: FuserSource::None,
            cone_raw_heading: None,
            cone_sector_ref: None,
            cone_sector_prev: None,
            cone_static_streak: 0,
            pending_body_heading: None,
            minimap_mode: MinimapMode::LockDirection,
            map_rotation_deg: 0.0,
            zoom_regime: ZoomRegime::OpenWorld,
            zoom_alt_streak: 0,
            confirmed_span_world: confirmed_span,
            span_confirmed: false,
            last_zoom_tier: -1,
            floor_switch_streak: 0,
            floor_switch_candidate_id: None,
            layer_probe_tick: 0,
            pending_layer_key: None,
            pending_layer_score: 0,
            direct_floor_probe_tick: 0,
            direct_floor_cand: None,
            direct_floor_streak: 0,
            anchored_while_map_m_open: false,
            map_m_floor_grace_until_ts: None,
            map_m_anchor_xy: None,
            manual_floor_lock: None,
            last_ug_cell_pending: false,
            pause_start_ts: None,
            long_pause_pending: false,
            just_resumed_from_pause: false,
            resume_frames_left: 0,
            relocate_tier2_left: 0,
            consecutive_sift_misses: 0,
            sift_interframe_budget: 0,
            global_vote_bins: VoteBins::new(),
            global_vote_map_id: None,
            global_query_count: 0,
            global_consec_fails: 0,
            global_next_allowed_ts: 0.0,
            last_sift_inliers: 0,
            paimon_cache_path: None,
            has_paimon_tpl: false,
            paimon_tpl: None,
            paimon_mask: None,
            paimon_mask_indices: Vec::new(),
            paimon_t_zm: Vec::new(),
            paimon_t_norm: 1.0,
            paimon_tpl_half: None,
            paimon_mask_half: None,
            paimon_mask_gp: None,
            paimon_gp_mask_indices: Vec::new(),
            paimon_gp_t_zm: Vec::new(),
            paimon_gp_t_norm: 1.0,
            paimon_mask_gp_half: None,
            paimon_last_xy_1080: None,
            paimon_check_tick: 0,
            paimon_bootstrap_streak: 0,
            paimon_missing_streak: 0,
            paimon_hidden_live_streak: 0,
            paimon_hidden_live_since_ts: None,
            layout_cache: HashMap::new(),
            hud_frame_size: None,
            active_gamepad_hud: false,
            last_gamepad_hint: None,
            alt_layout_gate_streak: 0,
            cal_offset_samples: Vec::new(),
            cal_dx_px: 0,
            cal_dy_px: 0,
            cal_locked: false,
            pivot_offset_frac: (0.0, 0.0),
            stationary_settled: true,
            phase_size,
            hann_window,
            prev_phase_gray: None,
            phase_keyframe_gray: None,
            phase_keyframe_anchor: None,
            phase_keyframe_scale: (0.60 * confirmed_span) / (phase_size as f64),
            prev_mm_gray_for_phase: None,
            prev_cone_excl_for_phase: None,
            motion_fallback_frames: 0,
            anchor_hold_streak: 0,
            anchor_hold_moving_frames: 0,
            unverified_since_ts: None,
            last_unverified_reprobe_ts: None,
            annulus_masks: HashMap::new(),
            sift_mm: SiftExtractor::new(300, 0.012, 15.0),
            sift_ref: SiftExtractor::new(950, 0.011, 15.0),
            cell_cache: VecDeque::with_capacity(18),
            max_cells: 18,
            ug_overlay_cache: VecDeque::with_capacity(12),
            max_ug_overlays: 12,
            ug_overlay_load_seq: 0,
            orb: OrbExtractor::new(OrbParams {
                nfeatures: 800,
                scale_factor: 1.15,
                nlevels: 6,
                edge_threshold: 11,
                patch_size: 15,
                fast_threshold: 7,
            }),
            matcher_calls: 0,
            stationary_skips: 0,
            last_match_ms: 0.0,
            last_hdr_clipped: false,
            last_timestamp: 0.0,
            start_instant: Instant::now(),
        })
    }

    pub fn with_gate(mut self, gate: MinimapGate) -> Self {
        self.gate = gate;
        self
    }

    pub fn with_multimap_db(mut self, db: Arc<MultimapDb>) -> Self {
        self.multimap_db = Some(db);
        self
    }

    pub fn with_ug_provider(mut self, ug: Arc<dyn UndergroundOverlaySource>) -> Self {
        self.ug_provider = Some(ug);
        self
    }

    pub fn with_global_relocator(mut self, reloc: Arc<TeyvatGlobalRelocator>) -> Self {
        self.global_relocator = Some(reloc);
        self
    }

    pub fn with_global_locator(mut self, loc: GlobalLocatorFn) -> Self {
        self.global_locator = Some(loc);
        self
    }

    pub fn with_paimon_cache_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.paimon_cache_path = Some(path.into());
        if !self.has_paimon_tpl {
            self.try_load_cached_paimon();
        }
        self
    }

    pub fn with_paimon_template(
        mut self,
        tpl_bgr_or_gray: ArrayView3<'_, u8>,
        mask: ArrayView2<'_, u8>,
    ) -> Self {
        let (_, _, c) = tpl_bgr_or_gray.dim();
        let gray = if c == 1 {
            Some(tpl_bgr_or_gray.slice(s![.., .., 0]).to_owned())
        } else if c >= 3 {
            bgr_to_gray(tpl_bgr_or_gray).ok()
        } else {
            None
        };
        if let Some(g) = gray {
            self.init_paimon_matcher(g.view(), mask);
        }
        self
    }

    pub fn with_paimon_template_gray(
        mut self,
        tpl_gray: ArrayView2<'_, u8>,
        mask: ArrayView2<'_, u8>,
    ) -> Self {
        self.init_paimon_matcher(tpl_gray, mask);
        self
    }

    #[inline]
    pub fn state(&self) -> TrackerState {
        self.fsm.state
    }

    #[inline]
    pub fn zoom_regime(&self) -> ZoomRegime {
        self.zoom_regime
    }

    #[inline]
    pub fn minimap_mode(&self) -> MinimapMode {
        self.minimap_mode
    }

    #[inline]
    pub fn calibrated_offset_px(&self) -> (i32, i32) {
        (self.cal_dx_px, self.cal_dy_px)
    }

    #[inline]
    fn apply_pivot_offset(
        &self,
        wx_crop: f64,
        wy_crop: f64,
        span_world: f64,
        map_rotation_deg: f64,
    ) -> (f64, f64) {
        if !self.config.enable_subpixel_pivot {
            return (wx_crop, wy_crop);
        }
        let (fx, fy) = self.pivot_offset_frac;
        if fx.abs() <= 1e-9 && fy.abs() <= 1e-9 {
            return (wx_crop, wy_crop);
        }
        let dmx = fx * span_world;
        let dmy = fy * span_world;
        if map_rotation_deg.abs() > 0.5 {
            let rad = (-map_rotation_deg).to_radians();
            let (s, c) = rad.sin_cos();
            (wx_crop + c * dmx - s * dmy, wy_crop + s * dmx + c * dmy)
        } else {
            (wx_crop + dmx, wy_crop + dmy)
        }
    }

    #[inline]
    pub fn has_paimon_tpl(&self) -> bool {
        self.has_paimon_tpl
    }

    #[inline]
    pub fn camera_method(&self) -> FuserSource {
        self.camera_method
    }

    #[inline]
    pub fn cone_raw_heading(&self) -> Option<f64> {
        self.cone_raw_heading
    }

    #[inline]
    pub fn matcher_calls(&self) -> u64 {
        self.matcher_calls
    }

    #[inline]
    pub fn stationary_skips(&self) -> u64 {
        self.stationary_skips
    }

    #[inline]
    pub fn last_match_ms(&self) -> f64 {
        self.last_match_ms
    }

    #[inline]
    pub fn global_relocator_ready(&self) -> bool {
        self.global_relocator
            .as_ref()
            .is_some_and(|r| r.is_ready())
    }

    fn init_paimon_matcher(&mut self, tpl_gray: ArrayView2<'_, u8>, tpl_mask: ArrayView2<'_, u8>) {
        let (ht, wt) = tpl_gray.dim();
        if ht == 0 || wt == 0 || tpl_mask.dim() != (ht, wt) {
            self.has_paimon_tpl = false;
            return;
        }
        let g = tpl_gray.as_standard_layout().into_owned();
        let m = tpl_mask.mapv(|v| if v > 0 { 255u8 } else { 0u8 });

        let g_slice = g.as_slice().expect("contiguous");
        let m_slice = m.as_slice().expect("contiguous");
        let mut indices = Vec::new();
        let mut t_vals = Vec::new();
        for (idx, (&mv, &gv)) in m_slice.iter().zip(g_slice.iter()).enumerate() {
            if mv > 0 {
                indices.push(idx);
                t_vals.push(gv as f32);
            }
        }
        if indices.is_empty() {
            self.has_paimon_tpl = false;
            return;
        }
        let t_mean = t_vals.iter().map(|&v| v as f64).sum::<f64>() / (t_vals.len() as f64);
        let mut t_zm = Vec::with_capacity(t_vals.len());
        let mut sq_sum = 0.0f64;
        for v in t_vals {
            let d = v - (t_mean as f32);
            sq_sum += (d as f64) * (d as f64);
            t_zm.push(d);
        }
        let t_norm = (sq_sum.sqrt() as f32) + 1e-6;

        let hw_h = (wt / 2).max(12);
        let hh_h = (ht / 2).max(12);
        let Ok(tpl_half) = resize_u8(g.view(), hw_h, hh_h, Interpolation::Area) else {
            self.has_paimon_tpl = false;
            return;
        };
        let Ok(mask_half_raw) = resize_u8(m.view(), hw_h, hh_h, Interpolation::Nearest) else {
            self.has_paimon_tpl = false;
            return;
        };
        let mask_half = mask_half_raw.mapv(|v| if v > 0 { 255u8 } else { 0u8 });

        // Upper-face mask excludes the bottom ~27% where controller button prompts
        // (e.g., Xbox Menu, PS5 Options, Switch +) overlay Paimon's badge.
        let mut m_gp = m.clone();
        let cutoff_y = ((ht * 73) / 100).max(1).min(ht);
        m_gp.slice_mut(s![cutoff_y..ht, ..]).fill(0);
        let mut gp_indices = Vec::new();
        let mut gp_t_vals = Vec::new();
        for (idx, (&mv, &gv)) in m_gp
            .as_slice()
            .expect("contiguous")
            .iter()
            .zip(g_slice.iter())
            .enumerate()
        {
            if mv > 0 {
                gp_indices.push(idx);
                gp_t_vals.push(gv as f32);
            }
        }
        let (paimon_mask_gp, gp_mask_indices, gp_t_zm, gp_t_norm, paimon_mask_gp_half) =
            if gp_indices.len() >= 32 {
                let gp_mean =
                    gp_t_vals.iter().map(|&v| v as f64).sum::<f64>() / (gp_t_vals.len() as f64);
                let mut gp_t_zm = Vec::with_capacity(gp_t_vals.len());
                let mut gp_sq = 0.0f64;
                for v in gp_t_vals {
                    let d = v - (gp_mean as f32);
                    gp_sq += (d as f64) * (d as f64);
                    gp_t_zm.push(d);
                }
                let gp_norm = (gp_sq.sqrt() as f32) + 1e-6;
                let mh_gp = resize_u8(m_gp.view(), hw_h, hh_h, Interpolation::Nearest)
                    .map(|raw| raw.mapv(|v| if v > 0 { 255u8 } else { 0u8 }))
                    .unwrap_or_else(|_| mask_half.clone());
                (m_gp, gp_indices, gp_t_zm, gp_norm, mh_gp)
            } else {
                (
                    m.clone(),
                    indices.clone(),
                    t_zm.clone(),
                    t_norm,
                    mask_half.clone(),
                )
            };

        self.paimon_tpl = Some(g);
        self.paimon_mask = Some(m);
        self.paimon_mask_indices = indices;
        self.paimon_t_zm = t_zm;
        self.paimon_t_norm = t_norm;
        self.paimon_tpl_half = Some(tpl_half);
        self.paimon_mask_half = Some(mask_half);
        self.paimon_mask_gp = Some(paimon_mask_gp);
        self.paimon_gp_mask_indices = gp_mask_indices;
        self.paimon_gp_t_zm = gp_t_zm;
        self.paimon_gp_t_norm = gp_t_norm;
        self.paimon_mask_gp_half = Some(paimon_mask_gp_half);
        self.has_paimon_tpl = true;
    }

    fn try_load_cached_paimon(&mut self) {
        let Some(p) = self.paimon_cache_path.as_ref() else {
            return;
        };
        if !p.is_file() {
            return;
        }
        let Ok(archive) = NpzArchive::read_file(p) else {
            return;
        };
        let (Some(tpl_arr), Some(mask_arr)) = (archive.get("tpl_gray"), archive.get("mask")) else {
            return;
        };
        if tpl_arr.shape.len() != 2 || mask_arr.shape != tpl_arr.shape {
            return;
        }
        let (NpyData::U8(tpl_bytes), NpyData::U8(mask_bytes)) = (&tpl_arr.data, &mask_arr.data)
        else {
            return;
        };
        let (h, w) = (tpl_arr.shape[0], tpl_arr.shape[1]);
        let (Ok(tpl), Ok(mask)) = (
            Array2::from_shape_vec((h, w), tpl_bytes.clone()),
            Array2::from_shape_vec((h, w), mask_bytes.clone()),
        ) else {
            return;
        };
        self.init_paimon_matcher(tpl.view(), mask.view());
    }

    fn try_bootstrap_paimon(&mut self, hud_tl_gray: ArrayView2<'_, u8>, lay: &UiLayout) {
        if self.has_paimon_tpl || self.paimon_cache_path.is_none() {
            return;
        }
        let (hh, hw) = hud_tl_gray.dim();
        let px = lay.paimon_rect.x.max(0) as usize;
        let py = lay.paimon_rect.y.max(0) as usize;
        let pw = lay.paimon_rect.width.max(0) as usize;
        let ph = lay.paimon_rect.height.max(0) as usize;
        let x1 = hw.min(px + pw);
        let y1 = hh.min(py + ph);
        if x1.saturating_sub(px) < 16 || y1.saturating_sub(py) < 16 {
            return;
        }
        let crop = hud_tl_gray.slice(s![py..y1, px..x1]);
        let crop_owned = crop.as_standard_layout().into_owned();
        if std_f64_u8(crop_owned.as_slice().unwrap()) < 12.0 {
            return;
        }
        let (ch, cw) = crop_owned.dim();
        let tpl_gray = if (ch, cw) == (77, 68) {
            crop_owned
        } else {
            let interp = if cw > 68 {
                Interpolation::Area
            } else {
                Interpolation::Linear
            };
            let Ok(r) = resize_u8(crop_owned.view(), 68, 77, interp) else {
                return;
            };
            r
        };
        let mut tpl_mask = Array2::<u8>::zeros((77, 68));
        for y in 0..77 {
            let dy = (y as f64 - 38.0) / 35.0;
            for x in 0..68 {
                let dx = (x as f64 - 33.5) / 30.0;
                if dx * dx + dy * dy <= 1.0 {
                    tpl_mask[[y, x]] = 255;
                }
            }
        }
        if let Some(cache_path) = &self.paimon_cache_path {
            let mut archive = NpzArchive::new();
            if let (Ok(a_tpl), Ok(a_mask)) = (
                NpyArray::from_u8(vec![77, 68], tpl_gray.iter().copied().collect()),
                NpyArray::from_u8(vec![77, 68], tpl_mask.iter().copied().collect()),
            ) {
                archive.insert("tpl_gray", a_tpl);
                archive.insert("mask", a_mask);
                let _ = archive.write_file_atomic(cache_path);
            }
        }
        self.init_paimon_matcher(tpl_gray.view(), tpl_mask.view());
    }

    fn check_paimon(&mut self, paimon_maybe_gray: Option<ArrayView2<'_, u8>>, ui_scale: f64) -> f64 {
        self.check_paimon_at(paimon_maybe_gray, ui_scale, false, false, true)
            .0
    }

    fn check_paimon_at(
        &mut self,
        paimon_maybe_gray: Option<ArrayView2<'_, u8>>,
        eff_scale: f64,
        is_gamepad: bool,
        use_upper_mask: bool,
        commit_cache: bool,
    ) -> (f64, Option<(i32, i32)>) {
        if !self.has_paimon_tpl {
            return (1.0, None);
        }
        let paimon_tpl = match self.paimon_tpl.as_ref() {
            Some(t) => t,
            None => return (1.0, None),
        };
        let paimon_tpl_half = match self.paimon_tpl_half.as_ref() {
            Some(t) => t,
            None => return (1.0, None),
        };
        let (paimon_mask, mask_indices, t_zm, t_norm, paimon_mask_half) = if use_upper_mask
            && let (Some(m_gp), Some(mh_gp)) = (
                self.paimon_mask_gp.as_ref(),
                self.paimon_mask_gp_half.as_ref(),
            )
            && !self.paimon_gp_mask_indices.is_empty()
        {
            (
                m_gp,
                &self.paimon_gp_mask_indices,
                &self.paimon_gp_t_zm,
                self.paimon_gp_t_norm,
                mh_gp,
            )
        } else {
            let (Some(m), Some(mh)) = (self.paimon_mask.as_ref(), self.paimon_mask_half.as_ref())
            else {
                return (1.0, None);
            };
            (
                m,
                &self.paimon_mask_indices,
                &self.paimon_t_zm,
                self.paimon_t_norm,
                mh,
            )
        };
        let Some(pm) = paimon_maybe_gray else {
            return (1.0, None);
        };
        let (mh, mw) = pm.dim();
        if mh == 0 || mw == 0 {
            return (1.0, None);
        }
        let (th, tw) = paimon_tpl.dim();
        let sc = eff_scale.max(1e-6);
        let inv_s = 1.0 / sc;
        let rw = tw.max((mw as f64 * inv_s).round_ties_even() as usize);
        let rh = th.max((mh as f64 * inv_s).round_ties_even() as usize);

        if let Some((lx, ly, cached_gp, cached_upper)) = self.paimon_last_xy_1080
            && cached_gp == is_gamepad
            && cached_upper == use_upper_mask
            && lx >= 0
            && ly >= 0
            && (lx as usize + tw) <= rw
            && (ly as usize + th) <= rh
        {
            let px0 = ((lx as f64 * sc).round_ties_even() as isize).clamp(0, mw as isize - 1)
                as usize;
            let py0 = ((ly as f64 * sc).round_ties_even() as isize).clamp(0, mh as isize - 1)
                as usize;
            let px1 =
                mw.min((px0 + 1).max(((lx + tw as i32) as f64 * sc).round_ties_even() as usize));
            let py1 =
                mh.min((py0 + 1).max(((ly + th as i32) as f64 * sc).round_ties_even() as usize));
            let sub = pm.slice(s![py0..py1, px0..px1]);
            let g_sub = if sub.dim() == (th, tw) {
                sub.as_standard_layout().into_owned()
            } else {
                let interp = if sub.dim().1 > tw {
                    Interpolation::Area
                } else {
                    Interpolation::Linear
                };
                match resize_u8(sub, tw, th, interp) {
                    Ok(r) => r,
                    Err(_) => return (1.0, None),
                }
            };
            let gs = g_sub.as_slice().expect("contiguous");
            let mut sum_g = 0.0f64;
            for &idx in mask_indices {
                sum_g += gs[idx] as f64;
            }
            let mean_g = (sum_g / (mask_indices.len() as f64)) as f32;
            let mut dot = 0.0f64;
            let mut sq_g = 0.0f64;
            for (&idx, &tv) in mask_indices.iter().zip(t_zm.iter()) {
                let dv = (gs[idx] as f32 - mean_g) as f64;
                dot += dv * (tv as f64);
                sq_g += dv * dv;
            }
            let g_norm = sq_g.sqrt() + 1e-6;
            let ncc = dot / (g_norm * t_norm as f64);
            if ncc.is_finite() && ncc >= self.config.paimon_thresh {
                self.paimon_check_tick += 1;
                return (ncc, Some((lx, ly)));
            }
        }

        self.paimon_check_tick += 1;
        let (ht_h, wt_h) = paimon_tpl_half.dim();
        let rw_h = wt_h.max(rw / 2);
        let rh_h = ht_h.max(rh / 2);
        let Ok(gray_h) = resize_u8(pm, rw_h, rh_h, Interpolation::Area) else {
            return (0.0, None);
        };
        let Ok(res_h) = match_template_masked_u8(
            gray_h.view(),
            paimon_tpl_half.view(),
            paimon_mask_half.view(),
            TemplateMatchMode::CcoeffNormed,
        ) else {
            return (0.0, None);
        };
        let Ok((_, mv_h_raw, _, ml_h)) = min_max_loc_f32(res_h.view()) else {
            return (0.0, None);
        };
        let mv_h = mv_h_raw as f64;
        if mv_h < self.config.paimon_thresh - 0.12 {
            return (mv_h.max(0.0), None);
        }

        let cx_1080 = (ml_h.0 * 2) as isize;
        let cy_1080 = (ml_h.1 * 2) as isize;
        let x0 = (cx_1080 - 4).max(0) as usize;
        let y0 = (cy_1080 - 4).max(0) as usize;
        let x1 = rw.min(x0 + tw + 8);
        let y1 = rh.min(y0 + th + 8);
        let tw_1080 = x1.saturating_sub(x0);
        let th_1080 = y1.saturating_sub(y0);
        if tw_1080 >= tw && th_1080 >= th {
            let px0 = ((x0 as f64 * sc).round_ties_even() as isize).clamp(0, mw as isize - 1)
                as usize;
            let py0 = ((y0 as f64 * sc).round_ties_even() as isize).clamp(0, mh as isize - 1)
                as usize;
            let px1 = mw.min((px0 + 1).max((x1 as f64 * sc).round_ties_even() as usize));
            let py1 = mh.min((py0 + 1).max((y1 as f64 * sc).round_ties_even() as usize));
            let sub = pm.slice(s![py0..py1, px0..px1]);
            let gray_sub = if sub.dim() == (th_1080, tw_1080) {
                sub.as_standard_layout().into_owned()
            } else {
                let interp = if sub.dim().1 > tw_1080 {
                    Interpolation::Area
                } else {
                    Interpolation::Linear
                };
                match resize_u8(sub, tw_1080, th_1080, interp) {
                    Ok(r) => r,
                    Err(_) => return (mv_h.max(0.0), None),
                }
            };
            if let Ok(res) = match_template_masked_u8(
                gray_sub.view(),
                paimon_tpl.view(),
                paimon_mask.view(),
                TemplateMatchMode::CcoeffNormed,
            ) && let Ok((_, mv_raw, _, ml)) = min_max_loc_f32(res.view())
            {
                let mv = mv_raw as f64;
                if mv >= self.config.paimon_thresh {
                    let matched_xy = ((x0 + ml.0) as i32, (y0 + ml.1) as i32);
                    if commit_cache {
                        self.paimon_last_xy_1080 =
                            Some((matched_xy.0, matched_xy.1, is_gamepad, use_upper_mask));
                    }
                    return (mv, Some(matched_xy));
                }
                return (mv, None);
            }
        }
        (mv_h.max(0.0), None)
    }

    fn check_paimon_for_mode(
        &mut self,
        hud_view: FrameView<'_>,
        lay: &UiLayout,
        is_gamepad: bool,
        commit_cache: bool,
    ) -> PaimonModeCheck {
        let hud_hw = hud_view.width as usize;
        let hud_hh = hud_view.height as usize;
        let pmx = lay.paimon_maybe_rect.x.max(0) as usize;
        let pmy = lay.paimon_maybe_rect.y.max(0) as usize;
        let (pmw, pmh) = if is_gamepad {
            let w = lay
                .paimon_maybe_rect
                .width
                .max((205.0 * lay.scale_ui).round_ties_even() as i32)
                .max(0) as usize;
            let h = lay
                .paimon_maybe_rect
                .height
                .max((138.0 * lay.scale_ui).round_ties_even() as i32)
                .max(0) as usize;
            (w.min(hud_hw.saturating_sub(pmx)), h.min(hud_hh.saturating_sub(pmy)))
        } else {
            (
                lay.paimon_maybe_rect.width.max(0) as usize,
                lay.paimon_maybe_rect.height.max(0) as usize,
            )
        };
        let pm_crop = crop_frame_view_gray(hud_view, pmx, pmy, pmw, pmh);
        let eff_scale = if is_gamepad {
            lay.scale_ui * GAMEPAD_HUD_SCALE
        } else {
            lay.scale_ui
        };
        let (mut score, mut xy_sc) = self.check_paimon_at(
            pm_crop.as_ref().map(|a| a.view()),
            eff_scale,
            is_gamepad,
            is_gamepad,
            commit_cache,
        );
        let mut used_upper = is_gamepad;

        // If a Gamepad-bootstrapped template (which may include a controller badge at bottom)
        // is matched against Desktop HUD, allow upper-face fallback gated by position bounds.
        if !is_gamepad && self.has_paimon_tpl && score < self.config.paimon_thresh {
            let (up_score, up_xy) = self.check_paimon_at(
                pm_crop.as_ref().map(|a| a.view()),
                eff_scale,
                false,
                true,
                false,
            );
            if up_score >= self.config.paimon_thresh.max(0.68)
                && let Some((lx, ly)) = up_xy
            {
                let px_phys = pmx as i32 + (lx as f64 * eff_scale).round_ties_even() as i32;
                let py_phys = pmy as i32 + (ly as f64 * eff_scale).round_ties_even() as i32;
                let lim_x = (45.0 * lay.scale_ui).round_ties_even() as i32;
                let lim_y = (25.0 * lay.scale_ui).round_ties_even() as i32;
                if (px_phys - lay.paimon_rect.x).abs() <= lim_x
                    && (py_phys - lay.paimon_rect.y).abs() <= lim_y
                {
                    score = up_score;
                    xy_sc = Some((lx, ly));
                    used_upper = true;
                    if commit_cache {
                        self.paimon_last_xy_1080 = Some((lx, ly, false, true));
                    }
                }
            }
        }

        let phys_xy = xy_sc.map(|(lx, ly)| {
            (
                pmx as i32 + (lx as f64 * eff_scale).round_ties_even() as i32,
                pmy as i32 + (ly as f64 * eff_scale).round_ties_even() as i32,
            )
        });
        let sc_meta = xy_sc.map(|(lx, ly)| (lx, ly, used_upper));
        PaimonModeCheck {
            score,
            phys_xy,
            sc_meta,
        }
    }

    fn center_cyan_arrow_frac(minimap_bgr: ArrayView3<'_, u8>) -> f64 {
        let (h, w, c) = minimap_bgr.dim();
        if c < 3 || h < 10 || w < 10 {
            return 0.0;
        }
        let y0 = (0.4 * h as f64).round_ties_even() as usize;
        let y1 = (0.6 * h as f64).round_ties_even() as usize;
        let x0 = (0.4 * w as f64).round_ties_even() as usize;
        let x1 = (0.6 * w as f64).round_ties_even() as usize;
        if y1 <= y0 || x1 <= x0 || y1 > h || x1 > w {
            return 0.0;
        }
        let mut cyan = 0usize;
        let mut total = 0usize;
        for y in y0..y1 {
            for x in x0..x1 {
                let b = minimap_bgr[[y, x, 0]] as i16;
                let g = minimap_bgr[[y, x, 1]] as i16;
                let r = minimap_bgr[[y, x, 2]] as i16;
                if b >= 145
                    && g >= 125
                    && (b - r) >= 55
                    && (g - r) >= 30
                    && (b - g).abs() <= 75
                {
                    cyan += 1;
                }
                total += 1;
            }
        }
        if total == 0 {
            0.0
        } else {
            cyan as f64 / total as f64
        }
    }

    /// Detects a genuine active circular minimap when the Paimon Esc badge is absent
    /// (e.g., story quests where Paimon herself is the playable character).
    /// Cheap cyan-center pre-filter runs first so menus/cutscenes/synthetic grayscale
    /// minimaps exit immediately without polar arrow correlation.
    fn is_live_minimap_without_paimon(&self, mm_bgr: ArrayView3<'_, u8>) -> bool {
        let cyan_frac = Self::center_cyan_arrow_frac(mm_bgr);
        if !(PAIMON_LESS_MIN_CYAN_FRAC..=PAIMON_LESS_MAX_CYAN_FRAC).contains(&cyan_frac) {
            return false;
        }
        let (border_ok, coh) = self.gate.check_border_stateless(mm_bgr);
        if !border_ok || coh < PAIMON_LESS_MIN_BORDER_COH {
            return false;
        }
        let arrow = extract_player_arrow_360(mm_bgr);
        arrow.heading_deg.is_some() && arrow.confidence >= PAIMON_LESS_MIN_ARROW_CONF
    }

    fn compute_pivot_offset_frac(
        is_gp: bool,
        scale_ui: f64,
        inset_x_canvas: i32,
        cal: (i32, i32),
        crop_xy: (usize, usize),
        crop_wh: (usize, usize),
    ) -> (f64, f64) {
        let (mw, mh) = crop_wh;
        if mw == 0 || mh == 0 {
            return (0.0, 0.0);
        }
        let (piv_x_1080, piv_y_1080) = if is_gp {
            MINIMAP_PIVOT_GAMEPAD_1080P
        } else {
            MINIMAP_PIVOT_DESKTOP_1080P
        };
        let piv_x_edge = (piv_x_1080 + inset_x_canvas as f64) * scale_ui + cal.0 as f64;
        let piv_y_edge = piv_y_1080 * scale_ui + cal.1 as f64;
        let crop_cx_edge = crop_xy.0 as f64 + 0.5 * mw as f64;
        let crop_cy_edge = crop_xy.1 as f64 + 0.5 * mh as f64;
        (
            ((piv_x_edge - crop_cx_edge) / mw as f64).clamp(-0.08, 0.08),
            ((piv_y_edge - crop_cy_edge) / mh as f64).clamp(-0.08, 0.08),
        )
    }

    fn get_layout(&mut self, frame_w: u32, frame_h: u32, gamepad_mode: bool) -> CvResult<UiLayout> {
        let key = (frame_w, frame_h, gamepad_mode);
        if let Some(&lay) = self.layout_cache.get(&key) {
            return Ok(lay);
        }
        let lay = compute_ui_layout(frame_w, frame_h, gamepad_mode)?;
        self.layout_cache.insert(key, lay);
        Ok(lay)
    }

    fn resolve_timestamp(&self, now: Option<f64>) -> f64 {
        if let Some(t) = now {
            return t;
        }
        let ts = self.start_instant.elapsed().as_secs_f64();
        if let Some(prev) = self.fsm.last_timestamp
            && ts < prev
        {
            return prev;
        }
        ts
    }

    fn get_annulus_mask(&mut self, size: usize) -> &Array2<u8> {
        if !self.annulus_masks.contains_key(&size) {
            let mut mask = Array2::<u8>::zeros((size, size));
            let c = (size.saturating_sub(1)) as f64 * 0.5;
            let r_max = size as f64 * 0.5;
            let inner_r = self.config.annulus_inner_ratio * r_max;
            let outer_r = self.config.annulus_outer_ratio * r_max;
            for y in 0..size {
                let dy = y as f64 - c;
                for x in 0..size {
                    let dx = x as f64 - c;
                    let rr = dx.hypot(dy);
                    if rr > inner_r && rr <= outer_r {
                        mask[[y, x]] = 255;
                    }
                }
            }
            self.annulus_masks.insert(size, mask);
        }
        self.annulus_masks.get(&size).unwrap()
    }

    fn span_for_regime(&self, regime: ZoomRegime) -> f64 {
        match regime {
            ZoomRegime::City => self.config.city_span_world,
            ZoomRegime::OpenWorld => self.config.open_world_span_world,
        }
    }

    fn patch_params_for_regime(&self, regime: ZoomRegime) -> (f64, f64, f64) {
        match regime {
            ZoomRegime::City => (
                self.config.city_span_world,
                self.config.search_radius_city,
                self.config.city_patch_px_per_unit,
            ),
            ZoomRegime::OpenWorld => (
                self.config.open_world_span_world,
                self.config.search_radius_open_world,
                self.config.open_world_patch_px_per_unit,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_pose(
        &self,
        timestamp: f64,
        stationary: bool,
        match_method: &str,
        reason: Option<String>,
        should_broadcast_web: bool,
        paimon_score: f64,
        sift_inliers: usize,
    ) -> MinimapPose {
        MinimapPose {
            state: self.fsm.state,
            map_id: self.fsm.map_id,
            world_x: self.fsm.x,
            world_y: self.fsm.y,
            lat: self.fsm.y,
            lng: self.fsm.x,
            camera_heading: self.camera_heading,
            body_heading: self.body_heading,
            view_heading: self.view_heading,
            minimap_mode: self.minimap_mode,
            zoom_regime: self.zoom_regime,
            is_underground: self.fsm.is_underground,
            floor_id: self.fsm.floor_id,
            confidence: self.fsm.confidence,
            timestamp,
            hdr_clipped: self.last_hdr_clipped,
            floor_name: self.fsm.floor_name.clone(),
            stationary,
            match_method: match_method.to_owned(),
            map_rotation_deg: self.map_rotation_deg,
            reason,
            should_broadcast_web,
            span_world: self.confirmed_span_world,
            paimon_score,
            sift_inliers,
            zoom_tier: self.last_zoom_tier,
            cal_dx_px: self.cal_dx_px,
            cal_dy_px: self.cal_dy_px,
        }
    }

    pub fn active_gamepad_hud(&self) -> bool {
        self.active_gamepad_hud
    }

    pub fn minimap_capture_rect_active(&mut self, frame_w: u32, frame_h: u32) -> CvResult<RectI32> {
        let gp = self.active_gamepad_hud;
        self.minimap_capture_rect(frame_w, frame_h, gp)
    }

    pub fn minimap_capture_rect(
        &mut self,
        frame_w: u32,
        frame_h: u32,
        gamepad_mode: bool,
    ) -> CvResult<RectI32> {
        let lay = self.get_layout(frame_w, frame_h, gamepad_mode)?;
        Ok(RectI32 {
            x: (lay.minimap_rect.x + self.cal_dx_px).max(0),
            y: (lay.minimap_rect.y + self.cal_dy_px).max(0),
            width: lay.minimap_rect.width,
            height: lay.minimap_rect.height,
        })
    }

    #[inline]
    fn clear_unverified_hold(&mut self) {
        self.anchor_hold_streak = 0;
        self.anchor_hold_moving_frames = 0;
        self.unverified_since_ts = None;
        self.last_unverified_reprobe_ts = None;
    }

    #[inline]
    fn is_holding_unverified_pose(&self) -> bool {
        self.anchor_hold_streak > 0
            || self.motion_fallback_frames > 0
            || self.fsm.last_absolute_fix_timestamp.is_none()
    }

    fn reset_layout_tracking_state(&mut self, frame_w: u32, frame_h: u32, is_gamepad: bool) {
        self.active_gamepad_hud = is_gamepad;
        self.hud_frame_size = Some((frame_w, frame_h, is_gamepad));
        self.cal_offset_samples.clear();
        self.cal_dx_px = 0;
        self.cal_dy_px = 0;
        self.cal_locked = false;
        self.alt_layout_gate_streak = 0;
        self.paimon_missing_streak = 0;
        self.paimon_hidden_live_streak = 0;
        self.paimon_hidden_live_since_ts = None;
        self.gate.reset_keyframe();
        self.clear_phase_keyframe();
        self.clear_unverified_hold();
        self.cone_sector_ref = None;
        self.cone_sector_prev = None;
        self.cone_static_streak = 0;
        self.pending_body_heading = None;
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_external_anchor_core(
        &mut self,
        map_id: i32,
        world_x: f64,
        world_y: f64,
        is_underground: bool,
        floor_id: Option<i32>,
        floor_name: &str,
        timestamp: Option<f64>,
    ) -> CvResult<f64> {
        let ts = self.resolve_timestamp(timestamp);
        self.last_timestamp = ts;
        self.fsm.set_anchor(
            map_id,
            world_x,
            world_y,
            ts,
            is_underground,
            floor_id,
            floor_name,
        )?;
        if map_id != 2
            && let Some(ref reloc) = self.global_relocator
            && !reloc.is_sync_mode()
            && !reloc.is_ready_for_map(map_id)
            && reloc.has_map(map_id)
        {
            reloc.warmup_map_async(map_id);
        }
        self.motion_fallback_frames = 0;
        self.clear_unverified_hold();
        self.clear_phase_keyframe();
        self.zoom_regime = ZoomRegime::OpenWorld;
        self.zoom_alt_streak = 0;
        self.confirmed_span_world = self.config.open_world_span_world;
        self.span_confirmed = false;
        self.last_zoom_tier = -1;
        self.floor_switch_streak = 0;
        self.floor_switch_candidate_id = None;
        self.pending_layer_key = None;
        self.pending_layer_score = 0;
        self.direct_floor_cand = None;
        self.direct_floor_streak = 0;
        self.last_ug_cell_pending = false;
        self.pause_start_ts = None;
        self.long_pause_pending = false;
        self.just_resumed_from_pause = false;
        self.resume_frames_left = 0;
        self.relocate_tier2_left = 0;
        self.consecutive_sift_misses = 0;
        self.sift_interframe_budget = 0;
        self.global_vote_bins.clear();
        self.global_vote_map_id = None;
        self.global_query_count = 0;
        self.global_consec_fails = 0;
        self.global_next_allowed_ts = 0.0;
        self.last_sift_inliers = 0;
        self.stationary_settled = true;
        self.cone_sector_ref = None;
        self.cone_sector_prev = None;
        self.cone_static_streak = 0;
        self.pending_body_heading = None;
        self.gate.reset_keyframe();
        Ok(ts)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_map_m_anchor(
        &mut self,
        map_id: i32,
        world_x: f64,
        world_y: f64,
        is_underground: bool,
        floor_id: Option<i32>,
        floor_name: &str,
        timestamp: Option<f64>,
    ) -> CvResult<MinimapPose> {
        let ts = self.apply_external_anchor_core(
            map_id,
            world_x,
            world_y,
            is_underground,
            floor_id,
            floor_name,
            timestamp,
        )?;
        self.anchored_while_map_m_open = true;
        self.map_m_floor_grace_until_ts = Some(ts + 2.5);
        self.map_m_anchor_xy = Some((world_x, world_y));
        self.manual_floor_lock = None;
        Ok(self.build_pose(ts, false, "map_m_anchor", None, true, 1.0, 0))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_manual_anchor(
        &mut self,
        map_id: i32,
        world_x: f64,
        world_y: f64,
        is_underground: bool,
        floor_id: Option<i32>,
        floor_name: &str,
        lock_floor: bool,
        timestamp: Option<f64>,
    ) -> CvResult<MinimapPose> {
        let ts = self.apply_external_anchor_core(
            map_id,
            world_x,
            world_y,
            is_underground,
            floor_id,
            floor_name,
            timestamp,
        )?;
        self.anchored_while_map_m_open = false;
        self.map_m_floor_grace_until_ts = Some(ts + 2.5);
        self.map_m_anchor_xy = Some((world_x, world_y));
        self.manual_floor_lock = if lock_floor {
            Some(ManualFloorLock {
                map_id,
                is_underground,
                floor_id,
                floor_name: self.fsm.floor_name.clone(),
                anchor_xy: (world_x, world_y),
            })
        } else {
            None
        };
        Ok(self.build_pose(ts, false, "manual_anchor", None, true, 1.0, 0))
    }

    pub fn clear_manual_floor_lock(&mut self) -> bool {
        let had = self.manual_floor_lock.take().is_some();
        self.direct_floor_cand = None;
        self.direct_floor_streak = 0;
        had
    }

    pub fn manual_floor_locked(&self) -> bool {
        self.manual_floor_lock.is_some()
    }

    pub fn pause(
        &mut self,
        now: Option<f64>,
        reason: &str,
        paimon_score: f64,
    ) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;
        self.fsm.pause(ts)?;
        if self.pause_start_ts.is_none() {
            self.pause_start_ts = Some(ts);
            self.global_vote_bins.clear();
            self.global_vote_map_id = None;
            self.global_query_count = 0;
            self.global_consec_fails = 0;
            self.global_next_allowed_ts = 0.0;
        }
        if let Some(ps) = self.pause_start_ts
            && (ts - ps) >= 1.2
        {
            self.long_pause_pending = true;
            self.relocate_tier2_left = 2;
        }
        self.just_resumed_from_pause = true;
        self.resume_frames_left = 8;
        if self.anchored_while_map_m_open
            && (reason == "map_m_open" || reason == "paimon_hidden")
        {
            // Keep the 2.5s post-M-Map floor grace anchored to when M-Map + fade-out actually closes.
            self.map_m_floor_grace_until_ts = Some(ts + 2.5);
        }
        if reason != "paimon_hidden" {
            self.paimon_hidden_live_streak = 0;
            self.paimon_hidden_live_since_ts = None;
        }
        self.sift_interframe_budget = 0;
        self.stationary_settled = true;
        self.cone_sector_ref = None;
        self.cone_sector_prev = None;
        self.cone_static_streak = 0;
        self.pending_body_heading = None;
        self.clear_unverified_hold();
        self.clear_phase_keyframe();
        self.gate.reset_keyframe();
        let method = if reason.contains("paimon") {
            "paimon_pause"
        } else {
            "paused"
        };
        Ok(self.build_pose(
            ts,
            false,
            method,
            Some(reason.to_owned()),
            false,
            paimon_score,
            0,
        ))
    }

    pub fn on_loading_screen(&mut self, now: Option<f64>) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;
        if self.pause_start_ts.is_none() {
            self.pause_start_ts = Some(ts);
        }
        self.long_pause_pending = true;
        self.relocate_tier2_left = 2;
        self.just_resumed_from_pause = true;
        self.resume_frames_left = 10;
        self.sift_interframe_budget = 0;
        self.paimon_hidden_live_streak = 0;
        self.paimon_hidden_live_since_ts = None;
        self.stationary_settled = true;
        self.pending_layer_key = None;
        self.pending_layer_score = 0;
        self.global_vote_bins.clear();
        self.global_vote_map_id = None;
        self.global_query_count = 0;
        self.global_consec_fails = 0;
        self.global_next_allowed_ts = 0.0;
        self.cone_sector_ref = None;
        self.cone_sector_prev = None;
        self.cone_static_streak = 0;
        self.pending_body_heading = None;
        self.clear_unverified_hold();
        self.clear_phase_keyframe();
        self.gate.reset_keyframe();
        self.fsm.pause(ts)?;
        Ok(self.build_pose(
            ts,
            false,
            "loading_pause",
            Some("loading_screen".to_owned()),
            false,
            0.0,
            0,
        ))
    }

    pub fn ingest_measurement(
        &mut self,
        measurement: PoseMeasurement,
        now: Option<f64>,
    ) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;
        let (acc, _, reason) = self.fsm.update(&measurement, ts)?;
        if measurement.found && measurement.match_method != "motion" {
            self.motion_fallback_frames = 0;
            if acc {
                self.clear_unverified_hold();
            }
        }
        Ok(self.build_pose(
            ts,
            false,
            &measurement.match_method,
            reason,
            acc,
            1.0,
            0,
        ))
    }

    #[inline]
    fn parabolic_peak_offset(v_prev: f64, v_curr: f64, v_next: f64) -> f64 {
        let denom = v_prev - 2.0 * v_curr + v_next;
        if denom.abs() > 1e-6 {
            (0.5 * (v_prev - v_next) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        }
    }

    fn get_cone_masked_annulus(
        &mut self,
        size: usize,
        exclude_cone_cw_deg: Option<f64>,
        half_fov_deg: f64,
    ) -> Array2<u8> {
        let mut mask = self.get_annulus_mask(size).clone();
        if let Some(ang) = exclude_cone_cw_deg
            && ang.is_finite()
        {
            let c = (size / 2) as f64;
            let cv_ang = wrap_angle_360(ang) - 90.0;
            let sz_f = size as f64;
            draw_filled_ellipse_sector_u8(
                &mut mask,
                c,
                c,
                sz_f,
                sz_f,
                cv_ang - half_fov_deg,
                cv_ang + half_fov_deg,
                0,
            );
        }
        mask
    }

    fn get_cone_rays_masked_annulus(
        &mut self,
        size: usize,
        exclude_cone_cw_deg: Option<f64>,
        inner_deg: f64,
        outer_deg: f64,
    ) -> Array2<u8> {
        let mut mask = self.get_annulus_mask(size).clone();
        if let Some(ang) = exclude_cone_cw_deg
            && ang.is_finite()
        {
            let c = (size / 2) as f64;
            let cv_ang = wrap_angle_360(ang) - 90.0;
            let sz_f = size as f64;
            draw_filled_ellipse_sector_u8(
                &mut mask,
                c,
                c,
                sz_f,
                sz_f,
                cv_ang - outer_deg,
                cv_ang - inner_deg,
                0,
            );
            draw_filled_ellipse_sector_u8(
                &mut mask,
                c,
                c,
                sz_f,
                sz_f,
                cv_ang + inner_deg,
                cv_ang + outer_deg,
                0,
            );
        }
        mask
    }

    fn prepare_minimap_clean_mask(
        mm_bgr: Option<ArrayView3<'_, u8>>,
        tpl_sz: usize,
        pre_rotate_cw_deg: f64,
        include_white_icons: bool,
        include_cave_border: bool,
        expand_compact_icon_halos: bool,
    ) -> Option<Array2<u8>> {
        let bgr = mm_bgr?;
        if tpl_sz < 16 || bgr.dim().2 < 3 {
            return None;
        }
        let mut combined = compute_minimap_icon_mask_with_halo(
            bgr,
            tpl_sz,
            include_white_icons,
            expand_compact_icon_halos,
        );
        if include_cave_border
            && let Some((cave_m, hit_frac)) = compute_radial_cave_interior_mask(bgr, tpl_sz)
            && hit_frac >= 0.25
        {
            for (dst, &cv) in combined.iter_mut().zip(cave_m.iter()) {
                if cv == 0 {
                    *dst = 0;
                }
            }
        }
        if pre_rotate_cw_deg.abs() > 0.25 {
            let m_rot = get_rotation_matrix_2d(
                ((tpl_sz - 1) as f64 * 0.5, (tpl_sz - 1) as f64 * 0.5),
                -pre_rotate_cw_deg,
                1.0,
            );
            if let Ok(rot) = warp_affine_u8(
                combined.view(),
                &m_rot,
                tpl_sz,
                tpl_sz,
                Interpolation::Nearest,
                false,
                BorderMode::Constant(255.0),
            ) {
                combined = rot;
            }
        }
        Some(combined)
    }

    #[allow(clippy::too_many_arguments)]
    fn match_annulus_template(
        &mut self,
        minimap_gray: ArrayView2<'_, u8>,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
        regime: ZoomRegime,
        pre_rotate_cw_deg: f64,
        exclude_cone_cw_deg: Option<f64>,
    ) -> Option<(f64, f64, f64)> {
        let (span_world, search_rad, target_ppu) = self.patch_params_for_regime(regime);
        let half_extent = 0.5 * span_world + search_rad;
        let (ref_patch_opt, meta) =
            self.tile_cache
                .extract_local_patch(map_id, anchor_x, anchor_y, half_extent, target_ppu);
        let ref_patch = ref_patch_opt?;
        if ref_patch.is_empty() || std_f64_u8(ref_patch.as_slice().unwrap()) < 3.0 {
            return None;
        }

        let ds = self.config.match_downscale;
        let (ref_h, ref_w) = ref_patch.dim();
        let ds_w = round_usize_even(ref_w as f64 * ds).max(24);
        let ds_h = round_usize_even(ref_h as f64 * ds).max(24);
        let eff_ppu_x = meta.px_per_unit * (ds_w as f64 / ref_w as f64);
        let eff_ppu_y = meta.px_per_unit * (ds_h as f64 / ref_h as f64);
        let ref_ds = resize_u8(ref_patch.view(), ds_w, ds_h, Interpolation::Area).ok()?;

        let mm_rot_owned;
        let mm_work = if pre_rotate_cw_deg.abs() > 0.25 {
            let (mh, mw) = minimap_gray.dim();
            let m_rot = get_rotation_matrix_2d(
                ((mw - 1) as f64 * 0.5, (mh - 1) as f64 * 0.5),
                -pre_rotate_cw_deg,
                1.0,
            );
            mm_rot_owned = warp_affine_u8(
                minimap_gray,
                &m_rot,
                mw,
                mh,
                Interpolation::Linear,
                false,
                BorderMode::Replicate,
            )
            .ok()?;
            mm_rot_owned.view()
        } else {
            minimap_gray
        };

        let tpl_sz = round_usize_even(span_world * eff_ppu_x).max(20);
        if tpl_sz >= ds_w.saturating_sub(2) || tpl_sz >= ds_h.saturating_sub(2) {
            return None;
        }
        let tpl_ds = resize_u8(mm_work, tpl_sz, tpl_sz, Interpolation::Area).ok()?;
        let eff_cone = exclude_cone_cw_deg.map(|c| wrap_angle_360(c + pre_rotate_cw_deg));
        let mut mask = self.get_cone_masked_annulus(tpl_sz, eff_cone, 52.0);

        let mut base_cnt = 0usize;
        let mut non_bright_cnt = 0usize;
        for y in 0..tpl_sz {
            for x in 0..tpl_sz {
                if mask[[y, x]] > 0 {
                    base_cnt += 1;
                    if tpl_ds[[y, x]] < 235 {
                        non_bright_cnt += 1;
                    }
                }
            }
        }
        if non_bright_cnt >= (0.65 * base_cnt.max(1) as f64) as usize {
            for y in 0..tpl_sz {
                for x in 0..tpl_sz {
                    if tpl_ds[[y, x]] >= 235 {
                        mask[[y, x]] = 0;
                    }
                }
            }
        }

        let mut active_vals = Vec::with_capacity(tpl_sz * tpl_sz);
        for y in 0..tpl_sz {
            for x in 0..tpl_sz {
                if mask[[y, x]] > 0 {
                    active_vals.push(tpl_ds[[y, x]]);
                }
            }
        }
        if std_f64_u8(&active_vals) < 3.0 {
            return None;
        }

        let res = match_template_masked_u8(
            ref_ds.view(),
            tpl_ds.view(),
            mask.view(),
            TemplateMatchMode::CcoeffNormed,
        )
        .ok()?;
        let (_, max_val, _, (mx, my)) = min_max_loc_f32(res.view()).ok()?;
        let corr = max_val as f64;
        if !corr.is_finite() {
            return None;
        }

        let (rh, rw) = res.dim();
        let sx_off = if mx > 0 && mx + 1 < rw {
            Self::parabolic_peak_offset(
                res[[my, mx - 1]] as f64,
                res[[my, mx]] as f64,
                res[[my, mx + 1]] as f64,
            )
        } else {
            0.0
        };
        let sy_off = if my > 0 && my + 1 < rh {
            Self::parabolic_peak_offset(
                res[[my - 1, mx]] as f64,
                res[[my, mx]] as f64,
                res[[my + 1, mx]] as f64,
            )
        } else {
            0.0
        };

        let pred_wx_crop = meta.origin_wx + (mx as f64 + sx_off + 0.5 * tpl_sz as f64) / eff_ppu_x;
        let pred_wy_crop = meta.origin_wy + (my as f64 + sy_off + 0.5 * tpl_sz as f64) / eff_ppu_y;
        let (pred_wx, pred_wy) =
            self.apply_pivot_offset(pred_wx_crop, pred_wy_crop, span_world, -pre_rotate_cw_deg);
        Some((pred_wx, pred_wy, corr))
    }

    fn estimate_follow_view_orb(
        &mut self,
        minimap_gray: ArrayView2<'_, u8>,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
        regime: ZoomRegime,
    ) -> Option<(f64, f64, f64, f64, usize)> {
        let (mh, mw) = minimap_gray.dim();
        let mm_sz = mh.min(mw);
        let span_world = self.span_for_regime(regime);
        let search_rad = match regime {
            ZoomRegime::City => self.config.search_radius_city,
            ZoomRegime::OpenWorld => self.config.search_radius_open_world,
        };
        let ppu = mm_sz as f64 / span_world;
        let half_extent = 0.5 * span_world + search_rad;
        let (ref_patch_opt, meta) =
            self.tile_cache
                .extract_local_patch(map_id, anchor_x, anchor_y, half_extent, ppu);
        let ref_patch = ref_patch_opt?;
        if ref_patch.is_empty() || std_f64_u8(ref_patch.as_slice().unwrap()) < 5.0 {
            return None;
        }

        let ref_eq = clahe_u8(ref_patch.view(), 2.0, (8, 8)).ok()?;
        let mm_sq = if mh == mw {
            minimap_gray.to_owned()
        } else {
            resize_u8(minimap_gray, mm_sz, mm_sz, Interpolation::Area).ok()?
        };
        let mm_eq = clahe_u8(mm_sq.view(), 2.0, (8, 8)).ok()?;
        let mm_mask = self.get_annulus_mask(mm_sz).clone();

        let (kp_r, des_r) = self.orb.detect_and_compute(ref_eq.view(), None).ok()?;
        let (kp_m, des_m) = self
            .orb
            .detect_and_compute(mm_eq.view(), Some(mm_mask.view()))
            .ok()?;
        if kp_r.len() < 8 || kp_m.len() < 8 {
            return None;
        }

        let raw_matches = bf_knn_match_hamming(&des_r, &des_m, 2);
        let mut pts_r = Vec::new();
        let mut pts_m = Vec::new();
        for pair in raw_matches {
            if pair.len() == 2 && pair[0].distance < 0.78 * pair[1].distance {
                let kr = kp_r[pair[0].query_idx];
                let km = kp_m[pair[0].train_idx];
                pts_r.push([kr.x, kr.y]);
                pts_m.push([km.x, km.y]);
            }
        }
        let n_good = pts_r.len();
        if n_good < 4usize.max(self.config.follow_view_min_inliers) {
            return None;
        }

        let (m, inliers) = estimate_affine_partial_2d_ransac(&pts_r, &pts_m, 4.0, 2000, 0.99)?;
        let inlier_count: usize = inliers.iter().map(|&v| if v > 0 { 1 } else { 0 }).sum();
        if inlier_count < self.config.follow_view_min_inliers {
            return None;
        }

        let scale_est = m[0].hypot(m[3]);
        if !(0.72..=1.38).contains(&scale_est) {
            return None;
        }
        let theta_map_deg = m[3].atan2(m[0]).to_degrees();
        let m_inv = invert_affine_transform(&m)?;
        let mm_cx = (mm_sz - 1) as f64 * 0.5;
        let mm_cy = (mm_sz - 1) as f64 * 0.5;
        let ref_cx = m_inv[0] * mm_cx + m_inv[1] * mm_cy + m_inv[2];
        let ref_cy = m_inv[3] * mm_cx + m_inv[4] * mm_cy + m_inv[5];
        let pred_wx_crop = meta.origin_wx + (ref_cx + 0.5) / meta.px_per_unit;
        let pred_wy_crop = meta.origin_wy + (ref_cy + 0.5) / meta.px_per_unit;
        let (pred_wx, pred_wy) =
            self.apply_pivot_offset(pred_wx_crop, pred_wy_crop, span_world, theta_map_deg);

        let inlier_ratio = inlier_count as f64 / (n_good.max(1) as f64);
        let orb_conf = (0.45 + 0.35 * (inlier_count as f64 / 40.0).min(1.0) + 0.15 * inlier_ratio)
            .clamp(0.50, 0.95);
        Some((pred_wx, pred_wy, theta_map_deg, orb_conf, inlier_count))
    }

    fn prepare_phase_patch(
        &self,
        minimap_gray: ArrayView2<'_, u8>,
        exclude_cone_cw_deg: Option<f64>,
    ) -> Option<Array2<f32>> {
        let (h, w) = minimap_gray.dim();
        let y0 = round_usize_even(0.20 * h as f64).min(h.saturating_sub(1));
        let y1 = round_usize_even(0.80 * h as f64).clamp(y0 + 1, h);
        let x0 = round_usize_even(0.20 * w as f64).min(w.saturating_sub(1));
        let x1 = round_usize_even(0.80 * w as f64).clamp(x0 + 1, w);
        let crop = minimap_gray.slice(s![y0..y1, x0..x1]);
        let resized_u8 =
            resize_u8(crop, self.phase_size, self.phase_size, Interpolation::Area).ok()?;
        let mut resized = resized_u8.mapv(|v| v as f32);
        let mean_val =
            (resized.iter().map(|&v| v as f64).sum::<f64>() / (resized.len().max(1) as f64)) as f32;
        let c = (self.phase_size / 2) as i32;
        let rad = round_usize_even(0.26 * c as f64) as i32;
        draw_filled_circle_f32(&mut resized, c, c, rad, mean_val);
        if let Some(ang) = exclude_cone_cw_deg
            && ang.is_finite()
        {
            let cv_ang = wrap_angle_360(ang) - 90.0;
            let sz_f = self.phase_size as f64;
            draw_filled_ellipse_sector_f32(
                &mut resized,
                c as f64,
                c as f64,
                sz_f,
                sz_f,
                cv_ang - 48.0,
                cv_ang + 48.0,
                mean_val,
            );
        }
        Some(resized)
    }

    #[inline]
    fn current_phase_world_per_px(&self) -> f64 {
        let span_world = if self.span_confirmed {
            self.confirmed_span_world
        } else {
            self.span_for_regime(self.zoom_regime)
        };
        (0.60 * span_world) / (self.phase_size as f64)
    }

    fn clear_phase_keyframe(&mut self) {
        self.prev_phase_gray = None;
        self.phase_keyframe_gray = None;
        self.phase_keyframe_anchor = None;
        self.phase_keyframe_scale = self.current_phase_world_per_px();
        self.prev_mm_gray_for_phase = None;
        self.prev_cone_excl_for_phase = None;
    }

    fn seed_phase_keyframe_lazy(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        cone_excl: f64,
        anchor_xy: Option<(f64, f64)>,
    ) {
        self.prev_mm_gray_for_phase = Some(mm_gray.to_owned());
        self.prev_cone_excl_for_phase = Some(cone_excl);
        self.prev_phase_gray = None;
        self.phase_keyframe_gray = None;
        self.phase_keyframe_anchor = anchor_xy.or_else(|| self.fsm.x.zip(self.fsm.y));
        self.phase_keyframe_scale = self.current_phase_world_per_px();
    }

    fn ensure_phase_keyframe_ready(&mut self) {
        if self.phase_keyframe_gray.is_some() {
            if self.phase_keyframe_anchor.is_none() {
                self.phase_keyframe_anchor = self.fsm.x.zip(self.fsm.y);
                self.phase_keyframe_scale = self.current_phase_world_per_px();
            }
            return;
        }
        if let Some(prev) = self.prev_phase_gray.clone() {
            self.phase_keyframe_gray = Some(prev);
            if self.phase_keyframe_anchor.is_none() {
                self.phase_keyframe_anchor = self.fsm.x.zip(self.fsm.y);
            }
            self.phase_keyframe_scale = self.current_phase_world_per_px();
            return;
        }
        if let Some(prev_mm) = self.prev_mm_gray_for_phase.take() {
            let kf = self.prepare_phase_patch(prev_mm.view(), self.prev_cone_excl_for_phase);
            self.phase_keyframe_gray = kf.clone();
            self.prev_phase_gray = kf;
            if self.phase_keyframe_anchor.is_none() {
                self.phase_keyframe_anchor = self.fsm.x.zip(self.fsm.y);
            }
            self.phase_keyframe_scale = self.current_phase_world_per_px();
        }
    }

    fn promote_phase_keyframe(
        &mut self,
        curr_phase: Array2<f32>,
        anchor_wx: f64,
        anchor_wy: f64,
    ) {
        self.phase_keyframe_gray = Some(curr_phase.clone());
        self.prev_phase_gray = Some(curr_phase);
        self.phase_keyframe_anchor = Some((anchor_wx, anchor_wy));
        self.phase_keyframe_scale = self.current_phase_world_per_px();
    }

    fn run_phase_correlate_fallback(
        &self,
        curr_phase: ArrayView2<'_, f32>,
    ) -> Option<PhaseFallbackEstimate> {
        let keyframe = self
            .phase_keyframe_gray
            .as_ref()
            .or(self.prev_phase_gray.as_ref())?;
        let (ax, ay) = self
            .phase_keyframe_anchor
            .or_else(|| self.fsm.x.zip(self.fsm.y))?;
        if curr_phase.dim() != keyframe.dim() {
            return None;
        }
        let peak = phase_correlate_with_peak_quality(
            keyframe.view(),
            curr_phase,
            Some(self.hann_window.view()),
        )?;
        if !peak.dx.is_finite() || !peak.dy.is_finite() || !peak.response.is_finite() {
            return None;
        }
        if peak.response < self.config.phase_min_response {
            return None;
        }
        if peak.psr.is_nan()
            || peak.psr < PHASE_PEAK_MIN_PSR
            || peak.peak_to_second_ratio.is_nan()
            || peak.peak_to_second_ratio < PHASE_PEAK_MIN_RATIO
        {
            return None;
        }
        let shift_mag = peak.dx.hypot(peak.dy);
        if !shift_mag.is_finite()
            || shift_mag > self.config.phase_max_shift_frac * (self.phase_size as f64)
        {
            return None;
        }
        let world_units_per_phase_px =
            if self.phase_keyframe_scale.is_finite() && self.phase_keyframe_scale > 0.0 {
                self.phase_keyframe_scale
            } else {
                self.current_phase_world_per_px()
            };
        let step_mx = -peak.dx * world_units_per_phase_px;
        let step_my = -peak.dy * world_units_per_phase_px;
        let (step_wx, step_wy) =
            if self.minimap_mode == MinimapMode::FollowView && self.map_rotation_deg.abs() > 0.5 {
                let rad = (-self.map_rotation_deg).to_radians();
                let (s, c) = rad.sin_cos();
                (c * step_mx - s * step_my, s * step_mx + c * step_my)
            } else {
                (step_mx, step_my)
            };
        let world_x = ax + step_wx;
        let world_y = ay + step_wy;
        if !world_x.is_finite() || !world_y.is_finite() {
            return None;
        }
        let conf = (0.34 + 0.30 * peak.response).clamp(0.36, 0.58);
        let min_promote_resp = self
            .config
            .phase_min_response
            .max(PHASE_KEYFRAME_MIN_PROMOTE_RESP);
        let should_promote = shift_mag >= PHASE_KEYFRAME_STEP_PX
            && peak.response >= min_promote_resp
            && peak.psr >= PHASE_KEYFRAME_MIN_PROMOTE_PSR
            && peak.peak_to_second_ratio >= PHASE_KEYFRAME_MIN_PROMOTE_RATIO;
        Some(PhaseFallbackEstimate {
            world_x,
            world_y,
            confidence: conf,
            should_promote,
        })
    }

    #[inline]
    fn cone_mask_heading(&self) -> Option<f64> {
        self.cone_raw_heading.or(self.camera_heading)
    }

    fn update_headings_from_color(
        &mut self,
        minimap_bgr_or_bgra: Option<ArrayView3<'_, u8>>,
        frame_diff: f64,
        alpha_diff: f64,
        center_diff: f64,
        ts: f64,
    ) -> (Option<f64>, Option<f64>) {
        const BODY_MIN_CONF: f64 = 0.45;
        const BODY_GLITCH_JUMP_DEG: f64 = 65.0;
        const BODY_GLITCH_HIGH_CONF: f64 = 0.72;

        let arrow_diff_thresh = if self.body_heading.is_some() {
            self.config.arrow_gate_change_diff
        } else {
            self.config.gate_cone_change_diff
        };
        let arrow_may_have_changed =
            self.body_heading.is_none() || center_diff >= arrow_diff_thresh;
        if arrow_may_have_changed && let Some(mm) = minimap_bgr_or_bgra {
            let det = extract_player_arrow_360(mm);
            if let Some(deg) = det.heading_deg
                && det.confidence >= BODY_MIN_CONF
            {
                let accept_body = if let Some(prev_b) = self.body_heading {
                    let jump = shortest_angle_delta(prev_b, deg).abs();
                    if jump > BODY_GLITCH_JUMP_DEG && det.confidence < BODY_GLITCH_HIGH_CONF {
                        let confirmed = self.pending_body_heading.is_some_and(|(pa, pt)| {
                            let dt = ts - pt;
                            (0.0..=0.18).contains(&dt)
                                && shortest_angle_delta(pa, deg).abs() <= 35.0
                        });
                        if confirmed {
                            self.pending_body_heading = None;
                            true
                        } else {
                            self.pending_body_heading = Some((deg, ts));
                            false
                        }
                    } else {
                        self.pending_body_heading = None;
                        true
                    }
                } else {
                    self.pending_body_heading = None;
                    true
                };
                if accept_body {
                    self.body_heading = self.body_smoother.update(Some(deg));
                    self.body_conf = det.confidence;
                }
            }
        }

        // Inner-cone 64-sector snow/blizzard stability gate: runs on BOTH 60 Hz fast-heading
        // ticks and 20 Hz full ticks (whenever not using live Tier-1 BGRA alpha).
        // Standing still in heavy Snezhnaya snow + pulsing rim icons produces top-3 sector diff
        // ~1.3..2.1, whereas even a tiny 1-5 deg real camera turn jumps to 9.4..34.2.
        let has_live_alpha = minimap_bgr_or_bgra.is_some_and(has_non_opaque_alpha);
        let curr_cone_sectors = if !has_live_alpha {
            minimap_bgr_or_bgra.and_then(inner_cone_sector_profile)
        } else {
            None
        };
        let prev_source = self.camera_fuser.source();
        let sector_static = !has_live_alpha
            && self.camera_heading.is_some()
            && prev_source != FuserSource::Body
            && curr_cone_sectors
                .as_ref()
                .zip(self.cone_sector_ref.as_ref())
                .is_some_and(|(cur, rf)| {
                    inner_cone_sector_top3_diff(cur, rf) < CONE_STATIC_SECTOR_TOP3_THRESH
                });

        let cone_may_have_changed = !sector_static
            && (self.camera_heading.is_none()
                || frame_diff >= self.config.gate_cone_change_diff
                || alpha_diff >= self.config.gate_cone_change_diff);
        let mut cam_deg = None;
        let mut cam_conf = 0.0;
        let mut cam_method = crate::heading360::ConeMethod::None;
        if cone_may_have_changed && let Some(mm) = minimap_bgr_or_bgra {
            let cone_prior = if self.camera_fuser.is_trusted_fresh(ts) {
                self.camera_fuser.estimate()
            } else {
                None
            };
            let det = extract_camera_view_cone_with_prior(mm, cone_prior);
            if let Some(deg) = det.heading_deg
                && det.confidence > 0.0
            {
                self.cone_raw_heading = Some(deg);
            }
            cam_deg = det.heading_deg;
            cam_conf = det.confidence;
            cam_method = det.method;
        }

        let fused = if !cone_may_have_changed
            && self.camera_heading.is_some()
            && prev_source != FuserSource::Body
        {
            self.camera_fuser.touch(ts);
            self.camera_fuser.estimate()
        } else {
            self.camera_fuser.update(
                if cone_may_have_changed { cam_deg } else { None },
                cam_conf,
                cam_method,
                self.body_heading,
                self.body_conf,
                ts,
            )
        };
        if let Some(cur_sec) = curr_cone_sectors {
            if cone_may_have_changed {
                if cam_deg.is_some() && cam_method.is_trusted() {
                    self.cone_sector_ref = Some(cur_sec);
                    self.cone_static_streak = 0;
                } else if self.camera_heading.is_some()
                    && self.camera_fuser.source() != FuserSource::Body
                {
                    let adj_still = self
                        .cone_sector_prev
                        .as_ref()
                        .is_some_and(|p| inner_cone_sector_top3_diff(&cur_sec, p) < 2.0);
                    if adj_still {
                        self.cone_static_streak += 1;
                        if self.cone_static_streak >= 3 {
                            self.cone_sector_ref = Some(cur_sec);
                            self.cone_static_streak = 0;
                        }
                    } else {
                        self.cone_static_streak = 0;
                    }
                } else {
                    self.cone_static_streak = 0;
                }
            } else {
                self.cone_static_streak = 0;
            }
            self.cone_sector_prev = Some(cur_sec);
        }
        if let Some(f_deg) = fused {
            let changed = self
                .camera_heading
                .is_none_or(|ch| shortest_angle_delta(ch, f_deg).abs() > 0.05);
            if changed || self.camera_fuser.source() != prev_source {
                if self.camera_fuser.source() == FuserSource::Body && prev_source != FuserSource::Body
                {
                    self.camera_smoother.reset();
                }
                self.camera_heading = self.camera_smoother.update(Some(f_deg));
                self.camera_conf = self.camera_fuser.confidence();
                self.camera_method = self.camera_fuser.source();
            }
        }

        if self.minimap_mode == MinimapMode::FollowView {
            if let Some(cam) = self.camera_heading
                && self.camera_conf >= 0.45
                && shortest_angle_delta(0.0, cam).abs() >= self.config.follow_view_unlock_deg
            {
                self.minimap_mode = MinimapMode::LockDirection;
                self.map_rotation_deg = 0.0;
                self.view_heading = self.camera_heading;
            } else {
                self.view_heading = Some(wrap_angle_360(-self.map_rotation_deg));
            }
        } else if self.camera_heading.is_some() && self.camera_conf > 0.0 {
            self.view_heading = self.camera_heading;
        } else if self.body_heading.is_some() && self.body_conf > 0.0 {
            self.view_heading = self.body_heading;
        }

        (self.camera_heading, self.body_heading)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compare_surface_vs_underground(
        &mut self,
        minimap: FrameView<'_>,
        surface_patch: Option<ArrayView2<'_, u8>>,
        underground_patch: Option<ArrayView2<'_, u8>>,
        candidate_floor_id: Option<i32>,
        candidate_floor_name: &str,
        patch_px_per_unit: Option<f64>,
        apply_hysteresis: bool,
    ) -> FloorCompareResult {
        let Ok(mm_gray_raw) = frame_view_to_gray_or_bgr_gray(minimap) else {
            return FloorCompareResult {
                surface_score: 0.0,
                underground_score: 0.0,
                margin: 0.0,
                is_underground: self.fsm.is_underground,
                floor_id: self.fsm.floor_id,
                floor_name: self.fsm.floor_name.clone(),
                streak: self.floor_switch_streak,
                switched: false,
            };
        };
        self.compare_surface_vs_underground_gray(
            mm_gray_raw.view(),
            surface_patch,
            underground_patch,
            candidate_floor_id,
            candidate_floor_name,
            patch_px_per_unit,
            apply_hysteresis,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compare_surface_vs_underground_gray(
        &mut self,
        minimap_gray: ArrayView2<'_, u8>,
        surface_patch: Option<ArrayView2<'_, u8>>,
        underground_patch: Option<ArrayView2<'_, u8>>,
        candidate_floor_id: Option<i32>,
        candidate_floor_name: &str,
        patch_px_per_unit: Option<f64>,
        apply_hysteresis: bool,
    ) -> FloorCompareResult {
        if minimap_gray.is_empty() {
            return FloorCompareResult {
                surface_score: 0.0,
                underground_score: 0.0,
                margin: 0.0,
                is_underground: self.fsm.is_underground,
                floor_id: self.fsm.floor_id,
                floor_name: self.fsm.floor_name.clone(),
                streak: self.floor_switch_streak,
                switched: false,
            };
        }

        let mm_rot_owned;
        let mm_gray = if self.minimap_mode == MinimapMode::FollowView
            && self.map_rotation_deg.abs() > 0.5
        {
            let (mh, mw) = minimap_gray.dim();
            let m_rot = get_rotation_matrix_2d(
                ((mw - 1) as f64 * 0.5, (mh - 1) as f64 * 0.5),
                -self.map_rotation_deg,
                1.0,
            );
            mm_rot_owned = warp_affine_u8(
                minimap_gray,
                &m_rot,
                mw,
                mh,
                Interpolation::Linear,
                false,
                BorderMode::Replicate,
            )
            .unwrap_or_else(|_| minimap_gray.to_owned());
            mm_rot_owned.view()
        } else {
            minimap_gray
        };

        let span = self.span_for_regime(self.zoom_regime);
        let surf_score = self.score_layer_patch(mm_gray, surface_patch, span, patch_px_per_unit);
        let ug_score = self.score_layer_patch(mm_gray, underground_patch, span, patch_px_per_unit);

        let mut switched = false;
        if apply_hysteresis {
            let margin_req = self.config.floor_switch_margin;
            let min_score = self.config.floor_switch_min_score;
            let wins_req = self.config.floor_switch_consecutive_wins;

            if !self.fsm.is_underground {
                if ug_score >= min_score && (ug_score - surf_score) >= margin_req {
                    if candidate_floor_id == self.floor_switch_candidate_id {
                        self.floor_switch_streak += 1;
                    } else {
                        self.floor_switch_candidate_id = candidate_floor_id;
                        self.floor_switch_streak = 1;
                    }
                    if self.floor_switch_streak >= wins_req {
                        self.fsm
                            .set_floor(true, candidate_floor_id, candidate_floor_name);
                        self.floor_switch_streak = 0;
                        self.floor_switch_candidate_id = None;
                        switched = true;
                    }
                } else {
                    self.floor_switch_streak = 0;
                    self.floor_switch_candidate_id = None;
                }
            } else if surf_score >= min_score && (surf_score - ug_score) >= margin_req {
                self.floor_switch_streak += 1;
                if self.floor_switch_streak >= wins_req {
                    self.fsm.set_floor(false, None, "G");
                    self.floor_switch_streak = 0;
                    self.floor_switch_candidate_id = None;
                    switched = true;
                }
            } else {
                self.floor_switch_streak = 0;
            }
        }

        FloorCompareResult {
            surface_score: surf_score,
            underground_score: ug_score,
            margin: ug_score - surf_score,
            is_underground: self.fsm.is_underground,
            floor_id: self.fsm.floor_id,
            floor_name: self.fsm.floor_name.clone(),
            streak: self.floor_switch_streak,
            switched,
        }
    }

    fn score_layer_patch(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        patch: Option<ArrayView2<'_, u8>>,
        span_world: f64,
        patch_px_per_unit: Option<f64>,
    ) -> f64 {
        let Some(p_gray) = patch else {
            return 0.0;
        };
        let (ph, pw) = p_gray.dim();
        if ph.min(pw) < 20 {
            return 0.0;
        }
        let p_owned = p_gray.as_standard_layout().into_owned();
        if std_f64_u8(p_owned.as_slice().unwrap()) < 3.0 {
            return 0.0;
        }

        let (mh, mw) = mm_gray.dim();
        let tpl_sz = if let Some(ppu) = patch_px_per_unit
            && ppu > 0.0
        {
            round_usize_even(span_world * ppu).max(20).min(ph.min(pw))
        } else {
            ph.min(pw).min(mh.min(mw))
        }
        .max(20);

        let Ok(mm_tpl) = resize_u8(mm_gray, tpl_sz, tpl_sz, Interpolation::Area) else {
            return 0.0;
        };
        let mask = self.get_annulus_mask(tpl_sz).clone();
        let Ok(mm_edge) = sobel_magnitude_u8_f32(mm_tpl.view()) else {
            return 0.0;
        };
        let Ok(p_edge) = sobel_magnitude_u8_f32(p_gray) else {
            return 0.0;
        };

        let mut mm_act = Vec::new();
        for y in 0..tpl_sz {
            for x in 0..tpl_sz {
                if mask[[y, x]] > 0 {
                    mm_act.push(mm_edge[[y, x]]);
                }
            }
        }
        if std_f64_f32(&mm_act) < 1e-3 {
            return 0.0;
        }
        if ph == tpl_sz && pw == tpl_sz {
            let mut p_act = Vec::new();
            for y in 0..tpl_sz {
                for x in 0..tpl_sz {
                    if mask[[y, x]] > 0 {
                        p_act.push(p_edge[[y, x]]);
                    }
                }
            }
            if std_f64_f32(&p_act) < 1e-3 {
                return 0.0;
            }
        }

        let Ok(res) = match_template_masked_f32(
            p_edge.view(),
            mm_edge.view(),
            mask.view(),
            TemplateMatchMode::CcoeffNormed,
        ) else {
            return 0.0;
        };
        let Ok((_, max_val, _, _)) = min_max_loc_f32(res.view()) else {
            return 0.0;
        };
        if !max_val.is_finite() {
            return 0.0;
        }
        (max_val as f64).clamp(0.0, 1.0)
    }

    fn load_ug_overlay_cached(
        &mut self,
        map_id: i32,
        floor_id: i32,
        group_id: Option<i32>,
    ) -> UgOverlayLoad {
        let (Some(db), Some(ug)) = (self.multimap_db.as_ref(), self.ug_provider.as_ref()) else {
            return UgOverlayLoad::Missing;
        };
        let Some(rec) = db.get_floor_overlay(map_id, floor_id, group_id) else {
            return UgOverlayLoad::Missing;
        };
        let okey = UgOverlayKey {
            map_id,
            group_id: rec.group_id,
            floor_id: rec.floor_id,
        };
        if let Some(pos) = self.ug_overlay_cache.iter().position(|(k, _)| *k == okey) {
            let entry = self.ug_overlay_cache.remove(pos).unwrap();
            self.ug_overlay_cache.push_back(entry);
            return UgOverlayLoad::Ready(self.ug_overlay_cache.len() - 1);
        }

        let floor_key = format!("{}:{}", rec.group_id, rec.floor_id);
        let bytes = ug
            .get_overlay_bytes(map_id, &floor_key, true)
            .or_else(|| ug.get_overlay_bytes(map_id, &rec.floor_id.to_string(), true));
        let Some(png_bytes) = bytes else {
            return UgOverlayLoad::Pending;
        };
        let Ok((gray, alpha)) = overlay_bytes_to_gray_and_alpha(&png_bytes) else {
            return UgOverlayLoad::Missing;
        };
        let bounds = OverlayBounds::from_floor_overlay_meta(&rec.overlay);
        let candidate = CachedUgOverlay {
            gray,
            alpha,
            bounds,
        };
        if candidate.approx_bytes() > MAX_UG_OVERLAY_CACHE_BYTES {
            return UgOverlayLoad::Missing;
        }
        self.ug_overlay_cache.push_back((okey, candidate));
        self.ug_overlay_load_seq = self.ug_overlay_load_seq.wrapping_add(1);
        while self.ug_overlay_cache.len() > 1
            && (self.ug_overlay_cache.len() > self.max_ug_overlays
                || self
                    .ug_overlay_cache
                    .iter()
                    .map(|(_, ov)| ov.approx_bytes())
                    .fold(0usize, usize::saturating_add)
                    > MAX_UG_OVERLAY_CACHE_BYTES)
        {
            self.ug_overlay_cache.pop_front();
        }
        UgOverlayLoad::Ready(self.ug_overlay_cache.len() - 1)
    }

    fn lower_sibling_floor_ids(&self, map_id: i32, floor_id: i32) -> Vec<(i32, i32)> {
        let Some(db) = self.multimap_db.as_ref() else {
            return Vec::new();
        };
        let Some(meta) = db.map(map_id) else {
            return Vec::new();
        };
        for grp in &meta.point_groups {
            if let Some(idx) = grp.floors.iter().position(|fl| fl.id == floor_id) {
                return grp.floors[idx + 1..]
                    .iter()
                    .rev()
                    .map(|fl| (grp.id, fl.id))
                    .collect();
            }
        }
        Vec::new()
    }

    /// Renders the HoYoLAB floor at `(cx_cell, cy_cell)` composited over dimmed lower
    /// same-group floors (`~0.65x`) and dimmed surface (`~0.38x`), matching the in-game minimap.
    fn extract_ug_composite_patch(
        &mut self,
        map_id: i32,
        floor_id: i32,
        cx_cell: f64,
        cy_cell: f64,
        half_ext: f64,
        ppu: f64,
    ) -> (Option<Array2<u8>>, crate::tile_cache::PatchMeta, bool) {
        let default_meta = crate::tile_cache::PatchMeta {
            origin_wx: cx_cell,
            origin_wy: cy_cell,
            px_per_unit: ppu,
        };
        let top_idx = match self.load_ug_overlay_cached(map_id, floor_id, None) {
            UgOverlayLoad::Ready(idx) => idx,
            UgOverlayLoad::Pending => return (None, default_meta, true),
            UgOverlayLoad::Missing => return (None, default_meta, false),
        };
        let (top_opt, meta) = {
            let ov = &self.ug_overlay_cache[top_idx].1;
            extract_underground_patch_gray_and_alpha(
                ov.gray.view(),
                ov.alpha.view(),
                &ov.bounds,
                cx_cell,
                cy_cell,
                half_ext,
                ppu,
                None,
            )
        };
        let Some((top_g, top_a)) = top_opt else {
            return (None, meta, false);
        };
        let (ph, pw) = top_g.dim();
        let mut comp = vec![0.0_f32; ph * pw];
        if let (Some(surf), _) = self
            .tile_cache
            .extract_local_patch(map_id, cx_cell, cy_cell, half_ext, ppu)
            && surf.dim() == (ph, pw)
        {
            for (dst, &sv) in comp.iter_mut().zip(surf.iter()) {
                *dst = (sv as f32) * 0.38;
            }
        }

        let lower_siblings = self.lower_sibling_floor_ids(map_id, floor_id);
        for (sib_gid, sib_fid) in lower_siblings {
            let UgOverlayLoad::Ready(s_idx) =
                self.load_ug_overlay_cached(map_id, sib_fid, Some(sib_gid))
            else {
                continue;
            };
            let (sib_opt, _) = {
                let ov = &self.ug_overlay_cache[s_idx].1;
                extract_underground_patch_gray_and_alpha(
                    ov.gray.view(),
                    ov.alpha.view(),
                    &ov.bounds,
                    cx_cell,
                    cy_cell,
                    half_ext,
                    ppu,
                    None,
                )
            };
            if let Some((sg, sa)) = sib_opt
                && sg.dim() == (ph, pw)
            {
                for y in 0..ph {
                    let row = y * pw;
                    for x in 0..pw {
                        let a_u8 = sa[[y, x]];
                        if a_u8 >= ALPHA_TRANSPARENT_CUTOFF {
                            let af = (a_u8 as f32) / 255.0;
                            let idx = row + x;
                            comp[idx] = af * ((sg[[y, x]] as f32) * 0.65) + (1.0 - af) * comp[idx];
                        }
                    }
                }
            }
        }

        let mut out = Array2::<u8>::zeros((ph, pw));
        for y in 0..ph {
            let row = y * pw;
            for x in 0..pw {
                let a_u8 = top_a[[y, x]];
                let val = if a_u8 >= ALPHA_TRANSPARENT_CUTOFF {
                    let af = (a_u8 as f32) / 255.0;
                    af * (top_g[[y, x]] as f32) + (1.0 - af) * comp[row + x]
                } else {
                    comp[row + x]
                };
                out[[y, x]] = val.clamp(0.0, 255.0).round() as u8;
            }
        }
        (Some(out), meta, false)
    }

    /// Extracts the pure (non-composited) floor overlay so SIFT/Sobel geometry focuses strictly on
    /// cave tunnels without CLAHE amplifying dimmed surface pixels across transparent margins.
    fn extract_ug_pure_patch(
        &mut self,
        map_id: i32,
        floor_id: i32,
        cx_cell: f64,
        cy_cell: f64,
        half_ext: f64,
        ppu: f64,
    ) -> (Option<Array2<u8>>, crate::tile_cache::PatchMeta, bool) {
        let default_meta = crate::tile_cache::PatchMeta {
            origin_wx: cx_cell,
            origin_wy: cy_cell,
            px_per_unit: ppu,
        };
        match self.load_ug_overlay_cached(map_id, floor_id, None) {
            UgOverlayLoad::Ready(idx) => {
                let ov = &self.ug_overlay_cache[idx].1;
                let (p, m) = extract_underground_patch_gray(
                    ov.gray.view(),
                    &ov.bounds,
                    cx_cell,
                    cy_cell,
                    half_ext,
                    ppu,
                    None,
                );
                (p, m, false)
            }
            UgOverlayLoad::Pending => (None, default_meta, true),
            UgOverlayLoad::Missing => (None, default_meta, false),
        }
    }

    fn get_or_build_ref_cell(
        &mut self,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
        is_underground: bool,
        floor_id: Option<i32>,
        zoom_tier: i32,
    ) -> Option<usize> {
        self.last_ug_cell_pending = false;
        let z_eff = if !is_underground && zoom_tier == 0 {
            0
        } else {
            -1
        };
        let (step_w, ppu, half_ext) = if z_eff == 0 {
            (96.0, 1.0, 176.0)
        } else {
            (128.0, 0.5, 280.0)
        };
        let cx_cell = (anchor_x / step_w).round_ties_even() * step_w;
        let cy_cell = (anchor_y / step_w).round_ties_even() * step_w;
        let fid_key = if is_underground { floor_id } else { None };
        let ckey = RefCellKey {
            map_id,
            is_underground,
            floor_id: fid_key,
            zoom_tier: z_eff,
            cx: cx_cell as i64,
            cy: cy_cell as i64,
        };
        let dl_seq = if is_underground {
            0
        } else {
            self.tile_cache.provider_load_seq()
        };

        if let Some(pos) = self.cell_cache.iter().position(|(k, _)| *k == ckey) {
            if self.cell_cache[pos].1.dl_seq == dl_seq {
                let entry = self.cell_cache.remove(pos).unwrap();
                self.cell_cache.push_back(entry);
                return Some(self.cell_cache.len() - 1);
            }
            self.cell_cache.remove(pos);
        }

        let (patch_opt, meta) = if is_underground {
            let fid = floor_id?;
            let (p, m, pending) =
                self.extract_ug_pure_patch(map_id, fid, cx_cell, cy_cell, half_ext, ppu);
            self.last_ug_cell_pending = pending;
            (p, m)
        } else {
            self.tile_cache
                .extract_local_patch(map_id, cx_cell, cy_cell, half_ext, ppu)
        };
        let patch = patch_opt?;
        if std_f64_u8(patch.as_slice().unwrap()) < 4.0 {
            return None;
        }
        let eq = clahe_u8(patch.view(), 2.0, (8, 8)).ok()?;
        let (kp, des) = self.sift_ref.detect_and_compute(eq.view(), None).ok()?;
        let sobel = sobel_magnitude_u8_f32(patch.view()).ok()?;
        let rec = RefCellRecord {
            sobel,
            sobel_half: None,
            kp,
            des,
            ox: meta.origin_wx,
            oy: meta.origin_wy,
            ppu: meta.px_per_unit,
            dl_seq,
        };
        self.cell_cache.push_back((ckey, rec));
        while self.cell_cache.len() > self.max_cells {
            self.cell_cache.pop_front();
        }
        Some(self.cell_cache.len() - 1)
    }

    fn extract_mm_sift(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        mm_bgr: Option<ArrayView3<'_, u8>>,
        sz: usize,
    ) -> (Vec<KeyPoint>, Vec<[f32; 128]>, usize) {
        let (h, w) = mm_gray.dim();
        let use_sz = sz.min(h.min(w));
        if use_sz < 16 {
            return (Vec::new(), Vec::new(), use_sz);
        }
        let sq_g = if h == use_sz && w == use_sz {
            mm_gray.to_owned()
        } else {
            let Ok(r) = resize_u8(mm_gray, use_sz, use_sz, Interpolation::Area) else {
                return (Vec::new(), Vec::new(), use_sz);
            };
            r
        };
        let mut mask = self.get_annulus_mask(use_sz).clone();
        if let Some(bgr_view) = mm_bgr {
            let (bh, bw, bc) = bgr_view.dim();
            if bc >= 3 {
                let bgr3 = bgr_view.slice(s![.., .., 0..3]);
                if let Ok(sq_bgr) = if bh == use_sz && bw == use_sz {
                    Ok(bgr3.to_owned())
                } else {
                    resize_u8_hwc(bgr3, use_sz, use_sz, Interpolation::Area)
                } && let Ok(hsv) = bgr_to_hsv(sq_bgr.view())
                {
                    let mut active_px = 0usize;
                    let mut white_in_mask = 0usize;
                    let mut flags = vec![false; use_sz * use_sz];
                    for y in 0..use_sz {
                        for x in 0..use_sz {
                            if mask[[y, x]] > 0 {
                                active_px += 1;
                                if sq_g[[y, x]] >= 238 && hsv[[y, x, 1]] <= 38 {
                                    white_in_mask += 1;
                                    flags[y * use_sz + x] = true;
                                }
                            }
                        }
                    }
                    if active_px > 0
                        && (active_px - white_in_mask) as f64 >= 0.4 * active_px as f64
                    {
                        for y in 0..use_sz {
                            for x in 0..use_sz {
                                if flags[y * use_sz + x] {
                                    mask[[y, x]] = 0;
                                }
                            }
                        }
                    }
                }
            }
        }
        let Ok(eq) = clahe_u8(sq_g.view(), 2.0, (8, 8)) else {
            return (Vec::new(), Vec::new(), use_sz);
        };
        match self.sift_mm.detect_and_compute(eq.view(), Some(mask.view())) {
            Ok((kp, des)) => (kp, des, use_sz),
            Err(_) => (Vec::new(), Vec::new(), use_sz),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn match_sift_feats(
        &self,
        kp_m: &[KeyPoint],
        des_m: &[[f32; 128]],
        sz: usize,
        cell_idx: usize,
        anchor_x: f64,
        anchor_y: f64,
        max_dist_w: f64,
    ) -> Option<(f64, f64, usize, f64, f64)> {
        let cell = &self.cell_cache[cell_idx].1;
        let min_inl = self.config.sift_min_inliers;
        if cell.kp.len() < 10 || cell.des.is_empty() || kp_m.len() < min_inl || des_m.is_empty() {
            return None;
        }
        let pairs = bf_knn_match_l2(des_m, &cell.des, 2);
        let good = lowe_ratio_filter(&pairs, 0.78);
        if good.len() < min_inl {
            return None;
        }
        let pts_m: Vec<[f32; 2]> = good
            .iter()
            .map(|m| [kp_m[m.query_idx].x, kp_m[m.query_idx].y])
            .collect();
        let pts_r: Vec<[f32; 2]> = good
            .iter()
            .map(|m| [cell.kp[m.train_idx].x, cell.kp[m.train_idx].y])
            .collect();
        let (m, inl) = estimate_affine_partial_2d_ransac(&pts_m, &pts_r, 3.5, 1200, 0.99)?;
        let ninl: usize = inl.iter().map(|&v| if v > 0 { 1 } else { 0 }).sum();
        if ninl < min_inl {
            return None;
        }
        let sc = m[0].hypot(m[3]);
        let theta_mm_to_ref = m[3].atan2(m[0]).to_degrees();
        let theta_map_deg = ((-theta_mm_to_ref) + 180.0).rem_euclid(360.0) - 180.0;
        let span_w = (sz as f64 * sc) / cell.ppu;
        if !(95.0..=430.0).contains(&span_w) {
            return None;
        }
        let c = (sz - 1) as f64 * 0.5;
        let rx = m[0] * c + m[1] * c + m[2];
        let ry = m[3] * c + m[4] * c + m[5];
        let wx_crop = cell.ox + (rx + 0.5) / cell.ppu;
        let wy_crop = cell.oy + (ry + 0.5) / cell.ppu;
        let (wx, wy) = self.apply_pivot_offset(wx_crop, wy_crop, span_w, theta_map_deg);
        if (wx - anchor_x).hypot(wy - anchor_y) > max_dist_w {
            return None;
        }
        Some((wx, wy, ninl, span_w, theta_map_deg))
    }

    /// Runs a single Sobel template-match stage and returns `(wx, wy, corr)`.
    #[allow(clippy::too_many_arguments)]
    fn run_sobel_stage(
        &mut self,
        mm_work: ArrayView2<'_, u8>,
        cell_idx: usize,
        use_half: bool,
        anchor_x: f64,
        anchor_y: f64,
        span_world: f64,
        search_rad_w: f64,
        eff_cone: Option<f64>,
        clean_src: Option<(ArrayView3<'_, u8>, f64, bool)>,
        cone_mode: SobelConeMask,
    ) -> Option<(f64, f64, f64)> {
        self.run_sobel_stage_detail(
            mm_work,
            cell_idx,
            use_half,
            anchor_x,
            anchor_y,
            span_world,
            search_rad_w,
            eff_cone,
            clean_src,
            cone_mode,
        )
        .map(|(wx, wy, corr, _)| (wx, wy, corr))
    }

    /// Runs a single Sobel template-match stage and returns `(wx, wy, corr, peak_margin)`
    /// where `peak_margin` is the primary peak minus the strongest secondary peak outside 12w.
    #[allow(clippy::too_many_arguments)]
    fn run_sobel_stage_detail(
        &mut self,
        mm_work: ArrayView2<'_, u8>,
        cell_idx: usize,
        use_half: bool,
        anchor_x: f64,
        anchor_y: f64,
        span_world: f64,
        search_rad_w: f64,
        eff_cone: Option<f64>,
        clean_src: Option<(ArrayView3<'_, u8>, f64, bool)>,
        cone_mode: SobelConeMask,
    ) -> Option<(f64, f64, f64, f64)> {
        let (cell_ox, cell_oy, eff_ppu, tpl_sz, x0, y0, roi_edge) = {
            let cell = &mut self.cell_cache[cell_idx].1;
            let ppu = cell.ppu;
            let (full_h, full_w) = cell.sobel.dim();
            let (s_ref_view, e_ppu) = if use_half {
                if cell.sobel_half.is_none() {
                    let hw = (full_w / 2).max(16);
                    let hh = (full_h / 2).max(16);
                    cell.sobel_half =
                        resize_f32(cell.sobel.view(), hw, hh, Interpolation::Area).ok();
                }
                let sh = cell.sobel_half.as_ref()?;
                let ep = ppu * (sh.dim().1 as f64 / full_w as f64);
                (sh.view(), ep)
            } else {
                (cell.sobel.view(), ppu)
            };

            let tpl_sz = round_usize_even(span_world * e_ppu).max(24);
            let ax_px = (anchor_x - cell.ox) * e_ppu;
            let ay_px = (anchor_y - cell.oy) * e_ppu;
            let half_need = round_usize_even(0.5 * tpl_sz as f64 + search_rad_w * e_ppu) + 2;
            let (s_h, s_w) = s_ref_view.dim();
            let x0 = ((ax_px - half_need as f64).floor() as isize).max(0) as usize;
            let y0 = ((ay_px - half_need as f64).floor() as isize).max(0) as usize;
            let x1 = s_w.min(((ax_px + half_need as f64).ceil() as isize).max(0) as usize);
            let y1 = s_h.min(((ay_px + half_need as f64).ceil() as isize).max(0) as usize);
            if x1.saturating_sub(x0) <= tpl_sz + 2 || y1.saturating_sub(y0) <= tpl_sz + 2 {
                return None;
            }
            let roi_owned = s_ref_view.slice(s![y0..y1, x0..x1]).to_owned();
            (cell.ox, cell.oy, e_ppu, tpl_sz, x0, y0, roi_owned)
        };

        let tpl_mm = if mm_work.dim() == (tpl_sz, tpl_sz) {
            mm_work.to_owned()
        } else {
            resize_u8(mm_work, tpl_sz, tpl_sz, Interpolation::Area).ok()?
        };
        let tpl_edge = sobel_magnitude_u8_f32(tpl_mm.view()).ok()?;

        let mut mask = match cone_mode {
            SobelConeMask::FullSector50 => self.get_cone_masked_annulus(tpl_sz, eff_cone, 50.0),
            SobelConeMask::BoundaryRaysOnly => {
                self.get_cone_rays_masked_annulus(tpl_sz, eff_cone, 37.0, 51.0)
            }
        };
        if let Some((bgr, pre_rot, is_ug)) = clean_src
            && let Some(clean_m) = Self::prepare_minimap_clean_mask(
                Some(bgr),
                tpl_sz,
                pre_rot,
                false,
                is_ug,
                !is_ug,
            )
        {
            let pre_cnt = mask.iter().filter(|&&v| v > 0).count();
            let surv_cnt = mask
                .iter()
                .zip(clean_m.iter())
                .filter(|&(&m, &c)| m > 0 && c > 0)
                .count();
            let min_surv_frac = if is_ug { 0.55 } else { 0.70 };
            if pre_cnt > 0 && (surv_cnt as f64) >= (pre_cnt as f64 * min_surv_frac) {
                for (m, &c) in mask.iter_mut().zip(clean_m.iter()) {
                    if c == 0 {
                        *m = 0;
                    }
                }
            }
        }
        let mut base_cnt = 0usize;
        let mut non_bright_cnt = 0usize;
        for y in 0..tpl_sz {
            for x in 0..tpl_sz {
                if mask[[y, x]] > 0 {
                    base_cnt += 1;
                    if tpl_mm[[y, x]] < 236 {
                        non_bright_cnt += 1;
                    }
                }
            }
        }
        if non_bright_cnt >= (0.55 * base_cnt.max(1) as f64) as usize {
            for y in 0..tpl_sz {
                for x in 0..tpl_sz {
                    if tpl_mm[[y, x]] >= 236 {
                        mask[[y, x]] = 0;
                    }
                }
            }
        }

        let mut act_vals = Vec::with_capacity(tpl_sz * tpl_sz);
        for y in 0..tpl_sz {
            for x in 0..tpl_sz {
                if mask[[y, x]] > 0 {
                    act_vals.push(tpl_edge[[y, x]]);
                }
            }
        }
        let acnt = act_vals.len();
        if acnt < 16 || std_f64_f32(&act_vals) < 1.0 {
            return None;
        }
        let mean_e = (act_vals.iter().map(|&v| v as f64).sum::<f64>() / acnt as f64) as f32;
        let mut tpl_zm = Array2::<f32>::zeros((tpl_sz, tpl_sz));
        for y in 0..tpl_sz {
            for x in 0..tpl_sz {
                if mask[[y, x]] > 0 {
                    tpl_zm[[y, x]] = tpl_edge[[y, x]] - mean_e;
                }
            }
        }

        let res =
            match_template_f32(roi_edge.view(), tpl_zm.view(), TemplateMatchMode::CcoeffNormed)
                .ok()?;
        let (_, raw_mv_f32, _, (mx, my)) = min_max_loc_f32(res.view()).ok()?;
        let raw_mv = raw_mv_f32 as f64;
        if !raw_mv.is_finite() {
            return None;
        }
        let scale_c = (acnt as f64 / (tpl_sz * tpl_sz) as f64).sqrt();
        let corr = (raw_mv / scale_c.max(0.25)).min(1.0);
        let (rh, rw) = res.dim();
        let r_excl = (12.0 * eff_ppu).round().max(3.0);
        let r_excl_sq = r_excl * r_excl;
        let mut max_other = f64::NEG_INFINITY;
        for y in 0..rh {
            let dy = y as f64 - my as f64;
            for x in 0..rw {
                let dx = x as f64 - mx as f64;
                if dx * dx + dy * dy >= r_excl_sq {
                    let v = res[[y, x]] as f64;
                    if v.is_finite() && v > max_other {
                        max_other = v;
                    }
                }
            }
        }
        let second_corr = if max_other.is_finite() {
            (max_other / scale_c.max(0.25)).min(1.0)
        } else {
            corr
        };
        let peak_margin = (corr - second_corr).max(0.0);

        let sub_x = if mx > 0 && mx + 1 < rw {
            Self::parabolic_peak_offset(
                res[[my, mx - 1]] as f64,
                raw_mv,
                res[[my, mx + 1]] as f64,
            )
        } else {
            0.0
        };
        let sub_y = if my > 0 && my + 1 < rh {
            Self::parabolic_peak_offset(
                res[[my - 1, mx]] as f64,
                raw_mv,
                res[[my + 1, mx]] as f64,
            )
        } else {
            0.0
        };

        let wx = cell_ox + (x0 as f64 + mx as f64 + sub_x + 0.5 * tpl_sz as f64) / eff_ppu;
        let wy = cell_oy + (y0 as f64 + my as f64 + sub_y + 0.5 * tpl_sz as f64) / eff_ppu;
        Some((wx, wy, corr, peak_margin))
    }

    fn pre_rotate_minimap_cw(mm_gray: ArrayView2<'_, u8>, pre_rotate_cw_deg: f64) -> Option<Array2<u8>> {
        let (mh, mw) = mm_gray.dim();
        let m_rot = get_rotation_matrix_2d(
            ((mw - 1) as f64 * 0.5, (mh - 1) as f64 * 0.5),
            -pre_rotate_cw_deg,
            1.0,
        );
        warp_affine_u8(
            mm_gray,
            &m_rot,
            mw,
            mh,
            Interpolation::Linear,
            false,
            BorderMode::Replicate,
        )
        .ok()
    }

    #[allow(clippy::too_many_arguments)]
    fn match_sobel_two_stage(
        &mut self,
        mm_work: ArrayView2<'_, u8>,
        cell_idx: usize,
        use_half: bool,
        anchor_x: f64,
        anchor_y: f64,
        span_world: f64,
        search_rad_w: f64,
        eff_cone: Option<f64>,
        clean_src: Option<(ArrayView3<'_, u8>, f64, bool)>,
        cone_mode: SobelConeMask,
    ) -> Option<(f64, f64, f64)> {
        let ppu = self.cell_cache[cell_idx].1.ppu;
        let (mut best_wx, mut best_wy, mut best_corr) = self.run_sobel_stage(
            mm_work,
            cell_idx,
            use_half,
            anchor_x,
            anchor_y,
            span_world,
            search_rad_w,
            eff_cone,
            clean_src,
            cone_mode,
        )?;

        // Stage 2: Coarse-to-fine refinement directly on native `cell.sobel` (0.50 ppu in open
        // world, already cached in RAM) inside a tight +-5 px window around the coarse peak.
        if use_half && self.config.enable_coarse_to_fine_sobel && best_corr >= 0.22 {
            let fine_rad_w = 5.0 / ppu.max(0.1);
            if let Some((fwx, fwy, fcorr)) = self.run_sobel_stage(
                mm_work,
                cell_idx,
                false,
                best_wx,
                best_wy,
                span_world,
                fine_rad_w,
                eff_cone,
                clean_src,
                cone_mode,
            ) && (fwx - best_wx).hypot(fwy - best_wy) <= (6.0 / ppu.max(0.1))
                && fcorr >= best_corr * 0.75
            {
                best_wx = fwx;
                best_wy = fwy;
                best_corr = fcorr;
            }
        }
        Some((best_wx, best_wy, best_corr))
    }

    #[allow(clippy::too_many_arguments)]
    fn match_sobel_fast_clean(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        mm_bgr: Option<ArrayView3<'_, u8>>,
        is_ug: bool,
        cell_idx: usize,
        anchor_x: f64,
        anchor_y: f64,
        span_world: f64,
        search_rad_w: f64,
        pre_rotate_cw_deg: f64,
        exclude_cone_cw_deg: Option<f64>,
    ) -> Option<(f64, f64, f64)> {
        let ppu = self.cell_cache[cell_idx].1.ppu;
        let tpl_sz_native = round_usize_even(span_world * ppu).max(24);
        let use_half = tpl_sz_native > 96;

        let mm_rot_owned;
        let mm_work = if pre_rotate_cw_deg.abs() > 0.25 {
            mm_rot_owned = Self::pre_rotate_minimap_cw(mm_gray, pre_rotate_cw_deg)?;
            mm_rot_owned.view()
        } else {
            mm_gray
        };

        let eff_cone = exclude_cone_cw_deg.map(|c| wrap_angle_360(c + pre_rotate_cw_deg));
        let clean_src = mm_bgr.map(|b| (b, pre_rotate_cw_deg, is_ug));
        let mut best = self.match_sobel_two_stage(
            mm_work,
            cell_idx,
            use_half,
            anchor_x,
            anchor_y,
            span_world,
            search_rad_w,
            eff_cone,
            clean_src,
            SobelConeMask::FullSector50,
        );
        if !is_ug
            && exclude_cone_cw_deg.is_some()
            && best.is_none_or(|(_, _, c)| c < 0.58)
            && let Some(rays) = self.match_sobel_two_stage(
                mm_work,
                cell_idx,
                use_half,
                anchor_x,
                anchor_y,
                span_world,
                search_rad_w,
                eff_cone,
                clean_src,
                SobelConeMask::BoundaryRaysOnly,
            )
        {
            let prefer_rays = best.is_none_or(|(bx, by, bc)| {
                rays.2 > bc
                    || ((bx - anchor_x).hypot(by - anchor_y) > 15.0
                        && (rays.0 - anchor_x).hypot(rays.1 - anchor_y) <= 15.0
                        && rays.2 >= bc - 0.03
                        && rays.2 >= self.config.sobel_min_corr)
            });
            if prefer_rays {
                best = Some(rays);
            } else if let Some((bx, by, bc)) = best
                && bc - rays.2 >= 0.12
            {
                // FullSector50 only scored high by hiding contradicting terrain inside the cone
                // (e.g. wrong 180w city span on sparse 360w open world): dampen its score.
                best = Some((bx, by, bc.min(rays.2 + 0.08)));
            }
        }
        let (best_wx, best_wy, best_corr) = best?;

        let (wx, wy) =
            self.apply_pivot_offset(best_wx, best_wy, span_world, -pre_rotate_cw_deg);
        Some((wx, wy, best_corr))
    }

    /// Evaluates full-resolution (`use_half = false`) surface Sobel correlation and peak sharpness
    /// across the Step 5D search window so sparse contrast-inverted regions (e.g. Map 36 sky
    /// islands) can verify a sharp single peak without lowering the global `0.58` bar.
    #[allow(clippy::too_many_arguments)]
    fn verify_surface_sobel_resume_peak(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        mm_bgr: Option<ArrayView3<'_, u8>>,
        cell_idx: usize,
        anchor_x: f64,
        anchor_y: f64,
        span_world: f64,
        search_rad_w: f64,
        pre_rotate_cw_deg: f64,
        exclude_cone_cw_deg: Option<f64>,
    ) -> Option<(f64, f64, f64, f64)> {
        let mm_rot_owned;
        let mm_work = if pre_rotate_cw_deg.abs() > 0.25 {
            mm_rot_owned = Self::pre_rotate_minimap_cw(mm_gray, pre_rotate_cw_deg)?;
            mm_rot_owned.view()
        } else {
            mm_gray
        };
        let eff_cone = exclude_cone_cw_deg.map(|c| wrap_angle_360(c + pre_rotate_cw_deg));
        let clean_src = mm_bgr.map(|b| (b, pre_rotate_cw_deg, false));
        let mut best = self.run_sobel_stage_detail(
            mm_work,
            cell_idx,
            false,
            anchor_x,
            anchor_y,
            span_world,
            search_rad_w,
            eff_cone,
            clean_src,
            SobelConeMask::FullSector50,
        );
        if exclude_cone_cw_deg.is_some()
            && best.is_none_or(|(_, _, c, _)| c < 0.58)
            && let Some(rays) = self.run_sobel_stage_detail(
                mm_work,
                cell_idx,
                false,
                anchor_x,
                anchor_y,
                span_world,
                search_rad_w,
                eff_cone,
                clean_src,
                SobelConeMask::BoundaryRaysOnly,
            )
        {
            if best.is_none_or(|(_, _, bc, _)| rays.2 > bc) {
                best = Some(rays);
            } else if let Some((bx, by, bc, bm)) = best
                && bc - rays.2 >= 0.12
            {
                best = Some((bx, by, bc.min(rays.2 + 0.08), bm));
            }
        }
        let (raw_wx, raw_wy, corr, peak_margin) = best?;
        let (wx, wy) = self.apply_pivot_offset(raw_wx, raw_wy, span_world, -pre_rotate_cw_deg);
        Some((wx, wy, corr, peak_margin))
    }

    fn apply_rotation_mode(&mut self, theta_map_deg: f64, ninl: usize) {
        if theta_map_deg.abs() <= self.config.follow_view_min_map_rot_deg.max(10.0) {
            self.minimap_mode = MinimapMode::LockDirection;
            self.map_rotation_deg = 0.0;
            self.view_heading = self.camera_heading.or(self.body_heading);
        } else if ninl >= self.config.follow_view_min_inliers.max(8) {
            self.minimap_mode = MinimapMode::FollowView;
            self.map_rotation_deg = theta_map_deg;
            self.view_heading = Some(wrap_angle_360(-theta_map_deg));
        }
    }

    fn update_zoom_from_span(&mut self, span_w: f64) {
        if !self.span_confirmed {
            self.confirmed_span_world = span_w;
            self.span_confirmed = true;
        } else {
            self.confirmed_span_world = 0.65 * self.confirmed_span_world + 0.35 * span_w;
        }
        let want_regime = if span_w < 230.0 {
            ZoomRegime::City
        } else {
            ZoomRegime::OpenWorld
        };
        if want_regime != self.zoom_regime {
            self.zoom_alt_streak += 1;
            if self.zoom_alt_streak >= self.config.zoom_switch_consecutive_wins {
                self.zoom_regime = want_regime;
                self.zoom_alt_streak = 0;
            }
        } else {
            self.zoom_alt_streak = 0;
        }
    }

    fn masked_zncc_and_l1_u8(
        a: ArrayView2<'_, u8>,
        b: ArrayView2<'_, u8>,
        mask: &[bool],
    ) -> Option<(f64, f64, usize)> {
        let (h, w) = a.dim();
        if b.dim() != (h, w) || mask.len() != h * w {
            return None;
        }
        let mut cnt = 0usize;
        let mut sum_a = 0.0_f64;
        let mut sum_b = 0.0_f64;
        let mut sum_l1 = 0.0_f64;
        for (idx, (&va, &vb)) in a.iter().zip(b.iter()).enumerate() {
            if mask[idx] {
                let fa = va as f64;
                let fb = vb as f64;
                sum_a += fa;
                sum_b += fb;
                sum_l1 += (fa - fb).abs();
                cnt += 1;
            }
        }
        if cnt < 25 {
            return None;
        }
        let n = cnt as f64;
        let ma = sum_a / n;
        let mb = sum_b / n;
        let mut num = 0.0_f64;
        let mut da2 = 0.0_f64;
        let mut db2 = 0.0_f64;
        for (idx, (&va, &vb)) in a.iter().zip(b.iter()).enumerate() {
            if mask[idx] {
                let xa = va as f64 - ma;
                let xb = vb as f64 - mb;
                num += xa * xb;
                da2 += xa * xa;
                db2 += xb * xb;
            }
        }
        let denom = (da2 * db2).sqrt();
        let zncc = if denom > 1e-6 {
            (num / denom).clamp(-1.0, 1.0)
        } else {
            0.0
        };
        Some((zncc, sum_l1 / n, cnt))
    }

    fn is_within_map_m_grace(&self, wx: f64, wy: f64, ts: f64) -> bool {
        self.map_m_floor_grace_until_ts.is_some_and(|u| ts <= u)
            && self
                .map_m_anchor_xy
                .is_some_and(|(ax, ay)| (wx - ax).hypot(wy - ay) < 25.0)
    }

    fn maybe_auto_unlock_manual_floor(&mut self, map_id: i32, wx: f64, wy: f64) -> bool {
        let Some(ref lk) = self.manual_floor_lock else {
            return false;
        };
        if lk.map_id != map_id {
            self.manual_floor_lock = None;
            return false;
        }
        if lk.is_underground
            && let Some(fid) = lk.floor_id
            && let Some(db) = self.multimap_db.as_ref()
            && let Some(rec) = db.get_floor_overlay(map_id, fid, None)
        {
            let pad = 200.0;
            let inside = (rec.lx - pad) <= wx
                && wx <= (rec.rx + pad)
                && (rec.ly - pad) <= wy
                && wy <= (rec.ry + pad);
            if !inside {
                self.manual_floor_lock = None;
                return false;
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_ug_composite_zncc(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        map_id: i32,
        floor_id: i32,
        wx: f64,
        wy: f64,
        span_w: f64,
        theta_map_deg: f64,
    ) -> Option<f64> {
        if !span_w.is_finite() || span_w < 60.0 || mm_gray.is_empty() {
            return None;
        }
        let ppu = 0.5_f64;
        let tpl_sz = round_usize_even(span_w * ppu).clamp(48, 220);
        let half_ext = (tpl_sz as f64) / (2.0 * ppu);
        let mm_rot_owned;
        let mm_work = if theta_map_deg.abs() > 0.5 {
            let (mh, mw) = mm_gray.dim();
            let m_rot = get_rotation_matrix_2d(
                ((mw - 1) as f64 * 0.5, (mh - 1) as f64 * 0.5),
                -theta_map_deg,
                1.0,
            );
            mm_rot_owned = warp_affine_u8(
                mm_gray,
                &m_rot,
                mw,
                mh,
                Interpolation::Linear,
                false,
                BorderMode::Replicate,
            )
            .ok()?;
            mm_rot_owned.view()
        } else {
            mm_gray
        };
        let mm_t = resize_u8(mm_work, tpl_sz, tpl_sz, Interpolation::Area).ok()?;
        let (Some(comp), _, false) =
            self.extract_ug_composite_patch(map_id, floor_id, wx, wy, half_ext, ppu)
        else {
            return None;
        };
        if comp.dim() != (tpl_sz, tpl_sz) {
            return None;
        }
        let c = (tpl_sz.saturating_sub(1)) as f64 * 0.5;
        let r_max = tpl_sz as f64 * 0.5;
        let mut ann = vec![false; tpl_sz * tpl_sz];
        for y in 0..tpl_sz {
            let dy = y as f64 - c;
            for x in 0..tpl_sz {
                let dx = x as f64 - c;
                let rr = dx.hypot(dy) / r_max;
                if (0.16..=0.88).contains(&rr) {
                    ann[y * tpl_sz + x] = true;
                }
            }
        }
        Self::masked_zncc_and_l1_u8(mm_t.view(), comp.view(), &ann).map(|(z, _, _)| z)
    }

    fn alpha_passes_center_hit(fa: ArrayView2<'_, u8>, ppu: f64) -> bool {
        let (h, w) = fa.dim();
        if h == 0 || w == 0 {
            return false;
        }
        let cy = h / 2;
        let cx = w / 2;
        if fa[[cy, cx]] >= 128 {
            return true;
        }
        let r = (4.0 * (ppu / 0.5)).round().clamp(2.0, 12.0) as isize;
        let y0 = (cy as isize - r).max(0) as usize;
        let y1 = (cy as isize + r + 1).min(h as isize) as usize;
        let x0 = (cx as isize - r).max(0) as usize;
        let x1 = (cx as isize + r + 1).min(w as isize) as usize;
        let mut opaque = 0usize;
        let mut total = 0usize;
        for y in y0..y1 {
            for x in x0..x1 {
                total += 1;
                if fa[[y, x]] >= 128 {
                    opaque += 1;
                }
            }
        }
        total > 0 && opaque * 4 >= total
    }

    fn build_floor_annulus_masks(
        &mut self,
        tpl_sz: usize,
        cone_excl: Option<f64>,
        icon_bgr: Option<(ArrayView3<'_, u8>, f64)>,
    ) -> (Vec<bool>, Vec<bool>) {
        let c = (tpl_sz.saturating_sub(1)) as f64 * 0.5;
        let r_max = tpl_sz as f64 * 0.5;
        let mut base_ann = vec![false; tpl_sz * tpl_sz];
        for y in 0..tpl_sz {
            let dy = y as f64 - c;
            for x in 0..tpl_sz {
                let dx = x as f64 - c;
                let rr = dx.hypot(dy) / r_max;
                if (0.16..=0.88).contains(&rr) {
                    base_ann[y * tpl_sz + x] = true;
                }
            }
        }
        if let Some((bgr, rot_deg)) = icon_bgr
            && let Some(icon_m) =
                Self::prepare_minimap_clean_mask(Some(bgr), tpl_sz, rot_deg, false, false, false)
        {
            let pre_cnt = base_ann.iter().filter(|&&b| b).count();
            let surv_cnt = base_ann
                .iter()
                .zip(icon_m.iter())
                .filter(|&(&b, &m)| b && m > 0)
                .count();
            if pre_cnt > 0 && (surv_cnt as f64) >= (pre_cnt as f64 * 0.65) {
                for (b, &m) in base_ann.iter_mut().zip(icon_m.iter()) {
                    if m == 0 {
                        *b = false;
                    }
                }
            }
        }
        let cone_mask_u8 = if self.minimap_mode == MinimapMode::LockDirection {
            cone_excl.map(|ang| self.get_cone_masked_annulus(tpl_sz, Some(ang), 38.0))
        } else {
            None
        };
        let cone_ann: Vec<bool> = match cone_mask_u8 {
            Some(ref cm) => base_ann
                .iter()
                .zip(cm.iter())
                .map(|(&b, &m)| b && m > 0)
                .collect(),
            None => base_ann.clone(),
        };
        (base_ann, cone_ann)
    }

    fn score_surface_patch(
        mm_t: ArrayView2<'_, u8>,
        surf: ArrayView2<'_, u8>,
        mask_full: &[bool],
    ) -> Option<(f64, f64)> {
        Self::masked_zncc_and_l1_u8(mm_t, surf, mask_full)
            .map(|(sf_z, sf_l1, _)| (sf_z, sf_z - 0.80 * (sf_l1 / 100.0)))
    }

    #[allow(clippy::too_many_arguments)]
    fn score_ug_floor_composite(
        &mut self,
        mm_t: ArrayView2<'_, u8>,
        has_surf: bool,
        surf: ArrayView2<'_, u8>,
        base_ann: &[bool],
        cone_ann: &[bool],
        cone_excl: Option<f64>,
        map_id: i32,
        floor_id: i32,
        group_id: Option<i32>,
        floor_name: String,
        wx: f64,
        wy: f64,
        half_ext: f64,
        ppu: f64,
        prewarped: &BTreeMap<i32, (Array2<u8>, Array2<u8>)>,
        allow_chasm_annulus: bool,
    ) -> FloorScoreOutcome {
        let tpl_sz = mm_t.dim().0;
        let owned_fg_fa;
        let (fg, fa): (&Array2<u8>, &Array2<u8>) = if let Some(pair) = prewarped.get(&floor_id) {
            (&pair.0, &pair.1)
        } else {
            let UgOverlayLoad::Ready(ov_idx) =
                self.load_ug_overlay_cached(map_id, floor_id, group_id)
            else {
                return FloorScoreOutcome::Unavailable;
            };
            let warped = {
                let ov = &self.ug_overlay_cache[ov_idx].1;
                extract_underground_patch_gray_and_alpha(
                    ov.gray.view(),
                    ov.alpha.view(),
                    &ov.bounds,
                    wx,
                    wy,
                    half_ext,
                    ppu,
                    None,
                )
                .0
            };
            let Some((fg_w, fa_w)) = warped else {
                return FloorScoreOutcome::Unavailable;
            };
            if fg_w.dim() != (tpl_sz, tpl_sz) || fa_w.dim() != (tpl_sz, tpl_sz) {
                return FloorScoreOutcome::Unavailable;
            }
            owned_fg_fa = (fg_w, fa_w);
            (&owned_fg_fa.0, &owned_fg_fa.1)
        };

        let center_hit = Self::alpha_passes_center_hit(fa.view(), ppu);
        if !center_hit && !allow_chasm_annulus {
            return FloorScoreOutcome::RejectedGeometry;
        }

        let mut base_in = vec![false; tpl_sz * tpl_sz];
        let mut cone_in = vec![false; tpl_sz * tpl_sz];
        let mut base_cnt = 0usize;
        let mut base_ann_cnt = 0usize;
        let mut cone_cnt = 0usize;
        for (idx, &a_val) in fa.iter().enumerate() {
            if base_ann[idx] {
                base_ann_cnt += 1;
            }
            if a_val >= 128 {
                if base_ann[idx] {
                    base_in[idx] = true;
                    base_cnt += 1;
                }
                if cone_ann[idx] {
                    cone_in[idx] = true;
                    cone_cnt += 1;
                }
            }
        }
        if base_cnt < 40 || (!center_hit && base_cnt * 5 < base_ann_cnt) {
            return FloorScoreOutcome::RejectedGeometry;
        }
        let use_cone_for_in = cone_cnt >= 40 && cone_cnt * 2 >= base_cnt;
        let mask_in = if use_cone_for_in { &cone_in } else { &base_in };
        let mask_full = if use_cone_for_in { cone_ann } else { base_ann };

        let mut comp = vec![0.0_f32; tpl_sz * tpl_sz];
        if has_surf {
            for (dst, &sv) in comp.iter_mut().zip(surf.iter()) {
                *dst = (sv as f32) * 0.38;
            }
        }
        let lower_siblings = self.lower_sibling_floor_ids(map_id, floor_id);
        for (sib_gid, sib_fid) in lower_siblings {
            let sib_owned;
            let sib_ref = if let Some(pair) = prewarped.get(&sib_fid) {
                Some(pair)
            } else if let UgOverlayLoad::Ready(s_idx) =
                self.load_ug_overlay_cached(map_id, sib_fid, Some(sib_gid))
            {
                let ov = &self.ug_overlay_cache[s_idx].1;
                sib_owned = extract_underground_patch_gray_and_alpha(
                    ov.gray.view(),
                    ov.alpha.view(),
                    &ov.bounds,
                    wx,
                    wy,
                    half_ext,
                    ppu,
                    None,
                )
                .0;
                sib_owned.as_ref()
            } else {
                None
            };
            if let Some((sg, sa)) = sib_ref
                && sg.dim() == (tpl_sz, tpl_sz)
            {
                for y in 0..tpl_sz {
                    let row = y * tpl_sz;
                    for x in 0..tpl_sz {
                        let a_u8 = sa[[y, x]];
                        if a_u8 >= ALPHA_TRANSPARENT_CUTOFF {
                            let af = (a_u8 as f32) / 255.0;
                            let idx = row + x;
                            comp[idx] =
                                af * ((sg[[y, x]] as f32) * 0.65) + (1.0 - af) * comp[idx];
                        }
                    }
                }
            }
        }
        let mut comp_f = Array2::<u8>::zeros((tpl_sz, tpl_sz));
        for y in 0..tpl_sz {
            let row = y * tpl_sz;
            for x in 0..tpl_sz {
                let a_u8 = fa[[y, x]];
                let val = if a_u8 >= ALPHA_TRANSPARENT_CUTOFF {
                    let af = (a_u8 as f32) / 255.0;
                    af * (fg[[y, x]] as f32) + (1.0 - af) * comp[row + x]
                } else {
                    comp[row + x]
                };
                comp_f[[y, x]] = val.clamp(0.0, 255.0).round() as u8;
            }
        }

        let Some((full_zncc, full_l1, _)) =
            Self::masked_zncc_and_l1_u8(mm_t, comp_f.view(), mask_full)
        else {
            return FloorScoreOutcome::Unavailable;
        };
        let Some((in_zncc_raw, in_l1, _)) =
            Self::masked_zncc_and_l1_u8(mm_t, fg.view(), mask_in)
        else {
            return FloorScoreOutcome::Unavailable;
        };
        let (in_zncc, surf_in_zncc) = if !use_cone_for_in && cone_excl.is_some() {
            let mm_in_deblended = deblend_camera_cone_and_vignette_u8(mm_t, cone_excl);
            let z_fg = Self::masked_zncc_and_l1_u8(mm_in_deblended.view(), fg.view(), mask_in)
                .map_or(in_zncc_raw, |(z, _, _)| z);
            let z_surf = if has_surf {
                Self::masked_zncc_and_l1_u8(mm_in_deblended.view(), surf, mask_in)
                    .map_or(0.0, |(z, _, _)| z)
            } else {
                0.0
            };
            (z_fg, z_surf)
        } else {
            let z_surf = if has_surf {
                Self::masked_zncc_and_l1_u8(mm_t, surf, mask_in).map_or(0.0, |(z, _, _)| z)
            } else {
                0.0
            };
            (in_zncc_raw, z_surf)
        };

        // When gliding over a transparent gap/chasm in an underground overlay (e.g. Map 36
        // Floor 221 floating cliffs), keep the floor scored ONLY if its opaque cliffs in the
        // annulus strongly match the live minimap and clearly beat surface terrain; real cave
        // exits onto surface fail this gate and drop to RejectedGeometry as before.
        if !center_hit
            && !(in_zncc >= 0.40 && in_l1 <= 35.0 && (in_zncc - surf_in_zncc) >= 0.15)
        {
            return FloorScoreOutcome::RejectedGeometry;
        }

        let eligible_from_surface = if center_hit {
            full_zncc >= 0.35
                && (in_zncc >= 0.25 || full_zncc >= 0.55)
                && (in_zncc - surf_in_zncc) >= 0.15
                && in_l1 <= 55.0
        } else {
            in_zncc >= 0.45 && in_l1 <= 30.0 && (in_zncc - surf_in_zncc) >= 0.20
        };
        let score = 0.55 * full_zncc
            + 0.45 * in_zncc
            - 0.35 * (full_l1 / 100.0)
            - 0.45 * (in_l1 / 100.0);
        FloorScoreOutcome::Scored(FloorEval {
            is_ug: true,
            floor_id: Some(floor_id),
            floor_name,
            score,
            full_zncc,
            in_zncc,
            in_l1,
            surf_in_zncc,
            eligible_from_surface,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn score_ug_floor_at_span(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        mm_bgr: Option<ArrayView3<'_, u8>>,
        map_id: i32,
        fid: i32,
        wx: f64,
        wy: f64,
        span_w: f64,
        cone_mask_opt: Option<f64>,
    ) -> FloorScoreOutcome {
        let rot_deg = if self.minimap_mode == MinimapMode::FollowView
            && self.map_rotation_deg.abs() > 0.5
        {
            self.map_rotation_deg
        } else {
            0.0
        };
        let mm_rot_owned;
        let mm_work = if rot_deg.abs() > 0.5 {
            let (mh, mw) = mm_gray.dim();
            let m_rot = get_rotation_matrix_2d(
                ((mw - 1) as f64 * 0.5, (mh - 1) as f64 * 0.5),
                -rot_deg,
                1.0,
            );
            mm_rot_owned = warp_affine_u8(
                mm_gray,
                &m_rot,
                mw,
                mh,
                Interpolation::Linear,
                false,
                BorderMode::Replicate,
            )
            .unwrap_or_else(|_| mm_gray.to_owned());
            mm_rot_owned.view()
        } else {
            mm_gray
        };
        let ppu = 0.5_f64;
        let tpl_sz = round_usize_even(span_w * ppu).clamp(48, 220);
        let half_ext = (tpl_sz as f64) / (2.0 * ppu);
        let Ok(mm_t) = resize_u8(mm_work, tpl_sz, tpl_sz, Interpolation::Area) else {
            return FloorScoreOutcome::Unavailable;
        };
        let icon_bgr = mm_bgr.map(|b| (b, rot_deg));
        let (base_ann, cone_ann) = self.build_floor_annulus_masks(tpl_sz, cone_mask_opt, icon_bgr);
        let (has_surf, surf) = if let (Some(surf), _) =
            self.tile_cache.extract_local_patch(map_id, wx, wy, half_ext, ppu)
            && surf.dim() == (tpl_sz, tpl_sz)
        {
            (true, surf)
        } else {
            (false, Array2::<u8>::zeros((tpl_sz, tpl_sz)))
        };
        let empty_prewarped: BTreeMap<i32, (Array2<u8>, Array2<u8>)> = BTreeMap::new();
        let cur_fname = self.fsm.floor_name.clone();
        self.score_ug_floor_composite(
            mm_t.view(),
            has_surf,
            surf.view(),
            &base_ann,
            &cone_ann,
            cone_mask_opt,
            map_id,
            fid,
            None,
            cur_fname,
            wx,
            wy,
            half_ext,
            ppu,
            &empty_prewarped,
            false,
        )
    }

    /// Directly scores surface (`G`) and all overlapping underground composite hypotheses
    /// against the live minimap frame. Returns `true` if `self.fsm` switched floor.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn verify_active_floor_composite(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        map_id: i32,
        wx: f64,
        wy: f64,
        cone_excl: Option<f64>,
        ts: f64,
        immediate_relocate: bool,
    ) -> bool {
        self.verify_active_floor_composite_with_bgr(
            mm_gray,
            None,
            map_id,
            wx,
            wy,
            cone_excl,
            ts,
            immediate_relocate,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_active_floor_composite_with_bgr(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        mm_bgr: Option<ArrayView3<'_, u8>>,
        map_id: i32,
        wx: f64,
        wy: f64,
        cone_excl: Option<f64>,
        ts: f64,
        immediate_relocate: bool,
    ) -> bool {
        if !self.config.enable_auto_layer
            || self.ug_provider.is_none()
            || self.multimap_db.is_none()
            || mm_gray.is_empty()
        {
            return false;
        }
        if self.maybe_auto_unlock_manual_floor(map_id, wx, wy) {
            self.direct_floor_cand = None;
            self.direct_floor_streak = 0;
            return false;
        }

        let overlapping = {
            let db = self.multimap_db.as_ref().unwrap();
            db.find_overlapping_floors(map_id, wx, wy, 30.0)
        };
        if overlapping.is_empty() {
            if self.fsm.is_underground {
                let far_outside_cur = self.fsm.floor_id.is_none_or(|fid| {
                    let db = self.multimap_db.as_ref().unwrap();
                    db.get_floor_overlay(map_id, fid, None).is_none_or(|rec| {
                        wx < rec.lx - 60.0
                            || wx > rec.rx + 60.0
                            || wy < rec.ly - 60.0
                            || wy > rec.ry + 60.0
                    })
                });
                if far_outside_cur {
                    let key = (false, None, "G".to_owned());
                    if self.direct_floor_cand.as_ref() == Some(&key) {
                        self.direct_floor_streak += 1;
                    } else {
                        self.direct_floor_cand = Some(key);
                        self.direct_floor_streak = 1;
                    }
                    if self.direct_floor_streak >= 2 || immediate_relocate {
                        self.fsm.set_floor(false, None, "G");
                        self.map_m_floor_grace_until_ts = None;
                        self.direct_floor_cand = None;
                        self.direct_floor_streak = 0;
                        self.pending_layer_key = None;
                        self.pending_layer_score = 0;
                        self.sift_interframe_budget = 0;
                        self.stationary_settled = false;
                        return true;
                    }
                    return false;
                }
            }
            self.direct_floor_cand = None;
            self.direct_floor_streak = 0;
            return false;
        }

        // Proactively trigger non-blocking preload for every overlapping floor at (wx, wy).
        let mut cur_ug_pending = false;
        for rec in &overlapping {
            let st = self.load_ug_overlay_cached(map_id, rec.floor_id, Some(rec.group_id));
            if self.fsm.is_underground
                && self.fsm.floor_id == Some(rec.floor_id)
                && matches!(st, UgOverlayLoad::Pending)
            {
                cur_ug_pending = true;
            }
        }
        if cur_ug_pending {
            self.direct_floor_cand = None;
            self.direct_floor_streak = 0;
            return false;
        }

        let rot_deg = if self.minimap_mode == MinimapMode::FollowView
            && self.map_rotation_deg.abs() > 0.5
        {
            self.map_rotation_deg
        } else {
            0.0
        };
        let mm_rot_owned;
        let mm_work = if rot_deg.abs() > 0.5 {
            let (mh, mw) = mm_gray.dim();
            let m_rot = get_rotation_matrix_2d(
                ((mw - 1) as f64 * 0.5, (mh - 1) as f64 * 0.5),
                -rot_deg,
                1.0,
            );
            mm_rot_owned = warp_affine_u8(
                mm_gray,
                &m_rot,
                mw,
                mh,
                Interpolation::Linear,
                false,
                BorderMode::Replicate,
            )
            .unwrap_or_else(|_| mm_gray.to_owned());
            mm_rot_owned.view()
        } else {
            mm_gray
        };

        let probe_spans: &[f64] = if self.span_confirmed
            && !(self.fsm.is_underground
                && (self.motion_fallback_frames >= 3 || self.anchor_hold_streak >= 3))
        {
            &[self.confirmed_span_world]
        } else {
            &[self.config.city_span_world, self.config.open_world_span_world]
        };

        let mut best_span_quality = f64::NEG_INFINITY;
        let mut best_span_evals: Vec<FloorEval> = Vec::new();
        let mut best_span_surf_zncc = 0.0_f64;

        let icon_bgr = mm_bgr.map(|b| (b, rot_deg));
        let ppu = 0.5_f64;
        for &span_w in probe_spans {
            let tpl_sz = round_usize_even(span_w * ppu).clamp(48, 220);
            let half_ext = (tpl_sz as f64) / (2.0 * ppu);
            let Ok(mm_t) = resize_u8(mm_work, tpl_sz, tpl_sz, Interpolation::Area) else {
                continue;
            };

            let (base_ann, cone_ann) = self.build_floor_annulus_masks(tpl_sz, cone_excl, icon_bgr);

            let (has_surf, surf, surf_full_zncc, surf_score) = if let (Some(surf), _) = self
                .tile_cache
                .extract_local_patch(map_id, wx, wy, half_ext, ppu)
                && surf.dim() == (tpl_sz, tpl_sz)
            {
                if let Some((sf_z, s_score)) =
                    Self::score_surface_patch(mm_t.view(), surf.view(), &cone_ann)
                {
                    (true, surf, sf_z, s_score)
                } else {
                    (true, surf, 0.0, -1.0)
                }
            } else {
                (false, Array2::<u8>::zeros((tpl_sz, tpl_sz)), 0.0, -1.0)
            };

            let mut evals = Vec::with_capacity(overlapping.len() + 1);
            evals.push(FloorEval {
                is_ug: false,
                floor_id: None,
                floor_name: "G".to_owned(),
                score: surf_score,
                full_zncc: surf_full_zncc,
                in_zncc: surf_full_zncc,
                in_l1: 0.0,
                surf_in_zncc: surf_full_zncc,
                eligible_from_surface: true,
            });
            let mut span_peak_zncc = surf_full_zncc;

            // Pre-warp each overlapping floor once per span instead of re-warping N^2 times inside
            // score_ug_floor_composite.
            let mut prewarped: BTreeMap<i32, (Array2<u8>, Array2<u8>)> = BTreeMap::new();
            for rec in &overlapping {
                if prewarped.contains_key(&rec.floor_id) {
                    continue;
                }
                let UgOverlayLoad::Ready(ov_idx) =
                    self.load_ug_overlay_cached(map_id, rec.floor_id, Some(rec.group_id))
                else {
                    continue;
                };
                let warped = {
                    let ov = &self.ug_overlay_cache[ov_idx].1;
                    extract_underground_patch_gray_and_alpha(
                        ov.gray.view(),
                        ov.alpha.view(),
                        &ov.bounds,
                        wx,
                        wy,
                        half_ext,
                        ppu,
                        None,
                    )
                    .0
                };
                if let Some((fg, fa)) = warped
                    && fg.dim() == (tpl_sz, tpl_sz)
                    && fa.dim() == (tpl_sz, tpl_sz)
                {
                    prewarped.insert(rec.floor_id, (fg, fa));
                }
            }

            for rec in &overlapping {
                let fname = if rec.floor_short.is_empty() {
                    rec.floor_name.clone()
                } else {
                    rec.floor_short.clone()
                };
                let is_cur_ug_floor =
                    self.fsm.is_underground && self.fsm.floor_id == Some(rec.floor_id);
                if let FloorScoreOutcome::Scored(ev) = self.score_ug_floor_composite(
                    mm_t.view(),
                    has_surf,
                    surf.view(),
                    &base_ann,
                    &cone_ann,
                    cone_excl,
                    map_id,
                    rec.floor_id,
                    Some(rec.group_id),
                    fname,
                    wx,
                    wy,
                    half_ext,
                    ppu,
                    &prewarped,
                    is_cur_ug_floor,
                ) {
                    span_peak_zncc = span_peak_zncc.max(ev.full_zncc.max(ev.in_zncc));
                    evals.push(ev);
                }
            }

            if span_peak_zncc > best_span_quality {
                best_span_quality = span_peak_zncc;
                best_span_evals = evals;
                best_span_surf_zncc = surf_full_zncc;
            }
        }

        if best_span_evals.is_empty() {
            return false;
        }

        let cur_eval = best_span_evals.iter().find(|e| {
            e.is_ug == self.fsm.is_underground && (!e.is_ug || e.floor_id == self.fsm.floor_id)
        });
        let cur_score = cur_eval.map_or(-1.0, |e| e.score);
        let cur_missing_center = self.fsm.is_underground && cur_eval.is_none();

        let ug_target_photo_ok = |ev: &FloorEval| -> bool {
            ev.in_l1 <= 55.0
                && (ev.full_zncc >= 0.30
                    || (ev.in_zncc >= 0.50
                        && ev.in_l1 <= 30.0
                        && (ev.in_zncc - ev.surf_in_zncc) >= 0.25))
        };

        let mut best_hyp: Option<&FloorEval> = None;
        for ev in &best_span_evals {
            if !self.fsm.is_underground && ev.is_ug && !ev.eligible_from_surface {
                continue;
            }
            // Never let a non-matching opaque decoy underground floor (e.g. Map 36 B3) win a
            // UG -> UG transition even when cur_missing_center is true.
            if self.fsm.is_underground
                && ev.is_ug
                && ev.floor_id != self.fsm.floor_id
                && !ug_target_photo_ok(ev)
            {
                continue;
            }
            if best_hyp.is_none_or(|b| ev.score > b.score) {
                best_hyp = Some(ev);
            }
        }
        let Some(winner) = best_hyp else {
            self.direct_floor_cand = None;
            self.direct_floor_streak = 0;
            return false;
        };

        let same_as_cur = winner.is_ug == self.fsm.is_underground
            && (!winner.is_ug || winner.floor_id == self.fsm.floor_id);
        if same_as_cur {
            self.direct_floor_cand = None;
            self.direct_floor_streak = 0;
            return false;
        }

        if !winner.is_ug && !(best_span_surf_zncc >= 0.35 || cur_missing_center) {
            self.direct_floor_cand = None;
            self.direct_floor_streak = 0;
            return false;
        }
        if winner.is_ug && self.fsm.is_underground && !ug_target_photo_ok(winner) {
            // Switching between two underground floors must always pass photometric match,
            // even when cur_missing_center is true.
            self.direct_floor_cand = None;
            self.direct_floor_streak = 0;
            return false;
        }

        let in_grace = self.is_within_map_m_grace(wx, wy, ts);
        let req_margin = if in_grace { 0.35 } else { 0.14 };
        let req_wins = if immediate_relocate && !in_grace {
            1
        } else if in_grace {
            3
        } else {
            2
        };
        if !cur_missing_center && (winner.score - cur_score) < req_margin {
            self.direct_floor_cand = None;
            self.direct_floor_streak = 0;
            return false;
        }
        if immediate_relocate
            && !in_grace
            && ((winner.score - cur_score) < 0.28 || winner.full_zncc < 0.55)
        {
            return false;
        }

        let wkey = (winner.is_ug, winner.floor_id, winner.floor_name.clone());
        if self.direct_floor_cand.as_ref() == Some(&wkey) {
            self.direct_floor_streak += 1;
        } else {
            self.direct_floor_cand = Some(wkey);
            self.direct_floor_streak = 1;
        }

        if self.direct_floor_streak < req_wins {
            return false;
        }

        let was_ug = self.fsm.is_underground;
        self.fsm
            .set_floor(winner.is_ug, winner.floor_id, &winner.floor_name);
        if winner.is_ug != was_ug {
            self.span_confirmed = false;
        }
        self.map_m_floor_grace_until_ts = None;
        self.direct_floor_cand = None;
        self.direct_floor_streak = 0;
        self.pending_layer_key = None;
        self.pending_layer_score = 0;
        self.sift_interframe_budget = 0;
        self.stationary_settled = false;
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn should_probe_candidate_layers_step5b(
        sift_miss: bool,
        cur_ninl: usize,
        just_resumed: bool,
        pending_layer_score: usize,
        consecutive_sift_misses: usize,
        is_ug: bool,
        motion_fallback_frames: usize,
        layer_probe_tick: usize,
    ) -> bool {
        (sift_miss
            && (just_resumed
                || pending_layer_score > 0
                || consecutive_sift_misses == 1
                || (consecutive_sift_misses >= 2
                    && (layer_probe_tick.is_multiple_of(6)
                        || (is_ug
                            && motion_fallback_frames >= 2
                            && layer_probe_tick.is_multiple_of(2))))))
            || (layer_probe_tick.is_multiple_of(12) && cur_ninl < 10)
    }

    #[allow(clippy::too_many_arguments)]
    fn probe_candidate_layers(
        &mut self,
        kp_m: &[KeyPoint],
        des_m: &[[f32; 128]],
        mm_sz: usize,
        mm_gray: ArrayView2<'_, u8>,
        mm_bgr: Option<ArrayView3<'_, u8>>,
        cone_excl: f64,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
        cur_is_ug: bool,
        cur_floor_id: Option<i32>,
        cur_ninl: usize,
        max_dist: f64,
        was_resumed: bool,
        ts: f64,
        p_score: f64,
    ) -> Option<MinimapPose> {
        if self.maybe_auto_unlock_manual_floor(map_id, anchor_x, anchor_y)
            || self.last_ug_cell_pending
        {
            self.pending_layer_key = None;
            self.pending_layer_score = 0;
            return None;
        }
        let (Some(db), Some(_)) = (self.multimap_db.as_ref(), self.ug_provider.as_ref()) else {
            return None;
        };
        let overlapping = db.find_overlapping_floors(map_id, anchor_x, anchor_y, 30.0);
        if overlapping.is_empty() {
            self.pending_layer_key = None;
            self.pending_layer_score = 0;
            return None;
        }

        let sort_key = |rec: &FloorOverlayRecord, cur_gid: Option<i32>| -> (i32, i32, f64) {
            let same_group = if cur_gid.is_some_and(|gid| rec.group_id == gid) {
                0
            } else {
                1
            };
            let inside = rec.lx <= anchor_x
                && anchor_x <= rec.rx
                && rec.ly <= anchor_y
                && anchor_y <= rec.ry;
            let area = (rec.rx - rec.lx) * (rec.ry - rec.ly);
            (same_group, if inside { 0 } else { 1 }, area)
        };

        let cur_gid = cur_floor_id.and_then(|fid| {
            overlapping
                .iter()
                .find(|r| r.floor_id == fid)
                .map(|r| r.group_id)
        });
        let mut candidates: Vec<(bool, Option<i32>, Option<i32>, String)> = Vec::new();
        if !cur_is_ug {
            let mut sorted = overlapping;
            sorted.sort_by(|a, b| {
                let ka = sort_key(a, None);
                let kb = sort_key(b, None);
                ka.0.cmp(&kb.0)
                    .then_with(|| ka.1.cmp(&kb.1))
                    .then_with(|| ka.2.total_cmp(&kb.2))
            });
            for rec in sorted.into_iter().take(6) {
                let fname = if rec.floor_short.is_empty() {
                    rec.floor_name.clone()
                } else {
                    rec.floor_short.clone()
                };
                candidates.push((true, Some(rec.floor_id), Some(rec.group_id), fname));
            }
        } else {
            candidates.push((false, None, None, "G".to_owned()));
            let mut siblings: Vec<FloorOverlayRecord> = overlapping
                .into_iter()
                .filter(|r| Some(r.floor_id) != cur_floor_id)
                .collect();
            siblings.sort_by(|a, b| {
                let ka = sort_key(a, cur_gid);
                let kb = sort_key(b, cur_gid);
                ka.0.cmp(&kb.0)
                    .then_with(|| ka.1.cmp(&kb.1))
                    .then_with(|| ka.2.total_cmp(&kb.2))
            });
            for rec in siblings.into_iter().take(5) {
                let fname = if rec.floor_short.is_empty() {
                    rec.floor_name.clone()
                } else {
                    rec.floor_short.clone()
                };
                candidates.push((true, Some(rec.floor_id), Some(rec.group_id), fname));
            }
        }

        let min_cand_ninl = if cur_ninl == 0 {
            8
        } else {
            10usize.max(cur_ninl + 4)
        };
        struct LayerCandidate {
            is_ug: bool,
            floor_id: Option<i32>,
            group_id: Option<i32>,
            floor_name: String,
            ninl: usize,
            wx: f64,
            wy: f64,
            span_w: f64,
            theta_map: f64,
        }
        let mut matched_cands: Vec<LayerCandidate> = Vec::new();

        for (c_ug, c_fid, c_gid, c_fname) in candidates {
            let Some(cell_c_idx) =
                self.get_or_build_ref_cell(map_id, anchor_x, anchor_y, c_ug, c_fid, -1)
            else {
                continue;
            };
            let Some((wx, wy, ninl, span_w, theta_map)) =
                self.match_sift_feats(kp_m, des_m, mm_sz, cell_c_idx, anchor_x, anchor_y, max_dist)
            else {
                continue;
            };
            if ninl < min_cand_ninl {
                continue;
            }
            matched_cands.push(LayerCandidate {
                is_ug: c_ug,
                floor_id: c_fid,
                group_id: c_gid,
                floor_name: c_fname,
                ninl,
                wx,
                wy,
                span_w,
                theta_map,
            });
        }

        if matched_cands.is_empty() {
            if cur_ninl >= 10 {
                self.pending_layer_key = None;
                self.pending_layer_score = 0;
            } else {
                self.pending_layer_score = self.pending_layer_score.saturating_sub(1);
                if self.pending_layer_score == 0 {
                    self.pending_layer_key = None;
                }
            }
            return None;
        }

        matched_cands.sort_by_key(|a| std::cmp::Reverse(a.ninl));

        let empty_prewarped: BTreeMap<i32, (Array2<u8>, Array2<u8>)> = BTreeMap::new();
        let cone_opt = if self.minimap_mode == MinimapMode::LockDirection {
            Some(cone_excl)
        } else {
            None
        };

        // Unified photometric veto across ALL layer transitions (UG <-> UG, UG -> G, G -> UG).
        let mut chosen_cand: Option<(LayerCandidate, bool)> = None;
        for cand in matched_cands {
            let cand_in_grace = self.is_within_map_m_grace(cand.wx, cand.wy, ts);
            let req_photo_margin = if cur_is_ug && cand_in_grace { 0.25 } else { 0.05 };
            let ppu = 0.5_f64;
            let tpl_sz = round_usize_even(cand.span_w * ppu).clamp(48, 220);
            let half_ext = (tpl_sz as f64) / (2.0 * ppu);
            let mm_rot_owned;
            let mm_veto_view = if cand.theta_map.abs() > 0.5 {
                let (mh, mw) = mm_gray.dim();
                let m_rot = get_rotation_matrix_2d(
                    ((mw - 1) as f64 * 0.5, (mh - 1) as f64 * 0.5),
                    -cand.theta_map,
                    1.0,
                );
                mm_rot_owned = warp_affine_u8(
                    mm_gray,
                    &m_rot,
                    mw,
                    mh,
                    Interpolation::Linear,
                    false,
                    BorderMode::Replicate,
                )
                .unwrap_or_else(|_| mm_gray.to_owned());
                mm_rot_owned.view()
            } else {
                mm_gray
            };
            let Ok(mm_t) = resize_u8(mm_veto_view, tpl_sz, tpl_sz, Interpolation::Area) else {
                chosen_cand = Some((cand, cand_in_grace));
                break;
            };
            let (base_ann, cone_ann) = self.build_floor_annulus_masks(
                tpl_sz,
                cone_opt,
                mm_bgr.map(|b| (b, cand.theta_map)),
            );
            let (has_surf, surf, surf_full_zncc, surf_score) = if let (Some(surf), _) = self
                .tile_cache
                .extract_local_patch(map_id, cand.wx, cand.wy, half_ext, ppu)
                && surf.dim() == (tpl_sz, tpl_sz)
            {
                if let Some((sf_z, s_score)) =
                    Self::score_surface_patch(mm_t.view(), surf.view(), &cone_ann)
                {
                    (true, surf, sf_z, s_score)
                } else {
                    (true, surf, 0.0, -1.0)
                }
            } else {
                (false, Array2::<u8>::zeros((tpl_sz, tpl_sz)), 0.0, -1.0)
            };

            let ug_cand_photo_ok = |ev: &FloorEval| -> bool {
                ev.in_l1 <= 55.0
                    && (ev.full_zncc >= 0.30
                        || (ev.in_zncc >= 0.50
                            && ev.in_l1 <= 30.0
                            && (ev.in_zncc - ev.surf_in_zncc) >= 0.25))
            };
            let (allow, effective_in_grace) = if cur_is_ug && cand.is_ug {
                match (cur_floor_id, cand.floor_id) {
                    (Some(cur_fid), Some(cand_fid)) => {
                        let cand_out = self.score_ug_floor_composite(
                            mm_t.view(),
                            has_surf,
                            surf.view(),
                            &base_ann,
                            &cone_ann,
                            cone_opt,
                            map_id,
                            cand_fid,
                            cand.group_id,
                            cand.floor_name.clone(),
                            cand.wx,
                            cand.wy,
                            half_ext,
                            ppu,
                            &empty_prewarped,
                            cand.ninl >= 8,
                        );
                        if matches!(cand_out, FloorScoreOutcome::RejectedGeometry) {
                            (false, cand_in_grace)
                        } else {
                            let cur_out = self.score_ug_floor_composite(
                                mm_t.view(),
                                has_surf,
                                surf.view(),
                                &base_ann,
                                &cone_ann,
                                cone_opt,
                                map_id,
                                cur_fid,
                                cur_gid,
                                self.fsm.floor_name.clone(),
                                cand.wx,
                                cand.wy,
                                half_ext,
                                ppu,
                                &empty_prewarped,
                                true,
                            );
                            match (cur_out, cand_out) {
                                (
                                    FloorScoreOutcome::Scored(cur_ev),
                                    FloorScoreOutcome::Scored(cand_ev),
                                ) => (
                                    ug_cand_photo_ok(&cand_ev)
                                        && cand_ev.score >= cur_ev.score + req_photo_margin,
                                    cand_in_grace,
                                ),
                                (
                                    FloorScoreOutcome::Scored(cur_ev),
                                    FloorScoreOutcome::Unavailable,
                                ) => (cur_ev.full_zncc < 0.35, cand_in_grace),
                                (
                                    FloorScoreOutcome::RejectedGeometry,
                                    FloorScoreOutcome::Scored(cand_ev),
                                ) => (ug_cand_photo_ok(&cand_ev), false),
                                (
                                    FloorScoreOutcome::Unavailable,
                                    FloorScoreOutcome::Scored(cand_ev),
                                ) => (ug_cand_photo_ok(&cand_ev), cand_in_grace),
                                (
                                    FloorScoreOutcome::RejectedGeometry,
                                    FloorScoreOutcome::Unavailable,
                                ) => (true, false),
                                (
                                    FloorScoreOutcome::Unavailable,
                                    FloorScoreOutcome::Unavailable,
                                ) => (true, cand_in_grace),
                                (_, FloorScoreOutcome::RejectedGeometry) => (false, cand_in_grace),
                            }
                        }
                    }
                    _ => (true, cand_in_grace),
                }
            } else if cur_is_ug && !cand.is_ug {
                if let Some(cur_fid) = cur_floor_id {
                    let cur_out = self.score_ug_floor_composite(
                        mm_t.view(),
                        has_surf,
                        surf.view(),
                        &base_ann,
                        &cone_ann,
                        cone_opt,
                        map_id,
                        cur_fid,
                        cur_gid,
                        self.fsm.floor_name.clone(),
                        cand.wx,
                        cand.wy,
                        half_ext,
                        ppu,
                        &empty_prewarped,
                        true,
                    );
                    match cur_out {
                        FloorScoreOutcome::Scored(cur_ev) if has_surf => (
                            surf_full_zncc >= 0.35 && surf_score >= cur_ev.score + req_photo_margin,
                            cand_in_grace,
                        ),
                        FloorScoreOutcome::RejectedGeometry => (true, false),
                        _ => (true, cand_in_grace),
                    }
                } else {
                    (true, cand_in_grace)
                }
            } else if !cur_is_ug && cand.is_ug {
                if let Some(cand_fid) = cand.floor_id {
                    let cand_out = self.score_ug_floor_composite(
                        mm_t.view(),
                        has_surf,
                        surf.view(),
                        &base_ann,
                        &cone_ann,
                        cone_opt,
                        map_id,
                        cand_fid,
                        cand.group_id,
                        cand.floor_name.clone(),
                        cand.wx,
                        cand.wy,
                        half_ext,
                        ppu,
                        &empty_prewarped,
                        cand.ninl >= 8,
                    );
                    match cand_out {
                        FloorScoreOutcome::RejectedGeometry => (false, cand_in_grace),
                        FloorScoreOutcome::Scored(cand_ev) if has_surf => (
                            cand_ev.eligible_from_surface && cand_ev.score >= surf_score + 0.05,
                            cand_in_grace,
                        ),
                        _ => (true, cand_in_grace),
                    }
                } else {
                    (true, cand_in_grace)
                }
            } else {
                (true, cand_in_grace)
            };

            if allow {
                chosen_cand = Some((cand, effective_in_grace));
                break;
            }
        }

        let Some((
            LayerCandidate {
                is_ug: c_ug,
                floor_id: c_fid,
                group_id: _,
                floor_name: c_fname,
                ninl,
                wx,
                wy,
                span_w,
                theta_map,
            },
            chosen_in_grace,
        )) = chosen_cand
        else {
            // SIFT matched only photometrically-vetoed candidates: clear pending streak.
            self.pending_layer_key = None;
            self.pending_layer_score = 0;
            return None;
        };

        let lkey = (c_ug, c_fid, c_fname.clone());
        if self.pending_layer_key.as_ref() == Some(&lkey) {
            self.pending_layer_score += 2;
        } else {
            self.pending_layer_key = Some(lkey);
            self.pending_layer_score = 2;
        }

        let req_score = if cur_is_ug && chosen_in_grace { 6 } else { 3 };
        let immediate_resume_switch =
            !(cur_is_ug && chosen_in_grace) && was_resumed && cur_ninl == 0 && ninl >= 13;
        if !(self.pending_layer_score >= req_score || immediate_resume_switch) {
            return None;
        }

        self.map_m_floor_grace_until_ts = None;

        self.pending_layer_key = None;
        self.pending_layer_score = 0;
        self.direct_floor_cand = None;
        self.direct_floor_streak = 0;
        self.motion_fallback_frames = 0;
        self.clear_unverified_hold();
        self.consecutive_sift_misses = 0;
        self.sift_interframe_budget = 0;
        self.just_resumed_from_pause = false;
        self.resume_frames_left = 0;
        self.long_pause_pending = false;
        self.relocate_tier2_left = 0;
        self.global_vote_bins.clear();
        self.global_vote_map_id = None;
        self.global_query_count = 0;
        self.last_zoom_tier = -1;
        self.last_sift_inliers = ninl;
        self.stationary_settled = true;
        self.update_zoom_from_span(span_w);
        self.apply_rotation_mode(theta_map, ninl);
        let _ = self
            .fsm
            .set_anchor(map_id, wx, wy, ts, c_ug, c_fid, &c_fname);
        self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
        Some(self.build_pose(
            ts,
            false,
            "layer_switch_sift",
            Some(format!("layer_switch_{c_fname}")),
            true,
            p_score,
            ninl,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn probe_tier2_neighbors(
        &mut self,
        kp_m: &[KeyPoint],
        des_m: &[[f32; 128]],
        mm_sz: usize,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
        is_ug: bool,
        floor_id: Option<i32>,
    ) -> Option<(f64, f64, usize, f64, f64)> {
        let mut best: Option<(f64, f64, usize, f64, f64)> = None;
        for (dx, dy) in [(380.0, 0.0), (-380.0, 0.0), (0.0, 380.0), (0.0, -380.0)] {
            let nx = anchor_x + dx;
            let ny = anchor_y + dy;
            let Some(cell_n) =
                self.get_or_build_ref_cell(map_id, nx, ny, is_ug, floor_id, -1)
            else {
                continue;
            };
            if let Some(cand) = self.match_sift_feats(kp_m, des_m, mm_sz, cell_n, nx, ny, 300.0)
                && cand.2 >= 12
                && best.is_none_or(|b| cand.2 > b.2)
            {
                best = Some(cand);
            }
        }
        best
    }

    fn legacy_annulus_or_orb_match(
        &mut self,
        minimap_gray: ArrayView2<'_, u8>,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
    ) -> (Option<f64>, Option<f64>, f64, String, bool) {
        let cam_pinned_north = self
            .camera_heading
            .is_some_and(|ch| shortest_angle_delta(0.0, ch).abs() < self.config.follow_view_cam_pin_deg);
        let mut best_wx = None;
        let mut best_wy = None;
        let mut best_corr = -1.0f64;
        let mut match_method = "none".to_owned();
        let curr_regime = self.zoom_regime;
        let alt_regime = match curr_regime {
            ZoomRegime::OpenWorld => ZoomRegime::City,
            ZoomRegime::City => ZoomRegime::OpenWorld,
        };

        if self.minimap_mode == MinimapMode::FollowView {
            if let Some((o_wx, o_wy, theta_map, o_conf, _)) =
                self.estimate_follow_view_orb(minimap_gray, map_id, anchor_x, anchor_y, curr_regime)
            {
                self.map_rotation_deg = theta_map;
                self.view_heading = Some(wrap_angle_360(-self.map_rotation_deg));
                let derot = self.match_annulus_template(
                    minimap_gray,
                    map_id,
                    anchor_x,
                    anchor_y,
                    curr_regime,
                    -theta_map,
                    Some(0.0),
                );
                if let Some((dwx, dwy, dcorr)) = derot
                    && dcorr >= self.config.template_min_corr
                {
                    best_wx = Some(dwx);
                    best_wy = Some(dwy);
                    best_corr = dcorr;
                    match_method = "follow_view_annulus".to_owned();
                } else {
                    best_wx = Some(o_wx);
                    best_wy = Some(o_wy);
                    best_corr = o_conf;
                    match_method = "follow_view_orb".to_owned();
                }
            }
            return (best_wx, best_wy, best_corr, match_method, false);
        }

        let cone = self.cone_mask_heading();
        let curr_res = self.match_annulus_template(
            minimap_gray,
            map_id,
            anchor_x,
            anchor_y,
            curr_regime,
            0.0,
            cone,
        );
        let curr_corr = curr_res.map_or(-1.0, |r| r.2);

        let alt_res = if curr_corr <= (1.0 - self.config.zoom_switch_margin + 1e-6) {
            self.match_annulus_template(
                minimap_gray,
                map_id,
                anchor_x,
                anchor_y,
                alt_regime,
                0.0,
                cone,
            )
        } else {
            None
        };
        let alt_corr = alt_res.map_or(-1.0, |r| r.2);
        let alt_near_anchor =
            alt_res.is_some_and(|r| (r.0 - anchor_x).hypot(r.1 - anchor_y) <= 45.0);
        let alt_clear_win = alt_near_anchor
            && alt_corr >= self.config.zoom_switch_min_corr
            && (alt_corr - curr_corr.max(0.0)) >= self.config.zoom_switch_margin;

        let mut zoom_pending_switch = false;
        if alt_clear_win {
            self.zoom_alt_streak += 1;
            if self.zoom_alt_streak >= self.config.zoom_switch_consecutive_wins {
                self.zoom_regime = alt_regime;
                self.zoom_alt_streak = 0;
                let (awx, awy, acorr) = alt_res.unwrap();
                best_wx = Some(awx);
                best_wy = Some(awy);
                best_corr = acorr;
                match_method = "annulus_template_zoom_switch".to_owned();
            } else {
                zoom_pending_switch = true;
                if let Some((cwx, cwy, ccorr)) = curr_res
                    && ccorr >= self.config.template_min_corr
                {
                    best_wx = Some(cwx);
                    best_wy = Some(cwy);
                    best_corr = ccorr;
                    match_method = "annulus_template".to_owned();
                }
            }
        } else {
            self.zoom_alt_streak = 0;
            if let Some((cwx, cwy, ccorr)) = curr_res {
                best_wx = Some(cwx);
                best_wy = Some(cwy);
                best_corr = ccorr;
                match_method = "annulus_template".to_owned();
            }
        }

        if !zoom_pending_switch
            && (cam_pinned_north || self.camera_heading.is_none())
            && best_corr < 0.65
            && let Some((o_wx, o_wy, theta_map, o_conf, _)) =
                self.estimate_follow_view_orb(minimap_gray, map_id, anchor_x, anchor_y, self.zoom_regime)
        {
            let rot_mag = shortest_angle_delta(0.0, theta_map).abs();
            if rot_mag >= self.config.follow_view_min_map_rot_deg {
                self.minimap_mode = MinimapMode::FollowView;
                self.map_rotation_deg = theta_map;
                self.view_heading = Some(wrap_angle_360(-self.map_rotation_deg));
                let derot = self.match_annulus_template(
                    minimap_gray,
                    map_id,
                    anchor_x,
                    anchor_y,
                    self.zoom_regime,
                    -theta_map,
                    Some(0.0),
                );
                if let Some((dwx, dwy, dcorr)) = derot
                    && dcorr >= self.config.template_min_corr
                {
                    best_wx = Some(dwx);
                    best_wy = Some(dwy);
                    best_corr = dcorr;
                    match_method = "follow_view_annulus".to_owned();
                } else {
                    best_wx = Some(o_wx);
                    best_wy = Some(o_wy);
                    best_corr = o_conf;
                    match_method = "follow_view_orb".to_owned();
                }
            }
        }

        (best_wx, best_wy, best_corr, match_method, zoom_pending_switch)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn try_global_teyvat_relocate(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        mm_bgr: Option<ArrayView3<'_, u8>>,
        kp_m_in: Option<&[KeyPoint]>,
        des_m_in: Option<&[[f32; 128]]>,
        mm_sz_in: usize,
        ts: f64,
        p_score: f64,
        cone_excl: f64,
        t_match_start: Instant,
    ) -> Option<MinimapPose> {
        self.try_global_relocate(
            2,
            mm_gray,
            mm_bgr,
            kp_m_in,
            des_m_in,
            mm_sz_in,
            ts,
            p_score,
            cone_excl,
            t_match_start,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn try_global_relocate(
        &mut self,
        target_map_id: i32,
        mm_gray: ArrayView2<'_, u8>,
        mm_bgr: Option<ArrayView3<'_, u8>>,
        kp_m_in: Option<&[KeyPoint]>,
        des_m_in: Option<&[[f32; 128]]>,
        mm_sz_in: usize,
        ts: f64,
        p_score: f64,
        cone_excl: f64,
        t_match_start: Instant,
    ) -> Option<MinimapPose> {
        if !self.config.enable_global_relocate {
            return None;
        }
        let reloc = self.global_relocator.as_ref().map(Arc::clone)?;
        // CRITICAL INVARIANT: check readiness BEFORE incrementing global_query_count!
        if !reloc.is_ready_for_map(target_map_id) {
            if target_map_id == 2 || !reloc.has_map(target_map_id) {
                return None;
            }
            if reloc.is_sync_mode() {
                if !reloc.ensure_ready_for_map(target_map_id) {
                    return None;
                }
            } else {
                reloc.warmup_map_async(target_map_id);
                return None;
            }
        }
        if self.global_query_count >= 6
            && ts > 0.0
            && self.global_next_allowed_ts > 0.0
            && ts < self.global_next_allowed_ts
        {
            return None;
        }

        let q_idx = self.global_query_count;
        self.global_query_count += 1;
        if !(q_idx < 6 || q_idx.is_multiple_of(4)) {
            return None;
        }

        if self.global_vote_map_id != Some(target_map_id) {
            self.global_vote_bins.clear();
            self.global_vote_map_id = Some(target_map_id);
        }

        let record_miss = |this: &mut Self| {
            this.global_consec_fails = this.global_consec_fails.saturating_add(1);
            if this.global_consec_fails >= 3 && ts > 0.0 {
                let tier = ((this.global_consec_fails - 3) / 3 + 1) as f64;
                let backoff_s = (tier * 0.15).min(1.0);
                this.global_next_allowed_ts = ts + backoff_s;
            }
        };

        let cands = if let Some(bgr) = mm_bgr {
            reloc.query_candidates_for_map(
                target_map_id,
                bgr,
                Some(&mut self.global_vote_bins),
                3,
                3.5,
            )
        } else {
            reloc.query_candidates_gray_for_map(
                target_map_id,
                mm_gray,
                Some(&mut self.global_vote_bins),
                3,
                3.5,
            )
        };
        if cands.is_empty() {
            record_miss(self);
            return None;
        }

        let owned_sift;
        let (kp_m, des_m, mm_sz) = match (kp_m_in, des_m_in) {
            (Some(k), Some(d)) => (k, d, mm_sz_in),
            _ => {
                owned_sift = self.extract_mm_sift(mm_gray, mm_bgr, 128);
                (owned_sift.0.as_slice(), owned_sift.1.as_slice(), owned_sift.2)
            }
        };
        if kp_m.is_empty() || des_m.is_empty() {
            record_miss(self);
            return None;
        }

        let mut best_global: Option<(f64, f64, usize, f64, f64)> = None;
        for cand in cands {
            let Some(cell_g) = self.get_or_build_ref_cell(
                target_map_id,
                cand.world_x,
                cand.world_y,
                false,
                None,
                -1,
            ) else {
                continue;
            };
            let Some((gwx, gwy, gninl, gspan, g_theta_map)) =
                self.match_sift_feats(kp_m, des_m, mm_sz, cell_g, cand.world_x, cand.world_y, 260.0)
            else {
                continue;
            };
            let mut verified = gninl >= 16;
            if !verified && gninl >= 10 {
                let is_fv = g_theta_map.abs() > 10.0;
                let s_chk = self.match_sobel_fast_clean(
                    mm_gray,
                    mm_bgr,
                    false,
                    cell_g,
                    gwx,
                    gwy,
                    gspan,
                    16.0,
                    if is_fv { -g_theta_map } else { 0.0 },
                    if is_fv {
                        Some(0.0)
                    } else {
                        self.cone_mask_heading()
                    },
                );
                if let Some((sx, sy, sc)) = s_chk
                    && sc >= 0.30
                    && (sx - gwx).hypot(sy - gwy) <= 12.0
                {
                    verified = true;
                }
            }
            if verified && best_global.is_none_or(|b| gninl > b.2) {
                best_global = Some((gwx, gwy, gninl, gspan, g_theta_map));
            }
        }

        let Some((gwx, gwy, gninl, gspan, g_theta_map)) = best_global else {
            record_miss(self);
            return None;
        };
        self.long_pause_pending = false;
        self.relocate_tier2_left = 0;
        self.just_resumed_from_pause = false;
        self.resume_frames_left = 0;
        self.motion_fallback_frames = 0;
        self.clear_unverified_hold();
        self.consecutive_sift_misses = 0;
        self.sift_interframe_budget = 0;
        self.pending_layer_key = None;
        self.pending_layer_score = 0;
        self.global_vote_bins.clear();
        self.global_vote_map_id = None;
        self.global_query_count = 0;
        self.global_consec_fails = 0;
        self.global_next_allowed_ts = 0.0;
        self.last_zoom_tier = -1;
        self.last_sift_inliers = gninl;
        self.stationary_settled = true;
        self.update_zoom_from_span(gspan);
        self.apply_rotation_mode(g_theta_map, gninl);
        if self
            .manual_floor_lock
            .as_ref()
            .is_some_and(|lk| (lk.anchor_xy.0 - gwx).hypot(lk.anchor_xy.1 - gwy) > 250.0)
        {
            self.manual_floor_lock = None;
        }
        let _ = self
            .fsm
            .set_anchor(target_map_id, gwx, gwy, ts, false, None, "G");
        self.verify_active_floor_composite_with_bgr(
            mm_gray,
            mm_bgr,
            target_map_id,
            gwx,
            gwy,
            Some(cone_excl),
            ts,
            true,
        );
        self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((gwx, gwy)));
        self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
        Some(self.build_pose(
            ts,
            false,
            "global_teyvat_relocate",
            Some("global_teyvat_relocate".to_owned()),
            true,
            p_score,
            gninl,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_anchor_hold(
        &mut self,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
        is_ug: bool,
        mm_gray: ArrayView2<'_, u8>,
        mm_bgr_opt: Option<ArrayView3<'_, u8>>,
        kp_m: &[KeyPoint],
        des_m: &[[f32; 128]],
        mm_sz: usize,
        cone_excl: f64,
        ts: f64,
        p_score: f64,
        is_stationary_reprobe: bool,
        t_match_start: Instant,
    ) -> CvResult<MinimapPose> {
        self.anchor_hold_streak = self.anchor_hold_streak.saturating_add(1);
        if !is_stationary_reprobe {
            self.anchor_hold_moving_frames = self.anchor_hold_moving_frames.saturating_add(1);
        }
        let hold_since = *self.unverified_since_ts.get_or_insert(ts);

        // Unlock potentially stale zoom span (e.g. city 180w left over from underground/city)
        // after sustained hold so subsequent SIFT/Sobel/layer probes evaluate both regimes.
        if self.anchor_hold_streak >= 3 {
            self.span_confirmed = false;
        }

        // Periodically run direct composite floor verification while held underground so
        // leaving a cave drops back to surface (G) even when SIFT/Sobel misses at the stale pose.
        if is_ug
            && self.anchor_hold_streak >= 3
            && (self.anchor_hold_streak.is_multiple_of(3) || self.direct_floor_streak > 0)
        {
            let cone_opt = if self.minimap_mode == MinimapMode::LockDirection {
                self.cone_mask_heading()
            } else {
                None
            };
            if self.verify_active_floor_composite_with_bgr(
                mm_gray,
                mm_bgr_opt,
                map_id,
                anchor_x,
                anchor_y,
                cone_opt,
                ts,
                false,
            ) {
                self.motion_fallback_frames = 0;
                self.consecutive_sift_misses = 0;
                self.clear_unverified_hold();
                self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                return Ok(self.build_pose(
                    ts,
                    false,
                    "layer_switch_composite",
                    Some(format!("layer_switch_{}", self.fsm.floor_name)),
                    true,
                    p_score,
                    0,
                ));
            }
        }

        // Try global relocation (throttled internally by global_next_allowed_ts) once held long
        // enough to suspect a genuine position mismatch rather than a brief low-texture patch.
        if self.anchor_hold_streak >= 4
            && let Some(glob_pose) = self.try_global_relocate(
                map_id,
                mm_gray,
                mm_bgr_opt,
                Some(kp_m),
                Some(des_m),
                mm_sz,
                ts,
                p_score,
                cone_excl,
                t_match_start,
            )
        {
            return Ok(glob_pose);
        }

        // Bounded hold: if minimap content keeps changing without any match for at least
        // `lost_timeout_seconds`, drop any latched underground floor and transition to Lost
        // instead of holding a stale low-confidence pose indefinitely.
        if self.anchor_hold_moving_frames >= 8
            && (ts - hold_since) >= self.config.lost_timeout_seconds
        {
            self.fsm.set_floor(false, None, "G");
            self.manual_floor_lock = None;
            self.span_confirmed = false;
            self.clear_phase_keyframe();
            self.clear_unverified_hold();
            self.fsm.force_lost(ts)?;
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(self.build_pose(
                ts,
                false,
                "anchor_hold_timeout",
                Some("anchor_hold_timeout".to_owned()),
                false,
                p_score,
                0,
            ));
        }

        self.fsm.touch_stationary(ts)?;
        self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
        Ok(self.build_pose(
            ts,
            false,
            "anchor_hold",
            Some("low_texture_hold".to_owned()),
            false,
            p_score,
            0,
        ))
    }

    pub fn step(
        &mut self,
        minimap: Option<FrameView<'_>>,
        now: Option<f64>,
        underground_overlay: Option<UndergroundOverlayInput<'_>>,
    ) -> CvResult<MinimapPose> {
        self.step_with_paimon(minimap, None, now, 1.0, underground_overlay)
    }

    pub fn step_array3(
        &mut self,
        minimap: Option<ArrayView3<'_, u8>>,
        now: Option<f64>,
        underground_overlay: Option<UndergroundOverlayInput<'_>>,
    ) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;
        self.pivot_offset_frac = (0.0, 0.0);
        match minimap {
            Some(arr) => {
                let gray = if arr.dim().2 == 1 {
                    arr.slice(s![.., .., 0]).to_owned()
                } else {
                    bgr_to_gray(arr)?
                };
                self.step_core(Some(gray.view()), Some(arr), 1.0, ts, underground_overlay)
            }
            None => self.step_core(None, None, 1.0, ts, underground_overlay),
        }
    }

    pub fn step_with_paimon(
        &mut self,
        minimap: Option<FrameView<'_>>,
        paimon_maybe: Option<FrameView<'_>>,
        now: Option<f64>,
        ui_scale: f64,
        underground_overlay: Option<UndergroundOverlayInput<'_>>,
    ) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;
        self.pivot_offset_frac = (0.0, 0.0);

        let pm_gray_opt = paimon_maybe.and_then(|v| frame_view_to_gray_or_bgr_gray(v).ok());
        let p_score = self.check_paimon(pm_gray_opt.as_ref().map(|a| a.view()), ui_scale);
        if p_score < self.config.paimon_thresh {
            if p_score < 0.25
                && let Some(mm) = minimap
                && is_strided_blank_or_flash_frame(mm)
            {
                self.long_pause_pending = true;
                self.relocate_tier2_left = 2;
            }
            return self.pause(Some(ts), "paimon_hidden", p_score);
        }

        let (mm_gray_opt, mm_bgr_owned) = match minimap {
            Some(view) => frame_view_to_gray_and_bgr_opt(view),
            None => (None, None),
        };
        self.step_core(
            mm_gray_opt.as_ref().map(|g| g.view()),
            mm_bgr_owned.as_ref().map(|b| b.view()),
            p_score,
            ts,
            underground_overlay,
        )
    }

    pub fn step_from_hud(
        &mut self,
        hud_tl: Option<FrameView<'_>>,
        frame_w: u32,
        frame_h: u32,
        now: Option<f64>,
        gamepad_mode: bool,
        underground_overlay: Option<UndergroundOverlayInput<'_>>,
    ) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;

        let Some(hud_view) = hud_tl else {
            return self.pause(Some(ts), "empty_hud", 0.0);
        };
        if hud_view.width == 0 || hud_view.height == 0 || hud_view.data.is_empty() {
            return self.pause(Some(ts), "empty_hud", 0.0);
        }

        if self.last_gamepad_hint != Some(gamepad_mode) {
            self.last_gamepad_hint = Some(gamepad_mode);
            if self.active_gamepad_hud != gamepad_mode {
                self.active_gamepad_hud = gamepad_mode;
                self.paimon_last_xy_1080 = None;
            }
            self.alt_layout_gate_streak = 0;
        }
        let mut cur_gp = self.active_gamepad_hud;
        let fsize = (frame_w, frame_h, cur_gp);
        if self.hud_frame_size != Some(fsize) {
            self.reset_layout_tracking_state(frame_w, frame_h, cur_gp);
            self.paimon_last_xy_1080 = None;
        }

        let mut lay = self.get_layout(frame_w, frame_h, cur_gp)?;
        let hud_hw = hud_view.width as usize;
        let hud_hh = hud_view.height as usize;

        let pm_res = self.check_paimon_for_mode(hud_view, &lay, cur_gp, true);
        let mut p_score = pm_res.score;
        let mut paimon_phys_xy = pm_res.phys_xy;

        // Case A (post-bootstrap): auto-detect Desktop <-> Gamepad HUD switches from Paimon ROI.
        if self.has_paimon_tpl && p_score < self.config.paimon_thresh {
            let should_probe_alt = self.paimon_missing_streak < PAIMON_MISSING_ALT_PROBE_INITIAL
                || self
                    .paimon_missing_streak
                    .is_multiple_of(PAIMON_MISSING_ALT_PROBE_PERIOD);
            if should_probe_alt {
                let alt_gp = !cur_gp;
                if let Ok(lay_alt) = self.get_layout(frame_w, frame_h, alt_gp)
                    && lay_alt.minimap_rect.x >= 0
                    && lay_alt.minimap_rect.y >= 0
                    && (lay_alt.minimap_rect.x + lay_alt.minimap_rect.width) <= hud_hw as i32
                    && (lay_alt.minimap_rect.y + lay_alt.minimap_rect.height) <= hud_hh as i32
                {
                    let alt_res = self.check_paimon_for_mode(hud_view, &lay_alt, alt_gp, false);
                    let lim_x = (45.0 * lay_alt.scale_ui).round_ties_even() as i32;
                    let lim_y = (25.0 * lay_alt.scale_ui).round_ties_even() as i32;
                    let pos_ok = alt_res.phys_xy.is_some_and(|(ax, ay)| {
                        (ax - lay_alt.paimon_rect.x).abs() <= lim_x
                            && (ay - lay_alt.paimon_rect.y).abs() <= lim_y
                    });
                    if alt_res.score >= self.config.paimon_thresh.max(0.62)
                        && alt_res.score >= p_score + 0.12
                        && pos_ok
                    {
                        self.reset_layout_tracking_state(frame_w, frame_h, alt_gp);
                        self.paimon_last_xy_1080 =
                            alt_res.sc_meta.map(|(lx, ly, um)| (lx, ly, alt_gp, um));
                        cur_gp = alt_gp;
                        lay = lay_alt;
                        p_score = alt_res.score;
                        paimon_phys_xy = alt_res.phys_xy;
                    }
                }
            }
            if p_score >= self.config.paimon_thresh {
                self.paimon_missing_streak = 0;
                self.paimon_hidden_live_streak = 0;
                self.paimon_hidden_live_since_ts = None;
            } else {
                self.paimon_missing_streak = self.paimon_missing_streak.saturating_add(1);
            }
        } else {
            self.paimon_missing_streak = 0;
            self.paimon_hidden_live_streak = 0;
            self.paimon_hidden_live_since_ts = None;
        }

        if self.has_paimon_tpl
            && p_score >= 0.72
            && !self.cal_locked
            && let Some((px_phys, py_phys)) = paimon_phys_xy
        {
            let raw_dx = px_phys - lay.paimon_rect.x;
            let raw_dy = py_phys - lay.paimon_rect.y;
            let lim_x = (45.0 * lay.scale_ui).round_ties_even() as i32;
            let lim_y = (25.0 * lay.scale_ui).round_ties_even() as i32;
            if raw_dx.abs() <= lim_x && raw_dy.abs() <= lim_y {
                self.cal_offset_samples.push((raw_dx, raw_dy));
                let dxs: Vec<i32> = self.cal_offset_samples.iter().map(|s| s.0).collect();
                let dys: Vec<i32> = self.cal_offset_samples.iter().map(|s| s.1).collect();
                self.cal_dx_px = median_i32_rounded(&dxs);
                self.cal_dy_px = median_i32_rounded(&dys);
                if self.cal_offset_samples.len() >= 3 {
                    self.cal_locked = true;
                }
            }
        }

        let mx = lay.minimap_rect.x;
        let my = lay.minimap_rect.y;
        let mw = lay.minimap_rect.width.max(0) as usize;
        let mh = lay.minimap_rect.height.max(0) as usize;
        let cx = (mx + self.cal_dx_px)
            .clamp(0, (hud_hw.saturating_sub(mw)) as i32) as usize;
        let cy = (my + self.cal_dy_px)
            .clamp(0, (hud_hh.saturating_sub(mh)) as i32) as usize;

        self.pivot_offset_frac = Self::compute_pivot_offset_frac(
            cur_gp,
            lay.scale_ui,
            lay.hud_inset_x_canvas(),
            (self.cal_dx_px, self.cal_dy_px),
            (cx, cy),
            (mw, mh),
        );

        let (mm_gray_opt, mm_bgr_opt) = crop_frame_view_gray_and_bgr(hud_view, cx, cy, mw, mh);

        if self.has_paimon_tpl && p_score < self.config.paimon_thresh {
            let is_blank = mm_gray_opt
                .as_ref()
                .is_some_and(|mg| is_strided_blank_or_flash_gray(mg.view()));
            if is_blank {
                self.long_pause_pending = true;
                self.relocate_tier2_left = 2;
                self.paimon_hidden_live_streak = 0;
                self.paimon_hidden_live_since_ts = None;
                return self.pause(Some(ts), "paimon_hidden", p_score);
            }
            let live_mm = mm_bgr_opt
                .as_ref()
                .is_some_and(|bgr| self.is_live_minimap_without_paimon(bgr.view()));
            if live_mm {
                let since = *self.paimon_hidden_live_since_ts.get_or_insert(ts);
                self.paimon_hidden_live_streak = self.paimon_hidden_live_streak.saturating_add(1);
                if self.paimon_hidden_live_streak < PAIMON_LESS_MIN_STREAK
                    || (ts - since) < PAIMON_LESS_MIN_DURATION_S
                {
                    return self.pause(Some(ts), "paimon_hidden", p_score);
                }
                // Sustained genuine minimap without Paimon icon (e.g., playable-Paimon quest UI):
                // fall through to step_core instead of staying stuck in paimon_pause.
            } else {
                self.paimon_hidden_live_streak = 0;
                self.paimon_hidden_live_since_ts = None;
                return self.pause(Some(ts), "paimon_hidden", p_score);
            }
        }

        let mut pose = self.step_core(
            mm_gray_opt.as_ref().map(|g| g.view()),
            mm_bgr_opt.as_ref().map(|b| b.view()),
            p_score,
            ts,
            underground_overlay,
        )?;

        // Case B (pre-bootstrap): probe alternate layout's minimap ring + centered cyan arrow.
        if !self.has_paimon_tpl {
            if self.fsm.state != TrackerState::Tracking && pose.state != TrackerState::Tracking {
                let cur_has_strong_arrow = mm_bgr_opt.as_ref().is_some_and(|b| {
                    let a = extract_player_arrow_360(b.view());
                    a.heading_deg.is_some() && a.confidence >= 0.55
                });
                let cur_cyan = mm_bgr_opt
                    .as_ref()
                    .map_or(0.0, |b| Self::center_cyan_arrow_frac(b.view()));
                let border_ok_for_switch = pose.match_method == "gate_rejected" || cur_cyan < 0.03;

                let alt_gp = !cur_gp;
                let mut alt_matched = None;
                if !cur_has_strong_arrow
                    && border_ok_for_switch
                    && let Ok(lay_alt) = self.get_layout(frame_w, frame_h, alt_gp)
                    && lay_alt.minimap_rect.x >= 0
                    && lay_alt.minimap_rect.y >= 0
                    && (lay_alt.minimap_rect.x + lay_alt.minimap_rect.width) <= hud_hw as i32
                    && (lay_alt.minimap_rect.y + lay_alt.minimap_rect.height) <= hud_hh as i32
                {
                    let amx = lay_alt.minimap_rect.x as usize;
                    let amy = lay_alt.minimap_rect.y as usize;
                    let amw = lay_alt.minimap_rect.width.max(0) as usize;
                    let amh = lay_alt.minimap_rect.height.max(0) as usize;
                    let (alt_gray_opt, alt_bgr_opt) =
                        crop_frame_view_gray_and_bgr(hud_view, amx, amy, amw, amh);
                    if let Some(ref alt_bgr) = alt_bgr_opt
                        && self.gate.check_border_stateless(alt_bgr.view()).0
                    {
                        let alt_arrow = extract_player_arrow_360(alt_bgr.view());
                        let alt_cyan = Self::center_cyan_arrow_frac(alt_bgr.view());
                        let alt_has_arrow = (alt_arrow.heading_deg.is_some()
                            && alt_arrow.confidence >= 0.55)
                            || ((0.06..=0.35).contains(&alt_cyan) && alt_cyan >= cur_cyan + 0.08);
                        if alt_has_arrow {
                            alt_matched = Some((lay_alt, amx, amy, amw, amh, alt_gray_opt, alt_bgr_opt));
                        }
                    }
                }
                if let Some((lay_alt, amx, amy, amw, amh, alt_gray_opt, alt_bgr_opt)) = alt_matched
                {
                    self.alt_layout_gate_streak = self.alt_layout_gate_streak.saturating_add(1);
                    if self.alt_layout_gate_streak >= 2 {
                        self.reset_layout_tracking_state(frame_w, frame_h, alt_gp);
                        lay = lay_alt;
                        self.pivot_offset_frac = Self::compute_pivot_offset_frac(
                            alt_gp,
                            lay.scale_ui,
                            lay.hud_inset_x_canvas(),
                            (0, 0),
                            (amx, amy),
                            (amw, amh),
                        );
                        pose = self.step_core(
                            alt_gray_opt.as_ref().map(|g| g.view()),
                            alt_bgr_opt.as_ref().map(|b| b.view()),
                            p_score,
                            ts,
                            underground_overlay,
                        )?;
                    }
                } else {
                    self.alt_layout_gate_streak = 0;
                }
            } else {
                self.alt_layout_gate_streak = 0;
            }
        }

        if !self.has_paimon_tpl && self.paimon_cache_path.is_some() {
            if pose.state == TrackerState::Tracking && pose.sift_inliers >= 12 {
                self.paimon_bootstrap_streak += 1;
                if self.paimon_bootstrap_streak >= 3
                    && let Some(hud_gray) = crop_frame_view_gray(hud_view, 0, 0, hud_hw, hud_hh)
                {
                    self.try_bootstrap_paimon(hud_gray.view(), &lay);
                }
            } else {
                self.paimon_bootstrap_streak = 0;
            }
        }
        Ok(pose)
    }

    pub fn step_from_hud_array3(
        &mut self,
        hud_tl: Option<ArrayView3<'_, u8>>,
        frame_w: u32,
        frame_h: u32,
        now: Option<f64>,
        gamepad_mode: bool,
        underground_overlay: Option<UndergroundOverlayInput<'_>>,
    ) -> CvResult<MinimapPose> {
        let Some(arr) = hud_tl else {
            return self.step_from_hud(None, frame_w, frame_h, now, gamepad_mode, underground_overlay);
        };
        let (h, w, c) = arr.dim();
        let format = match c {
            1 => PixelFormat::Gray8,
            3 => PixelFormat::Bgr8,
            4 => PixelFormat::Bgra8,
            _ => return self.pause(now, "empty_hud", 0.0),
        };
        let owned;
        let data = if let Some(s) = arr.as_slice() {
            s
        } else {
            owned = arr.as_standard_layout().into_owned();
            owned.as_slice().unwrap()
        };
        let fv = FrameView {
            width: w as u32,
            height: h as u32,
            stride: w * c,
            format,
            data,
        };
        self.step_from_hud(Some(fv), frame_w, frame_h, now, gamepad_mode, underground_overlay)
    }

    pub fn step_headings_only(
        &mut self,
        minimap: Option<FrameView<'_>>,
        now: Option<f64>,
    ) -> Option<MinimapPose> {
        let view = minimap?;
        if view.width == 0 || view.height == 0 || view.format == PixelFormat::Gray8 {
            return None;
        }
        if self.fsm.state != TrackerState::Tracking
            || self.pause_start_ts.is_some()
            || self.long_pause_pending
        {
            return None;
        }
        let arr = frame_view_to_bgr_preserving_alpha(view)?;
        self.step_headings_only_array3(Some(arr.view()), now)
    }

    pub fn step_headings_only_array3(
        &mut self,
        minimap: Option<ArrayView3<'_, u8>>,
        now: Option<f64>,
    ) -> Option<MinimapPose> {
        let arr = minimap?;
        let (h, w, c) = arr.dim();
        if h == 0 || w == 0 || (c != 3 && c != 4) {
            return None;
        }
        if self.fsm.state != TrackerState::Tracking
            || self.pause_start_ts.is_some()
            || self.long_pause_pending
        {
            return None;
        }
        let mut samples = Vec::with_capacity(((h / 6) + 1) * ((w / 6) + 1) * 3);
        for y in (0..h).step_by(6) {
            for x in (0..w).step_by(6) {
                samples.push(arr[[y, x, 0]]);
                samples.push(arr[[y, x, 1]]);
                samples.push(arr[[y, x, 2]]);
            }
        }
        let mean = mean_f64_u8(&samples);
        let std = std_f64_u8(&samples);
        if std < 8.0 || !(20.0..=240.0).contains(&mean) {
            return None;
        }
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;
        self.update_headings_from_color(Some(arr), f64::INFINITY, f64::INFINITY, f64::INFINITY, ts);
        Some(self.build_pose(ts, true, "heading_fast", None, false, 1.0, 0))
    }

    fn step_core(
        &mut self,
        mm_gray_opt: Option<ArrayView2<'_, u8>>,
        mm_bgr_opt: Option<ArrayView3<'_, u8>>,
        p_score: f64,
        ts: f64,
        underground_overlay: Option<UndergroundOverlayInput<'_>>,
    ) -> CvResult<MinimapPose> {
        self.last_match_ms = 0.0;
        if let Some(ps) = self.pause_start_ts {
            if (ts - ps) >= 1.2 {
                self.long_pause_pending = true;
                self.relocate_tier2_left = 2;
            }
            self.pause_start_ts = None;
        }

        // 1. Fast Gate + Cyan Arrow Rescue
        let mut gate_res = if let Some(bgr) = mm_bgr_opt {
            self.gate.check_array3(Some(bgr), false)
        } else {
            self.gate.check_gray(mm_gray_opt, false)
        };
        self.last_hdr_clipped = gate_res.hdr_clipped;
        if !gate_res.valid
            && gate_res.reason.as_deref() == Some("no_circular_minimap_border")
            && gate_res.inner_std >= self.config.gate_min_std
            && let Some(bgr) = mm_bgr_opt
        {
            let rescue = extract_player_arrow_360(bgr);
            if rescue.heading_deg.is_some() && rescue.confidence >= 0.55 {
                gate_res.valid = true;
                gate_res.stationary = gate_res.frame_diff < self.gate.stationary_diff;
                gate_res.reason = None;
            }
        }

        if !gate_res.valid {
            self.clear_phase_keyframe();
            self.cone_sector_ref = None;
            self.cone_sector_prev = None;
            self.cone_static_streak = 0;
            self.pending_body_heading = None;
            self.sift_interframe_budget = 0;
            self.zoom_alt_streak = 0;
            if self.config.hold_on_phase_exhausted
                && self.fsm.state == TrackerState::Tracking
                && self.fsm.x.is_some()
            {
                if gate_res.reason.as_deref() != Some("no_circular_minimap_border") {
                    self.gate.reset_keyframe();
                }
                self.fsm.touch_stationary(ts)?;
                return Ok(self.build_pose(
                    ts,
                    true,
                    "gate_hold",
                    gate_res.reason,
                    false,
                    p_score,
                    0,
                ));
            }
            self.gate.reset_keyframe();
            self.motion_fallback_frames = 0;
            let (_, _, reason) = self.fsm.update(
                &PoseMeasurement {
                    found: false,
                    reason: gate_res.reason,
                    ..PoseMeasurement::default()
                },
                ts,
            )?;
            return Ok(self.build_pose(
                ts,
                false,
                "gate_rejected",
                reason,
                false,
                p_score,
                0,
            ));
        }

        let mm_gray = mm_gray_opt.expect("valid gate implies non-empty minimap");
        if self.anchored_while_map_m_open {
            self.anchored_while_map_m_open = false;
            self.map_m_floor_grace_until_ts = Some(ts + 2.5);
        }

        // 2. Extract 360 headings
        self.update_headings_from_color(
            mm_bgr_opt,
            gate_res.frame_diff,
            gate_res.alpha_diff,
            gate_res.center_diff,
            ts,
        );

        // 3. Stationary fast-path skip
        let mut terrain_stationary = gate_res.stationary;
        let mut curr_sobel96_opt: Option<Array2<f32>> = None;
        if !terrain_stationary
            && !self.long_pause_pending
            && self.fsm.state == TrackerState::Tracking
            && self.fsm.x.is_some()
            && self.minimap_mode == MinimapMode::LockDirection
            && let Some(cone_h) = self.cone_mask_heading()
            && self.gate.camera_rotated_since_keyframe(cone_h, 4.0)
        {
            terrain_stationary =
                self.gate
                    .is_terrain_stationary_excluding_cones(Some(cone_h), 56.0, None);
        }
        if !terrain_stationary
            && !self.long_pause_pending
            && self.fsm.state == TrackerState::Tracking
            && self.fsm.x.is_some()
            && self.minimap_mode == MinimapMode::LockDirection
        {
            curr_sobel96_opt = MinimapGate::compute_sobel96(mm_gray);
            if let Some(ref s96) = curr_sobel96_opt
                && self
                    .gate
                    .is_terrain_stationary_sobel96(s96, self.cone_mask_heading())
            {
                terrain_stationary = true;
            }
        }

        let is_stationary_reprobe = terrain_stationary
            && !self.long_pause_pending
            && self.fsm.state == TrackerState::Tracking
            && self.fsm.x.is_some()
            && self.is_holding_unverified_pose()
            && (self.pending_layer_score > 0
                || self.direct_floor_streak > 0
                || self
                    .last_unverified_reprobe_ts
                    .is_none_or(|t0| (ts - t0) >= 0.40));
        if is_stationary_reprobe {
            self.last_unverified_reprobe_ts = Some(ts);
        }

        if terrain_stationary
            && !is_stationary_reprobe
            && !self.long_pause_pending
            && self.fsm.state == TrackerState::Tracking
            && self.fsm.x.is_some()
        {
            let just_settled = !self.stationary_settled;
            // One-shot settle on moving -> stationary transition: runs a single coarse-to-fine
            // Sobel match on the crisp static frame so residual moving lag is never frozen.
            if self.config.enable_stationary_settle
                && !self.stationary_settled
                && (self.has_paimon_tpl || self.paimon_cache_path.is_none())
                && self.span_confirmed
                && self.minimap_mode == MinimapMode::LockDirection
                && let (Some(map_id), Some(cur_x), Some(cur_y)) =
                    (self.fsm.map_id, self.fsm.x, self.fsm.y)
            {
                self.stationary_settled = true;
                let is_ug = self.fsm.is_underground;
                let floor_id = self.fsm.floor_id;
                let want_z0 =
                    self.config.enable_z0_city && !is_ug && self.confirmed_span_world < 195.0;
                let mut z_tier = if want_z0 { 0 } else { -1 };
                let mut cell_opt =
                    self.get_or_build_ref_cell(map_id, cur_x, cur_y, is_ug, floor_id, z_tier);
                if cell_opt.is_none() && z_tier == 0 {
                    z_tier = -1;
                    cell_opt =
                        self.get_or_build_ref_cell(map_id, cur_x, cur_y, is_ug, floor_id, -1);
                }
                if let Some(c_idx) = cell_opt {
                    let cone_excl = self.cone_mask_heading().unwrap_or(0.0);
                    if let Some((wx, wy, sc)) = self.match_sobel_fast_clean(
                        mm_gray,
                        mm_bgr_opt,
                        is_ug,
                        c_idx,
                        cur_x,
                        cur_y,
                        self.confirmed_span_world,
                        14.0,
                        0.0,
                        Some(cone_excl),
                    ) && sc >= self.config.interframe_sobel_min_corr
                        && (wx - cur_x).hypot(wy - cur_y) <= 12.0
                    {
                        let _ = self.fsm.settle_position(wx, wy, sc.clamp(0.0, 1.0), ts);
                        self.last_zoom_tier = z_tier;
                        self.motion_fallback_frames = 0;
                        self.clear_unverified_hold();
                        self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
                        let cam_for_kf = self.cone_mask_heading();
                        if let Some(bgr) = mm_bgr_opt {
                            self.gate
                                .commit_last_checked_keyframe_or_array3(bgr, cam_for_kf);
                        } else {
                            self.gate
                                .commit_last_checked_keyframe_or_gray(mm_gray, cam_for_kf);
                        }
                        self.gate.commit_keyframe_sobel96_from_gray(mm_gray);
                    }
                }
            }
            if gate_res.center_diff >= self.config.gate_cone_change_diff
                || gate_res.alpha_diff >= self.config.gate_cone_change_diff
            {
                if let Some(bgr) = mm_bgr_opt {
                    self.gate.commit_last_checked_heading_keyframe_or_array3(bgr);
                } else {
                    self.gate.commit_last_checked_heading_keyframe_or_gray(mm_gray);
                }
            }
            self.stationary_skips += 1;
            let mut floor_switched = false;
            if (just_settled
                || self.direct_floor_streak > 0
                || self.stationary_skips.is_multiple_of(15))
                && let (Some(map_id), Some(cur_x), Some(cur_y)) =
                    (self.fsm.map_id, self.fsm.x, self.fsm.y)
            {
                let cone_opt = if self.minimap_mode == MinimapMode::LockDirection {
                    self.cone_mask_heading()
                } else {
                    None
                };
                floor_switched = self.verify_active_floor_composite_with_bgr(
                    mm_gray,
                    mm_bgr_opt,
                    map_id,
                    cur_x,
                    cur_y,
                    cone_opt,
                    ts,
                    false,
                );
            }
            self.fsm.touch_stationary(ts)?;
            return Ok(self.build_pose(
                ts,
                !floor_switched,
                if floor_switched {
                    "layer_switch_composite"
                } else {
                    "stationary_skip"
                },
                if floor_switched {
                    Some(format!("layer_switch_{}", self.fsm.floor_name))
                } else {
                    None
                },
                floor_switched,
                p_score,
                0,
            ));
        }

        let cam_for_kf = self.cone_mask_heading();
        if let Some(bgr) = mm_bgr_opt {
            self.gate
                .commit_last_checked_keyframe_or_array3(bgr, cam_for_kf);
        } else {
            self.gate
                .commit_last_checked_keyframe_or_gray(mm_gray, cam_for_kf);
        }
        if let Some(s96) = curr_sobel96_opt {
            self.gate.commit_keyframe_sobel96(s96);
        } else {
            self.gate.commit_keyframe_sobel96_from_gray(mm_gray);
        }

        let cone_excl = if self.minimap_mode == MinimapMode::LockDirection {
            self.cone_mask_heading().unwrap_or(0.0)
        } else {
            0.0
        };

        // Cold-start anchor search
        if self.fsm.x.is_none() || self.fsm.y.is_none() || self.fsm.map_id.is_none() {
            if let (Some(loc), Some(bgr)) = (self.global_locator.as_ref(), mm_bgr_opt)
                && let Some((g_mid, g_wx, g_wy, g_conf)) = loc(bgr, self.fsm.map_id)
            {
                let meas = PoseMeasurement {
                    found: true,
                    map_id: Some(g_mid),
                    world_x: Some(g_wx),
                    world_y: Some(g_wy),
                    confidence: g_conf,
                    is_underground: self.fsm.is_underground,
                    floor_id: self.fsm.floor_id,
                    floor_name: self.fsm.floor_name.clone(),
                    match_method: "global".to_owned(),
                    reason: None,
                };
                let (acc, _, reason) = self.fsm.update(&meas, ts)?;
                if acc {
                    self.clear_unverified_hold();
                    self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((g_wx, g_wy)));
                } else {
                    self.clear_phase_keyframe();
                }
                return Ok(self.build_pose(ts, false, "global", reason, acc, p_score, 0));
            }
            let target_mid = self.fsm.map_id.unwrap_or(2);
            let mm_sz = mm_gray.dim().0.min(mm_gray.dim().1);
            if let Some(cold_pose) = self.try_global_relocate(
                target_mid,
                mm_gray,
                mm_bgr_opt,
                None,
                None,
                mm_sz,
                ts,
                p_score,
                cone_excl,
                Instant::now(),
            ) {
                self.matcher_calls += 1;
                return Ok(cold_pose);
            }
            self.seed_phase_keyframe_lazy(mm_gray, cone_excl, None);
            let (_, _, reason) = self.fsm.update(
                &PoseMeasurement {
                    found: false,
                    reason: Some("no_anchor".to_owned()),
                    ..PoseMeasurement::default()
                },
                ts,
            )?;
            return Ok(self.build_pose(ts, false, "none", reason, false, p_score, 0));
        }

        let t_match_start = Instant::now();
        self.matcher_calls += 1;
        let map_id = self.fsm.map_id.unwrap();
        let anchor_x = self.fsm.x.unwrap();
        let anchor_y = self.fsm.y.unwrap();
        let is_ug = self.fsm.is_underground;
        let floor_id = self.fsm.floor_id;

        // Underground without overlay provider: bounded odometry hold
        if is_ug && self.ug_provider.is_none() && underground_overlay.is_none() {
            self.ensure_phase_keyframe_ready();
            let curr_phase = self.prepare_phase_patch(mm_gray, Some(cone_excl));
            let phase_res = curr_phase
                .as_ref()
                .and_then(|cp| self.run_phase_correlate_fallback(cp.view()));
            if let Some(est) = phase_res {
                let step_d = (est.world_x - anchor_x).hypot(est.world_y - anchor_y);
                if step_d <= 18.0 {
                    let meas = PoseMeasurement {
                        found: true,
                        map_id: Some(map_id),
                        world_x: Some(est.world_x),
                        world_y: Some(est.world_y),
                        confidence: est.confidence,
                        is_underground: true,
                        floor_id,
                        floor_name: self.fsm.floor_name.clone(),
                        match_method: "motion".to_owned(),
                        reason: None,
                    };
                    let (acc, _, reason) = self.fsm.update(&meas, ts)?;
                    if acc
                        && est.should_promote
                        && let Some(cp) = curr_phase
                    {
                        self.promote_phase_keyframe(cp, est.world_x, est.world_y);
                    }
                    self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                    return Ok(self.build_pose(
                        ts,
                        false,
                        "underground_odometry",
                        reason,
                        false,
                        p_score,
                        0,
                    ));
                }
            } else if self.phase_keyframe_gray.is_none()
                && let Some(cp) = curr_phase
            {
                self.promote_phase_keyframe(cp, anchor_x, anchor_y);
            }
            self.fsm.touch_stationary(ts)?;
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(self.build_pose(
                ts,
                true,
                "underground_hold",
                None,
                false,
                p_score,
                0,
            ));
        }

        self.layer_probe_tick += 1;

        // 4B. Hybrid Inter-Frame Zero-Mean Sobel Fast Path (skipped while Paimon bootstrap is pending!)
        if self.config.enable_interframe_sobel
            && self.sift_interframe_budget > 0
            && (self.has_paimon_tpl || self.paimon_cache_path.is_none())
            && self.span_confirmed
            && self.minimap_mode == MinimapMode::LockDirection
            && !self.just_resumed_from_pause
            && !self.long_pause_pending
            && (self.consecutive_sift_misses == 0 || is_ug)
            && self.pending_layer_score == 0
        {
            let want_z0_fast =
                self.config.enable_z0_city && !is_ug && self.confirmed_span_world < 195.0;
            let mut z_tier_fast = if want_z0_fast { 0 } else { -1 };
            let mut cell_fast = self.get_or_build_ref_cell(
                map_id,
                anchor_x,
                anchor_y,
                is_ug,
                floor_id,
                z_tier_fast,
            );
            if cell_fast.is_none() && z_tier_fast == 0 {
                z_tier_fast = -1;
                cell_fast =
                    self.get_or_build_ref_cell(map_id, anchor_x, anchor_y, is_ug, floor_id, -1);
            }
            self.sift_interframe_budget -= 1;
            let fast_min_corr = if is_ug && self.consecutive_sift_misses >= 2 {
                self.config.interframe_sobel_min_corr.max(0.52)
            } else {
                self.config.interframe_sobel_min_corr
            };
            if let Some(cf_idx) = cell_fast {
                let fast_res = self.match_sobel_fast_clean(
                    mm_gray,
                    mm_bgr_opt,
                    is_ug,
                    cf_idx,
                    anchor_x,
                    anchor_y,
                    self.confirmed_span_world,
                    18.0,
                    0.0,
                    Some(cone_excl),
                );
                if let Some((wx, wy, sc)) = fast_res
                    && sc >= fast_min_corr
                    && (wx - anchor_x).hypot(wy - anchor_y) <= 24.0
                {
                    self.last_zoom_tier = z_tier_fast;
                    self.motion_fallback_frames = 0;
                    self.view_heading = self.camera_heading;
                    let meas = PoseMeasurement {
                        found: true,
                        map_id: Some(map_id),
                        world_x: Some(wx),
                        world_y: Some(wy),
                        confidence: sc.clamp(0.0, 1.0),
                        is_underground: is_ug,
                        floor_id,
                        floor_name: self.fsm.floor_name.clone(),
                        match_method: "hd_sobel_fast".to_owned(),
                        reason: None,
                    };
                    let (mut acc, _, reason) = self.fsm.update(&meas, ts)?;
                    if acc {
                        self.stationary_settled = false;
                        self.clear_unverified_hold();
                        self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
                    } else {
                        self.clear_phase_keyframe();
                    }
                    let probe_due = self.direct_floor_probe_tick.is_multiple_of(6);
                    self.direct_floor_probe_tick += 1;
                    if (probe_due
                        || self.direct_floor_streak > 0
                        || self.just_resumed_from_pause)
                        && self.verify_active_floor_composite_with_bgr(
                            mm_gray,
                            mm_bgr_opt,
                            map_id,
                            wx,
                            wy,
                            Some(cone_excl),
                            ts,
                            false,
                        )
                    {
                        acc = true;
                    }
                    self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                    return Ok(self.build_pose(
                        ts,
                        false,
                        "hd_sobel_fast",
                        reason,
                        acc,
                        p_score,
                        0,
                    ));
                }
            }
            self.sift_interframe_budget = 0;
        }

        // 5. Primary: Single-pass Local-Cell SIFT (128x128)
        let (kp_m, des_m, mm_sz) = self.extract_mm_sift(mm_gray, mm_bgr_opt, 128);
        let wide_search = self.just_resumed_from_pause || self.consecutive_sift_misses >= 2;
        let max_dist = if wide_search { 320.0 } else { 85.0 };
        let want_z0 = self.config.enable_z0_city
            && !is_ug
            && !wide_search
            && !self.long_pause_pending
            && self.span_confirmed
            && self.confirmed_span_world < 195.0;
        let mut z_tier = if want_z0 { 0 } else { -1 };
        let mut cell_opt =
            self.get_or_build_ref_cell(map_id, anchor_x, anchor_y, is_ug, floor_id, z_tier);
        if cell_opt.is_none() && z_tier == 0 {
            z_tier = -1;
            cell_opt = self.get_or_build_ref_cell(map_id, anchor_x, anchor_y, is_ug, floor_id, -1);
        }

        let mut sift_res = None;
        if let Some(c_idx) = cell_opt
            && let Some(cand) =
                self.match_sift_feats(&kp_m, &des_m, mm_sz, c_idx, anchor_x, anchor_y, max_dist)
        {
            let c_dist = (cand.0 - anchor_x).hypot(cand.1 - anchor_y);
            if c_dist <= 85.0 || (self.just_resumed_from_pause && cand.2 >= 7) || cand.2 >= 9 {
                let mut vetoed = false;
                if is_ug
                    && !self.just_resumed_from_pause
                    && c_dist > 20.0
                    && let Some(fid) = floor_id
                {
                    let cur_span = if self.span_confirmed {
                        self.confirmed_span_world
                    } else {
                        cand.3
                    };
                    let cur_rot = if self.minimap_mode == MinimapMode::FollowView {
                        self.map_rotation_deg
                    } else {
                        0.0
                    };
                    if let Some(cur_z) = self.eval_ug_composite_zncc(
                        mm_gray, map_id, fid, anchor_x, anchor_y, cur_span, cur_rot,
                    ) {
                        let cand_z = self.eval_ug_composite_zncc(
                            mm_gray, map_id, fid, cand.0, cand.1, cand.3, cand.4,
                        );
                        if cand_z.map_or(cur_z >= 0.30, |nz| cur_z >= nz + 0.10) {
                            vetoed = true;
                        }
                    }
                }
                if !vetoed {
                    sift_res = Some(cand);
                }
            }
        }

        if sift_res.is_none() && z_tier == 0 {
            z_tier = -1;
            if let Some(cell_n1) =
                self.get_or_build_ref_cell(map_id, anchor_x, anchor_y, is_ug, floor_id, -1)
            {
                cell_opt = Some(cell_n1);
                if let Some(cand) =
                    self.match_sift_feats(&kp_m, &des_m, mm_sz, cell_n1, anchor_x, anchor_y, max_dist)
                {
                    let c_dist = (cand.0 - anchor_x).hypot(cand.1 - anchor_y);
                    if c_dist <= 85.0 || cand.2 >= 9 {
                        sift_res = Some(cand);
                    }
                }
            }
        }

        self.last_zoom_tier = z_tier;

        // 5B. Automatic Surface <-> Underground floor switch probe
        let mut cell_cache_dirty = false;
        let cur_ninl = sift_res.map_or(0, |r| r.2);
        self.last_sift_inliers = cur_ninl;
        if sift_res.is_some() && cur_ninl >= 10 {
            self.pending_layer_key = None;
            self.pending_layer_score = 0;
        } else if self.ug_provider.is_some()
            && self.config.enable_auto_layer
            && (Self::should_probe_candidate_layers_step5b(
                sift_res.is_none(),
                cur_ninl,
                self.just_resumed_from_pause,
                self.pending_layer_score,
                self.consecutive_sift_misses,
                is_ug,
                self.motion_fallback_frames,
                self.layer_probe_tick,
            ) || (sift_res.is_none()
                && self.anchor_hold_streak >= 1
                && self.layer_probe_tick.is_multiple_of(2)))
        {
            cell_cache_dirty = true;
            if let Some(layer_pose) = self.probe_candidate_layers(
                &kp_m,
                &des_m,
                mm_sz,
                mm_gray,
                mm_bgr_opt,
                cone_excl,
                map_id,
                anchor_x,
                anchor_y,
                is_ug,
                floor_id,
                cur_ninl,
                max_dist,
                self.just_resumed_from_pause,
                ts,
                p_score,
            ) {
                self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                return Ok(layer_pose);
            }
        }

        // 5C. Tier-2 Post-Loading Neighbor Probing (+-380w)
        let mut tier2_reacquire = false;
        if sift_res.is_none() && self.long_pause_pending && self.relocate_tier2_left > 0 {
            self.relocate_tier2_left -= 1;
            cell_cache_dirty = true;
            if let Some(cand_t2) = self.probe_tier2_neighbors(
                &kp_m, &des_m, mm_sz, map_id, anchor_x, anchor_y, is_ug, floor_id,
            ) {
                sift_res = Some(cand_t2);
                tier2_reacquire = true;
            }
        }

        if let Some((wx, wy, ninl, span_w, theta_map)) = sift_res {
            let dist_from_anchor = (wx - anchor_x).hypot(wy - anchor_y);
            let was_resumed = self.just_resumed_from_pause;
            self.motion_fallback_frames = 0;
            self.consecutive_sift_misses = 0;
            self.just_resumed_from_pause = false;
            self.resume_frames_left = 0;
            self.long_pause_pending = false;
            self.relocate_tier2_left = 0;
            self.global_vote_bins.clear();
            self.global_vote_map_id = None;
            self.global_query_count = 0;
            self.global_consec_fails = 0;
            self.global_next_allowed_ts = 0.0;

            self.update_zoom_from_span(span_w);
            self.apply_rotation_mode(theta_map, ninl);

            if (was_resumed && dist_from_anchor > 55.0 && ninl >= 7) || tier2_reacquire {
                self.sift_interframe_budget = 0;
                self.stationary_settled = true;
                self.clear_unverified_hold();
                let fname = self.fsm.floor_name.clone();
                self.fsm
                    .set_anchor(map_id, wx, wy, ts, is_ug, floor_id, &fname)?;
                self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
                self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                return Ok(self.build_pose(
                    ts,
                    false,
                    if tier2_reacquire {
                        "hd_sift_tier2"
                    } else {
                        "hd_sift_reacquire"
                    },
                    Some(
                        if tier2_reacquire {
                            "tier2_reacquire"
                        } else {
                            "post_pause_reacquire"
                        }
                        .to_owned(),
                    ),
                    true,
                    p_score,
                    ninl,
                ));
            }

            let conf = (0.45 + 0.04 * ninl as f64).min(0.98);
            let meas = PoseMeasurement {
                found: true,
                map_id: Some(map_id),
                world_x: Some(wx),
                world_y: Some(wy),
                confidence: conf,
                is_underground: is_ug,
                floor_id,
                floor_name: self.fsm.floor_name.clone(),
                match_method: "hd_sift".to_owned(),
                reason: None,
            };
            let (acc, _, reason) = self.fsm.update(&meas, ts)?;
            if acc {
                self.stationary_settled = false;
                self.clear_unverified_hold();
                self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
            } else {
                self.clear_phase_keyframe();
            }
            let mut should_bc = acc && ninl >= self.config.broadcast_min_sift_inliers;
            let probe_due = self.direct_floor_probe_tick.is_multiple_of(6);
            self.direct_floor_probe_tick += 1;
            if (probe_due
                || self.direct_floor_streak > 0
                || was_resumed)
                && self.verify_active_floor_composite_with_bgr(
                    mm_gray,
                    mm_bgr_opt,
                    map_id,
                    wx,
                    wy,
                    Some(cone_excl),
                    ts,
                    false,
                )
            {
                should_bc = true;
            }
            if acc
                && ninl >= 10
                && self.minimap_mode == MinimapMode::LockDirection
                && self.span_confirmed
                && self.config.enable_interframe_sobel
            {
                self.sift_interframe_budget = self.config.interframe_sobel_k;
            } else {
                self.sift_interframe_budget = 0;
            }
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(self.build_pose(
                ts,
                false,
                "hd_sift",
                reason,
                should_bc,
                p_score,
                ninl,
            ));
        }

        self.sift_interframe_budget = 0;
        self.consecutive_sift_misses += 1;
        if self.resume_frames_left > 0 {
            self.resume_frames_left -= 1;
            if self.resume_frames_left == 0 {
                self.just_resumed_from_pause = false;
            }
        }

        // Re-resolve active cell index after 5B/5C: probe_candidate_layers and
        // probe_tier2_neighbors mutate self.cell_cache (LRU reorder/eviction),
        // leaving any earlier VecDeque index pointing at a probed candidate floor.
        if cell_cache_dirty && cell_opt.is_some() {
            cell_opt =
                self.get_or_build_ref_cell(map_id, anchor_x, anchor_y, is_ug, floor_id, z_tier);
        }

        // 5D. Safe Relocating Guard + Tier-3 Full-Teyvat Global Auto-Relocate
        if self.config.enable_relocating_guard && self.long_pause_pending {
            let mut strict_sobel_cand: Option<(f64, f64, f64, f64, f64)> = None;
            if let Some(c_idx) = cell_opt {
                let is_fv = self.minimap_mode == MinimapMode::FollowView;
                let pre_rot = if is_fv { -self.map_rotation_deg } else { 0.0 };
                let cone_h = if is_fv {
                    Some(0.0)
                } else {
                    self.cone_mask_heading()
                };
                if !is_ug {
                    let (probe_spans, n_spans) = if self.span_confirmed {
                        ([self.confirmed_span_world, 0.0], 1usize)
                    } else {
                        (
                            [
                                self.config.open_world_span_world,
                                self.config.city_span_world,
                            ],
                            2usize,
                        )
                    };
                    let mut cands: Vec<(f64, f64, f64, f64)> = Vec::with_capacity(n_spans);
                    for &p_span in &probe_spans[..n_spans] {
                        if let Some((wx, wy, sc)) = self.match_sobel_fast_clean(
                            mm_gray,
                            mm_bgr_opt,
                            false,
                            c_idx,
                            anchor_x,
                            anchor_y,
                            p_span,
                            24.0,
                            pre_rot,
                            cone_h,
                        ) {
                            cands.push((wx, wy, sc, p_span));
                        }
                    }
                    if let Some((best_idx, &(wx, wy, sc, p_span))) = cands
                        .iter()
                        .enumerate()
                        .max_by(|(_, a), (_, b)| a.2.total_cmp(&b.2))
                    {
                        let runner_up_sc = cands
                            .iter()
                            .enumerate()
                            .filter(|&(i, _)| i != best_idx)
                            .map(|(_, c)| c.2)
                            .max_by(f64::total_cmp);
                        if sc >= 0.58
                            && (self.span_confirmed
                                || runner_up_sc.is_none_or(|alt| sc - alt >= 0.10))
                        {
                            strict_sobel_cand = Some((wx, wy, sc, p_span, 10.0 + sc));
                        } else if p_span >= 240.0
                            && sc >= 0.46
                            && (self.span_confirmed
                                || runner_up_sc.is_none_or(|alt| sc - alt >= 0.15))
                            && let Some((fwx, fwy, fcorr, fmargin)) = self
                                .verify_surface_sobel_resume_peak(
                                    mm_gray, mm_bgr_opt, c_idx, anchor_x, anchor_y, p_span, 24.0,
                                    pre_rot, cone_h,
                                )
                            && fcorr >= 0.46
                            && fmargin >= 0.10
                            && (fwx - wx).hypot(fwy - wy) <= 10.0
                        {
                            strict_sobel_cand = Some((fwx, fwy, fcorr, p_span, 10.0 + fcorr));
                        }
                    }
                } else if let Some(fid) = floor_id {
                    let probe_spans: &[f64] = if self.span_confirmed {
                        &[self.confirmed_span_world]
                    } else {
                        &[180.0, 360.0]
                    };
                    let cone_mask_opt = if self.minimap_mode == MinimapMode::LockDirection {
                        self.cone_mask_heading()
                    } else {
                        None
                    };
                    let sobel_min_req = self.config.sobel_min_corr;
                    for direct_anchor in [false, true] {
                        if direct_anchor && strict_sobel_cand.is_some() {
                            break;
                        }
                        for &p_span in probe_spans {
                            let (wx, wy, sc, strict_gate) = if direct_anchor {
                                (anchor_x, anchor_y, 0.0_f64, true)
                            } else {
                                let Some((wx, wy, sc)) = self.match_sobel_fast_clean(
                                    mm_gray,
                                    mm_bgr_opt,
                                    true,
                                    c_idx,
                                    anchor_x,
                                    anchor_y,
                                    p_span,
                                    24.0,
                                    pre_rot,
                                    cone_h,
                                ) else {
                                    continue;
                                };
                                if sc < sobel_min_req {
                                    continue;
                                }
                                if self.span_confirmed && sc >= 0.58 {
                                    let rank = 10.0 + sc;
                                    if strict_sobel_cand.is_none_or(|b| rank > b.4) {
                                        strict_sobel_cand = Some((wx, wy, sc, p_span, rank));
                                    }
                                    continue;
                                }
                                (wx, wy, sc, false)
                            };
                            if let FloorScoreOutcome::Scored(ev) = self.score_ug_floor_at_span(
                                mm_gray,
                                mm_bgr_opt,
                                map_id,
                                fid,
                                wx,
                                wy,
                                p_span,
                                cone_mask_opt,
                            ) {
                                let passes = if strict_gate {
                                    ev.full_zncc >= 0.48
                                        && ev.in_zncc >= 0.45
                                        && ev.in_l1 <= 40.0
                                        && ev.score >= 0.20
                                } else {
                                    ev.full_zncc >= 0.45
                                        && ev.in_zncc >= 0.40
                                        && ev.in_l1 <= 45.0
                                        && ev.score >= 0.15
                                };
                                if passes && strict_sobel_cand.is_none_or(|b| ev.score > b.4) {
                                    let eff_sc = if direct_anchor {
                                        ev.full_zncc.clamp(0.45, 0.95)
                                    } else {
                                        sc
                                    };
                                    strict_sobel_cand = Some((wx, wy, eff_sc, p_span, ev.score));
                                }
                            }
                        }
                    }
                }
            }

            if let Some((wx, wy, sc, matched_span, _)) = strict_sobel_cand {
                self.long_pause_pending = false;
                self.relocate_tier2_left = 0;
                self.just_resumed_from_pause = false;
                self.motion_fallback_frames = 0;
                self.global_vote_bins.clear();
                self.global_vote_map_id = None;
                self.global_query_count = 0;
                self.global_consec_fails = 0;
                self.global_next_allowed_ts = 0.0;
                if !self.span_confirmed {
                    self.update_zoom_from_span(matched_span);
                }
                let meas = PoseMeasurement {
                    found: true,
                    map_id: Some(map_id),
                    world_x: Some(wx),
                    world_y: Some(wy),
                    confidence: sc.min(1.0),
                    is_underground: is_ug,
                    floor_id,
                    floor_name: self.fsm.floor_name.clone(),
                    match_method: "hd_sobel_resume".to_owned(),
                    reason: None,
                };
                let (acc, _, reason) = self.fsm.update(&meas, ts)?;
                if acc {
                    self.stationary_settled = false;
                    self.clear_unverified_hold();
                    self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
                } else {
                    self.clear_phase_keyframe();
                }
                self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                return Ok(self.build_pose(ts, false, "hd_sobel", reason, acc, p_score, 0));
            }

            if let Some(glob_pose) = self.try_global_relocate(
                map_id,
                mm_gray,
                mm_bgr_opt,
                Some(&kp_m),
                Some(&des_m),
                mm_sz,
                ts,
                p_score,
                cone_excl,
                t_match_start,
            ) {
                return Ok(glob_pose);
            }

            self.clear_phase_keyframe();
            self.fsm.touch_stationary(ts)?;
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(self.build_pose(
                ts,
                false,
                "relocating_hold",
                Some("teleport_relocating_hold".to_owned()),
                false,
                p_score,
                0,
            ));
        }

        // 6. Secondary Fallback: Fast Zero-Mean Sobel
        // Underground pure-overlay Sobel maps carry strong artificial alpha-boundary cliffs;
        // after 2+ consecutive SIFT misses, require either high Sobel (>= 0.58) or
        // photometric verification via eval_ug_composite_zncc so sparse caves still track
        // smoothly (e.g. 0.38..0.57) while rejecting weak false alpha-cliff locks.
        let ug_strict_sobel = is_ug && self.consecutive_sift_misses >= 2;
        let sobel_search_rad = if ug_strict_sobel { 24.0 } else { 42.0 };
        let sobel_min_req = self.config.sobel_min_corr;
        let mut sobel_res: Option<(f64, f64, f64, f64)> = None;
        if let Some(c_idx) = cell_opt {
            let probe_spans: &[f64] = if self.span_confirmed {
                &[self.confirmed_span_world]
            } else {
                &[180.0, 360.0]
            };
            let is_fv = self.minimap_mode == MinimapMode::FollowView;
            let pre_rot = if is_fv { -self.map_rotation_deg } else { 0.0 };
            let cone_h = if is_fv {
                Some(0.0)
            } else {
                self.cone_mask_heading()
            };
            for &p_span in probe_spans {
                if let Some((wx, wy, sc)) = self.match_sobel_fast_clean(
                    mm_gray,
                    mm_bgr_opt,
                    is_ug,
                    c_idx,
                    anchor_x,
                    anchor_y,
                    p_span,
                    sobel_search_rad,
                    pre_rot,
                    cone_h,
                ) && sobel_res.is_none_or(|b| sc > b.2)
                {
                    sobel_res = Some((wx, wy, sc, p_span));
                }
            }
        }
        let sobel_accepted = if let Some((wx, wy, sc, matched_span)) = sobel_res
            && sc >= sobel_min_req
        {
            if !ug_strict_sobel || sc >= self.config.sobel_min_corr.max(0.58) {
                true
            } else if let Some(fid) = floor_id {
                let eval_rot = if self.minimap_mode == MinimapMode::FollowView {
                    self.map_rotation_deg
                } else {
                    0.0
                };
                match self.eval_ug_composite_zncc(
                    mm_gray,
                    map_id,
                    fid,
                    wx,
                    wy,
                    matched_span,
                    eval_rot,
                ) {
                    Some(cand_z) if cand_z >= 0.45 => {
                        if (wx - anchor_x).hypot(wy - anchor_y) > 8.0 {
                            let cur_span = if self.span_confirmed {
                                self.confirmed_span_world
                            } else {
                                matched_span
                            };
                            self.eval_ug_composite_zncc(
                                mm_gray,
                                map_id,
                                fid,
                                anchor_x,
                                anchor_y,
                                cur_span,
                                eval_rot,
                            )
                            .is_none_or(|cz| cz < cand_z + 0.08)
                        } else {
                            true
                        }
                    }
                    _ => false,
                }
            } else {
                false
            }
        } else {
            false
        };
        if sobel_accepted && let Some((wx, wy, sc, matched_span)) = sobel_res {
            if !self.span_confirmed {
                self.confirmed_span_world = matched_span;
            }
            self.motion_fallback_frames = 0;
            self.view_heading = if self.minimap_mode == MinimapMode::FollowView {
                Some(wrap_angle_360(-self.map_rotation_deg))
            } else {
                self.camera_heading
            };
            let meas = PoseMeasurement {
                found: true,
                map_id: Some(map_id),
                world_x: Some(wx),
                world_y: Some(wy),
                confidence: sc.clamp(0.0, 1.0),
                is_underground: is_ug,
                floor_id,
                floor_name: self.fsm.floor_name.clone(),
                match_method: "hd_sobel".to_owned(),
                reason: None,
            };
            let (acc, _, reason) = self.fsm.update(&meas, ts)?;
            if acc {
                self.stationary_settled = false;
                self.clear_unverified_hold();
                self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
            } else {
                self.clear_phase_keyframe();
            }
            let mut should_bc = acc && sc >= self.config.broadcast_min_sobel_corr;
            let probe_due = self.direct_floor_probe_tick.is_multiple_of(6);
            self.direct_floor_probe_tick += 1;
            if (probe_due
                || self.direct_floor_streak > 0
                || self.just_resumed_from_pause)
                && self.verify_active_floor_composite_with_bgr(
                    mm_gray,
                    mm_bgr_opt,
                    map_id,
                    wx,
                    wy,
                    Some(cone_excl),
                    ts,
                    false,
                )
            {
                should_bc = true;
            }
            if is_ug
                && acc
                && sc >= 0.52
                && self.minimap_mode == MinimapMode::LockDirection
                && self.span_confirmed
                && self.config.enable_interframe_sobel
                && !self.just_resumed_from_pause
                && !self.long_pause_pending
                && self.pending_layer_score == 0
            {
                self.sift_interframe_budget = 1;
            }
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(self.build_pose(
                ts,
                false,
                "hd_sobel",
                reason,
                should_bc,
                p_score,
                0,
            ));
        }

        // 6B. Legacy z=-2 Annulus / ORB fallback
        if !is_ug {
            let (l_wx_opt, l_wy_opt, l_corr, l_method, zoom_pending) =
                self.legacy_annulus_or_orb_match(mm_gray, map_id, anchor_x, anchor_y);
            let mut l_accepted = false;
            if let (Some(l_wx), Some(l_wy)) = (l_wx_opt, l_wy_opt)
                && l_corr >= self.config.template_min_corr
                && (l_corr >= 0.65 || (l_wx - anchor_x).hypot(l_wy - anchor_y) <= 45.0)
            {
                l_accepted = true;
                if l_method == "annulus_template"
                    && (l_wx - anchor_x).hypot(l_wy - anchor_y) > 15.0
                    && let Some(c_idx) = cell_opt
                {
                    let verify_span = if self.span_confirmed {
                        self.confirmed_span_world
                    } else {
                        self.span_for_regime(self.zoom_regime)
                    };
                    let is_fv = self.minimap_mode == MinimapMode::FollowView;
                    let pre_rot = if is_fv { -self.map_rotation_deg } else { 0.0 };
                    let cone_h = if is_fv {
                        Some(0.0)
                    } else {
                        self.cone_mask_heading()
                    };
                    l_accepted = matches!(
                        self.match_sobel_fast_clean(
                            mm_gray,
                            mm_bgr_opt,
                            false,
                            c_idx,
                            l_wx,
                            l_wy,
                            verify_span,
                            8.0,
                            pre_rot,
                            cone_h,
                        ),
                        Some((_, _, sc)) if sc >= 0.30
                    );
                }
            }
            if l_accepted
                && let (Some(l_wx), Some(l_wy)) = (l_wx_opt, l_wy_opt)
            {
                self.motion_fallback_frames = 0;
                let meas = PoseMeasurement {
                    found: true,
                    map_id: Some(map_id),
                    world_x: Some(l_wx),
                    world_y: Some(l_wy),
                    confidence: l_corr.clamp(0.0, 1.0),
                    is_underground: is_ug,
                    floor_id,
                    floor_name: self.fsm.floor_name.clone(),
                    match_method: l_method.clone(),
                    reason: None,
                };
                let (acc, _, reason) = self.fsm.update(&meas, ts)?;
                if acc {
                    self.stationary_settled = false;
                    self.clear_unverified_hold();
                    self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((l_wx, l_wy)));
                } else {
                    self.clear_phase_keyframe();
                }
                self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                return Ok(self.build_pose(ts, false, &l_method, reason, acc, p_score, 0));
            }
            if zoom_pending && l_corr < self.config.template_min_corr {
                let (_, _, reason) = self.fsm.update(
                    &PoseMeasurement {
                        found: false,
                        reason: Some("zoom_switch_pending".to_owned()),
                        ..PoseMeasurement::default()
                    },
                    ts,
                )?;
                if self.fsm.state == TrackerState::Lost {
                    self.clear_phase_keyframe();
                    self.clear_unverified_hold();
                } else {
                    self.seed_phase_keyframe_lazy(mm_gray, cone_excl, None);
                }
                self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                return Ok(self.build_pose(
                    ts,
                    false,
                    "zoom_switch_pending",
                    reason,
                    false,
                    p_score,
                    0,
                ));
            }
        }

        // 7. Bounded Dual-Space Keyframe phaseCorrelate fallback + Peak Veto
        if self.pending_layer_score > 0 && cur_ninl == 0 {
            self.clear_phase_keyframe();
            self.anchor_hold_streak = self.anchor_hold_streak.saturating_add(1);
            if !is_stationary_reprobe {
                self.anchor_hold_moving_frames = self.anchor_hold_moving_frames.saturating_add(1);
            }
            self.unverified_since_ts.get_or_insert(ts);
            self.fsm.touch_stationary(ts)?;
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(self.build_pose(
                ts,
                false,
                "anchor_hold",
                Some("pending_layer_hold".to_owned()),
                false,
                p_score,
                0,
            ));
        }

        self.ensure_phase_keyframe_ready();
        let curr_phase = self.prepare_phase_patch(mm_gray, Some(cone_excl));

        if is_ug
            && self.motion_fallback_frames >= self.config.max_phase_fallback_frames
            && let Some(fid) = floor_id
        {
            let span_w = if self.span_confirmed {
                self.confirmed_span_world
            } else {
                self.span_for_regime(self.zoom_regime)
            };
            let cone_mask_opt = if self.minimap_mode == MinimapMode::LockDirection {
                self.cone_mask_heading()
            } else {
                None
            };
            if let FloorScoreOutcome::Scored(ev) = self.score_ug_floor_at_span(
                mm_gray,
                mm_bgr_opt,
                map_id,
                fid,
                anchor_x,
                anchor_y,
                span_w,
                cone_mask_opt,
            ) && ev.full_zncc >= 0.48
                && ev.in_zncc >= 0.45
                && ev.in_l1 <= 40.0
                && ev.score >= 0.20
            {
                self.motion_fallback_frames = 0;
            }
        }

        if self.motion_fallback_frames >= self.config.max_phase_fallback_frames {
            self.clear_phase_keyframe();
            self.prev_mm_gray_for_phase = Some(mm_gray.to_owned());
            self.prev_cone_excl_for_phase = Some(cone_excl);
            if self.config.hold_on_phase_exhausted {
                return self.handle_anchor_hold(
                    map_id,
                    anchor_x,
                    anchor_y,
                    is_ug,
                    mm_gray,
                    mm_bgr_opt,
                    &kp_m,
                    &des_m,
                    mm_sz,
                    cone_excl,
                    ts,
                    p_score,
                    is_stationary_reprobe,
                    t_match_start,
                );
            }
            self.manual_floor_lock = None;
            self.clear_unverified_hold();
            self.fsm.force_lost(ts)?;
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(self.build_pose(
                ts,
                false,
                "phase_budget_exhausted",
                Some("motion_fallback_budget_exceeded".to_owned()),
                false,
                p_score,
                0,
            ));
        }

        let phase_res = curr_phase
            .as_ref()
            .and_then(|cp| self.run_phase_correlate_fallback(cp.view()));

        let match_method: String;
        let reason: Option<String>;
        if let Some(est) = phase_res {
            self.motion_fallback_frames += 1;
            self.unverified_since_ts.get_or_insert(ts);
            match_method = "motion".to_owned();
            let meas = PoseMeasurement {
                found: true,
                map_id: Some(map_id),
                world_x: Some(est.world_x),
                world_y: Some(est.world_y),
                confidence: est.confidence,
                is_underground: is_ug,
                floor_id,
                floor_name: self.fsm.floor_name.clone(),
                match_method: "motion".to_owned(),
                reason: None,
            };
            let (acc, _, rsn) = self.fsm.update(&meas, ts)?;
            if acc {
                self.stationary_settled = false;
                if est.should_promote
                    && let Some(cp) = curr_phase
                {
                    self.promote_phase_keyframe(cp, est.world_x, est.world_y);
                }
                let cone_opt = if self.minimap_mode == MinimapMode::LockDirection {
                    self.cone_mask_heading()
                } else {
                    None
                };
                if is_ug
                    && (self.motion_fallback_frames.is_multiple_of(3)
                        || self.direct_floor_streak > 0)
                    && self.verify_active_floor_composite_with_bgr(
                        mm_gray,
                        mm_bgr_opt,
                        map_id,
                        est.world_x,
                        est.world_y,
                        cone_opt,
                        ts,
                        false,
                    )
                {
                    self.motion_fallback_frames = 0;
                    self.consecutive_sift_misses = 0;
                    self.clear_unverified_hold();
                    self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                    return Ok(self.build_pose(
                        ts,
                        false,
                        "layer_switch_composite",
                        Some(format!("layer_switch_{}", self.fsm.floor_name)),
                        true,
                        p_score,
                        0,
                    ));
                }
            }
            reason = rsn;
        } else {
            // Seed keyframe only when none exists yet; never overwrite a valid keyframe with a
            // peak-vetoed frame so the anchor remains uncorrupted.
            if self.phase_keyframe_gray.is_none()
                && let Some(cp) = curr_phase
            {
                self.promote_phase_keyframe(cp, anchor_x, anchor_y);
            }
            if self.config.hold_on_phase_exhausted
                && self.fsm.state == TrackerState::Tracking
                && self.fsm.x.is_some()
            {
                return self.handle_anchor_hold(
                    map_id,
                    anchor_x,
                    anchor_y,
                    is_ug,
                    mm_gray,
                    mm_bgr_opt,
                    &kp_m,
                    &des_m,
                    mm_sz,
                    cone_excl,
                    ts,
                    p_score,
                    is_stationary_reprobe,
                    t_match_start,
                );
            } else {
                match_method = "none".to_owned();
                (_, _, reason) = self.fsm.update(
                    &PoseMeasurement {
                        found: false,
                        reason: Some("template_and_phase_failed".to_owned()),
                        ..PoseMeasurement::default()
                    },
                    ts,
                )?;
                if self.fsm.state == TrackerState::Lost {
                    self.clear_phase_keyframe();
                    self.clear_unverified_hold();
                }
            }
        }

        // 8. Optional explicit multi-layer floor comparison
        if let Some(ug_in) = underground_overlay
            && self.fsm.state == TrackerState::Tracking
            && let (Some(fx), Some(fy), Some(fmid)) = (self.fsm.x, self.fsm.y, self.fsm.map_id)
        {
            let span_w = if self.span_confirmed {
                self.confirmed_span_world
            } else {
                self.span_for_regime(self.zoom_regime)
            };
            let half_e = 0.5 * span_w;
            let cmp_ppu = 0.5;
            let (surf_p, _) = self.tile_cache.extract_local_patch(fmid, fx, fy, half_e, cmp_ppu);
            let (ug_p, _) = self.tile_cache.extract_underground_patch(
                Some(ug_in.image),
                &ug_in.bounds,
                fx,
                fy,
                half_e,
                cmp_ppu,
                None,
            );
            if let (Some(sp), Some(up)) = (surf_p, ug_p) {
                self.compare_surface_vs_underground_gray(
                    mm_gray,
                    Some(sp.view()),
                    Some(up.view()),
                    ug_in.floor_id,
                    ug_in.floor_name,
                    Some(cmp_ppu),
                    true,
                );
            }
        }

        self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
        Ok(self.build_pose(ts, false, &match_method, reason, false, p_score, 0))
    }
}

fn frame_view_to_gray_or_bgr_gray(view: FrameView<'_>) -> CvResult<Array2<u8>> {
    crate::ops::color::frame_view_to_gray_array(view)
}

fn frame_view_to_bgr_preserving_alpha(view: FrameView<'_>) -> Option<Array3<u8>> {
    match view.format {
        PixelFormat::Gray8 => None,
        PixelFormat::Bgr8 | PixelFormat::Bgra8 => frame_view_to_array3(view).ok(),
        PixelFormat::Rgba8 => {
            let arr = frame_view_to_array3(view).ok()?;
            crate::ops::color::swap_rb(arr.view()).ok()
        }
    }
}

fn frame_view_to_gray_and_bgr_opt(view: FrameView<'_>) -> (Option<Array2<u8>>, Option<Array3<u8>>) {
    if view.width == 0 || view.height == 0 || view.data.is_empty() {
        return (None, None);
    }
    match view.format {
        PixelFormat::Gray8 => (frame_view_to_gray_or_bgr_gray(view).ok(), None),
        PixelFormat::Bgr8 | PixelFormat::Bgra8 | PixelFormat::Rgba8 => {
            let Some(bgr) = frame_view_to_bgr_preserving_alpha(view) else {
                return (None, None);
            };
            let gray = bgr_to_gray(bgr.view()).ok();
            (gray, Some(bgr))
        }
    }
}

fn crop_frame_view_gray(
    view: FrameView<'_>,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
) -> Option<Array2<u8>> {
    let vw = view.width as usize;
    let vh = view.height as usize;
    let x1 = vw.min(x0 + w);
    let y1 = vh.min(y0 + h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let ch = view.format.channels();
    if view.stride < vw * ch || view.data.len() < (vh - 1) * view.stride + vw * ch {
        return None;
    }
    let cw = x1 - x0;
    let ch_h = y1 - y0;
    let mut out = Array2::<u8>::zeros((ch_h, cw));
    let out_slice = out.as_slice_mut().expect("contiguous");
    match view.format {
        PixelFormat::Gray8 => {
            for dy in 0..ch_h {
                let row = &view.data[(y0 + dy) * view.stride..];
                out_slice[dy * cw..(dy + 1) * cw].copy_from_slice(&row[x0..x1]);
            }
        }
        PixelFormat::Bgr8 => {
            for dy in 0..ch_h {
                let base = (y0 + dy) * view.stride;
                let src_row = &view.data[base + x0 * 3..base + x1 * 3];
                let dst_row = &mut out_slice[dy * cw..(dy + 1) * cw];
                for (d, px) in dst_row.iter_mut().zip(src_row.as_chunks::<3>().0) {
                    *d = bgr_px_to_gray(px[0], px[1], px[2]);
                }
            }
        }
        PixelFormat::Bgra8 => {
            for dy in 0..ch_h {
                let base = (y0 + dy) * view.stride;
                let src_row = &view.data[base + x0 * 4..base + x1 * 4];
                let dst_row = &mut out_slice[dy * cw..(dy + 1) * cw];
                for (d, px) in dst_row.iter_mut().zip(src_row.as_chunks::<4>().0) {
                    *d = bgr_px_to_gray(px[0], px[1], px[2]);
                }
            }
        }
        PixelFormat::Rgba8 => {
            for dy in 0..ch_h {
                let base = (y0 + dy) * view.stride;
                let src_row = &view.data[base + x0 * 4..base + x1 * 4];
                let dst_row = &mut out_slice[dy * cw..(dy + 1) * cw];
                for (d, px) in dst_row.iter_mut().zip(src_row.as_chunks::<4>().0) {
                    *d = bgr_px_to_gray(px[2], px[1], px[0]);
                }
            }
        }
    }
    Some(out)
}

fn crop_frame_view_gray_and_bgr(
    view: FrameView<'_>,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
) -> (Option<Array2<u8>>, Option<Array3<u8>>) {
    let vw = view.width as usize;
    let vh = view.height as usize;
    let x1 = vw.min(x0 + w);
    let y1 = vh.min(y0 + h);
    if x1 <= x0 || y1 <= y0 {
        return (None, None);
    }
    let ch = view.format.channels();
    if view.stride < vw * ch || view.data.len() < (vh - 1) * view.stride + vw * ch {
        return (None, None);
    }
    if view.format == PixelFormat::Gray8 {
        return (crop_frame_view_gray(view, x0, y0, w, h), None);
    }
    let cw = x1 - x0;
    let ch_h = y1 - y0;
    let out_c = if ch == 4 { 4 } else { 3 };
    let mut bgr = Array3::<u8>::zeros((ch_h, cw, out_c));
    let mut gray = Array2::<u8>::zeros((ch_h, cw));
    let bgr_slice = bgr.as_slice_mut().expect("contiguous");
    let gray_slice = gray.as_slice_mut().expect("contiguous");
    match view.format {
        PixelFormat::Bgr8 => {
            for dy in 0..ch_h {
                let base = (y0 + dy) * view.stride;
                let src_row = &view.data[base + x0 * 3..base + x1 * 3];
                bgr_slice[dy * cw * 3..(dy + 1) * cw * 3].copy_from_slice(src_row);
                let g_dst = &mut gray_slice[dy * cw..(dy + 1) * cw];
                for (d, px) in g_dst.iter_mut().zip(src_row.as_chunks::<3>().0) {
                    *d = bgr_px_to_gray(px[0], px[1], px[2]);
                }
            }
        }
        PixelFormat::Bgra8 => {
            for dy in 0..ch_h {
                let base = (y0 + dy) * view.stride;
                let src_row = &view.data[base + x0 * 4..base + x1 * 4];
                bgr_slice[dy * cw * 4..(dy + 1) * cw * 4].copy_from_slice(src_row);
                let g_dst = &mut gray_slice[dy * cw..(dy + 1) * cw];
                for (d, px) in g_dst.iter_mut().zip(src_row.as_chunks::<4>().0) {
                    *d = bgr_px_to_gray(px[0], px[1], px[2]);
                }
            }
        }
        PixelFormat::Rgba8 => {
            for dy in 0..ch_h {
                let base = (y0 + dy) * view.stride;
                let src_row = &view.data[base + x0 * 4..base + x1 * 4];
                let b_dst = &mut bgr_slice[dy * cw * 4..(dy + 1) * cw * 4];
                let g_dst = &mut gray_slice[dy * cw..(dy + 1) * cw];
                for ((dst_px, gd), src_px) in b_dst
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(g_dst.iter_mut())
                    .zip(src_row.as_chunks::<4>().0)
                {
                    let r = src_px[0];
                    let g = src_px[1];
                    let b = src_px[2];
                    dst_px[0] = b;
                    dst_px[1] = g;
                    dst_px[2] = r;
                    dst_px[3] = src_px[3];
                    *gd = bgr_px_to_gray(b, g, r);
                }
            }
        }
        PixelFormat::Gray8 => unreachable!(),
    }
    (Some(gray), Some(bgr))
}

fn is_strided_blank_or_flash_gray(gray: ArrayView2<'_, u8>) -> bool {
    let (h, w) = gray.dim();
    let mut vals = Vec::with_capacity(((h / 4) + 1) * ((w / 4) + 1));
    for y in (0..h).step_by(4) {
        for x in (0..w).step_by(4) {
            vals.push(gray[[y, x]]);
        }
    }
    let std = std_f64_u8(&vals);
    let mean = mean_f64_u8(&vals);
    std < 12.0 || !(22.0..=238.0).contains(&mean)
}

fn is_strided_blank_or_flash_frame(view: FrameView<'_>) -> bool {
    let w = view.width as usize;
    let h = view.height as usize;
    let ch = view.format.channels();
    if w == 0 || h == 0 || view.stride < w * ch || view.data.len() < (h - 1) * view.stride + w * ch
    {
        return false;
    }
    let mut vals = Vec::with_capacity(((h / 4) + 1) * ((w / 4) + 1) * ch);
    for y in (0..h).step_by(4) {
        let row = &view.data[y * view.stride..];
        for x in (0..w).step_by(4) {
            for c in 0..ch {
                vals.push(row[x * ch + c]);
            }
        }
    }
    let std = std_f64_u8(&vals);
    let mean = mean_f64_u8(&vals);
    std < 12.0 || !(22.0..=238.0).contains(&mean)
}

// ---------------------------------------------------------------------------
// Exponential Backoff Scheduler & Single-Owner Daemon Worker
// ---------------------------------------------------------------------------
#[derive(Debug, Clone)]
pub struct LocalizationScheduler {
    pub tracking_interval: f64,
    pub lost_base_interval: f64,
    pub lost_max_interval: f64,
    pub backoff_factor: f64,
    last_run_at: Option<f64>,
    consecutive_misses: usize,
}

impl Default for LocalizationScheduler {
    fn default() -> Self {
        Self::new(0.10, 0.25, 2.0, 1.45)
    }
}

impl LocalizationScheduler {
    pub fn new(
        tracking_interval: f64,
        lost_base_interval: f64,
        lost_max_interval: f64,
        backoff_factor: f64,
    ) -> Self {
        Self {
            tracking_interval,
            lost_base_interval,
            lost_max_interval,
            backoff_factor,
            last_run_at: None,
            consecutive_misses: 0,
        }
    }

    #[inline]
    pub fn consecutive_misses(&self) -> usize {
        self.consecutive_misses
    }

    pub fn interval_for(&self, state: TrackerState) -> f64 {
        if state == TrackerState::Tracking {
            return self.tracking_interval;
        }
        let exp = self.consecutive_misses.min(8) as i32;
        let backoff = self.lost_base_interval * self.backoff_factor.powi(exp);
        backoff.min(self.lost_max_interval)
    }

    pub fn due(&self, now: f64, state: TrackerState) -> bool {
        self.last_run_at
            .is_none_or(|t| (now - t + 1e-9) >= self.interval_for(state))
    }

    pub fn mark_run(&mut self, now: f64) {
        self.last_run_at = Some(now);
    }

    pub fn observe_result(&mut self, found: bool, state: TrackerState) {
        if found || state == TrackerState::Tracking {
            self.consecutive_misses = 0;
        } else {
            self.consecutive_misses += 1;
        }
    }

    pub fn force_next(&mut self) {
        self.last_run_at = None;
        self.consecutive_misses = 0;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveResult {
    pub pose: MinimapPose,
    pub captured_at: f64,
    pub processing_ms: f64,
    pub generation: u64,
    pub search_mode: String,
}

pub fn visible_snapshot(
    result: Option<&LiveResult>,
    now: Option<f64>,
    max_age: f64,
) -> Option<MinimapPose> {
    let res = result?;
    let ts = now.unwrap_or(res.captured_at);
    if (ts - res.captured_at) > max_age {
        let mut clamped = res.pose.clone();
        clamped.state = TrackerState::Lost;
        clamped.world_x = None;
        clamped.world_y = None;
        clamped.lat = None;
        clamped.lng = None;
        clamped.confidence = 0.0;
        clamped.reason = Some("capture_expired".to_owned());
        Some(clamped)
    } else {
        Some(res.pose.clone())
    }
}

struct WorkerShared {
    generation: u64,
    paused: bool,
    latest: Option<LiveResult>,
    pending_anchor: Option<(i32, f64, f64, bool, Option<i32>, String)>,
    error: Option<String>,
}

pub type CaptureFrameFn = Box<dyn FnMut() -> Option<gh_core::frame::FrameBuf> + Send>;

pub struct LocalizationWorker {
    shared: Arc<Mutex<WorkerShared>>,
    stop_flag: Arc<AtomicBool>,
    cvar: Arc<Condvar>,
    max_age: f64,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    thread: Option<JoinHandle<()>>,
}

impl LocalizationWorker {
    pub fn new(
        mut tracker: HybridMinimapTracker,
        mut capture_fn: CaptureFrameFn,
        mut scheduler: LocalizationScheduler,
        max_age: f64,
        poll_sleep: Duration,
        clock: Option<Arc<dyn Fn() -> f64 + Send + Sync>>,
    ) -> Self {
        let start_inst = Instant::now();
        let clock_fn: Arc<dyn Fn() -> f64 + Send + Sync> =
            clock.unwrap_or_else(|| Arc::new(move || start_inst.elapsed().as_secs_f64()));
        let shared = Arc::new(Mutex::new(WorkerShared {
            generation: 0,
            paused: false,
            latest: None,
            pending_anchor: None,
            error: None,
        }));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let cvar = Arc::new(Condvar::new());
        let poll_dur = poll_sleep.max(Duration::from_millis(1));

        let shared_w = Arc::clone(&shared);
        let stop_w = Arc::clone(&stop_flag);
        let cvar_w = Arc::clone(&cvar);
        let clock_w = Arc::clone(&clock_fn);

        let handle = std::thread::Builder::new()
            .name("genshin-helper-minimap-worker".to_owned())
            .spawn(move || {
                let mut seen_generation: u64 = u64::MAX;
                let mut was_paused = false;
                while !stop_w.load(Ordering::Acquire) {
                    let (current, paused, pending_anchor) = {
                        let mut g = shared_w.lock().expect("worker shared lock");
                        (g.generation, g.paused, g.pending_anchor.take())
                    };

                    if let Some((mid, wx, wy, is_ug, fid, fname)) = pending_anchor {
                        let now_ts = clock_w();
                        match tracker.set_map_m_anchor(
                            mid,
                            wx,
                            wy,
                            is_ug,
                            fid,
                            &fname,
                            Some(now_ts),
                        ) {
                            Ok(pose) => {
                                scheduler.force_next();
                                seen_generation = current;
                                let mut g = shared_w.lock().expect("worker shared lock");
                                if !stop_w.load(Ordering::Acquire)
                                    && current == g.generation
                                    && !g.paused
                                {
                                    g.latest = Some(LiveResult {
                                        pose,
                                        captured_at: now_ts,
                                        processing_ms: 0.0,
                                        generation: current,
                                        search_mode: "anchor".to_owned(),
                                    });
                                }
                            }
                            Err(e) => {
                                shared_w.lock().expect("worker shared lock").error =
                                    Some(e.to_string());
                                break;
                            }
                        }
                    }

                    if paused {
                        if !was_paused {
                            let _ = tracker.pause(Some(clock_w()), "worker_paused", 0.0);
                            was_paused = true;
                        }
                        let g = shared_w.lock().expect("worker shared lock");
                        if !stop_w.load(Ordering::Acquire) && g.paused && g.pending_anchor.is_none()
                        {
                            let _ = cvar_w.wait_timeout(g, Duration::from_millis(20));
                        }
                        continue;
                    }

                    if was_paused {
                        let _ = tracker.pause(Some(clock_w()), "worker_resumed", 0.0);
                        scheduler.force_next();
                        was_paused = false;
                    }

                    if current != seen_generation {
                        scheduler.force_next();
                        seen_generation = current;
                    }

                    let now_due = clock_w();
                    if !scheduler.due(now_due, tracker.state()) {
                        let g = shared_w.lock().expect("worker shared lock");
                        if !stop_w.load(Ordering::Acquire) && g.pending_anchor.is_none() {
                            let _ = cvar_w.wait_timeout(g, poll_dur);
                        }
                        continue;
                    }

                    let started = Instant::now();
                    let frame = capture_fn();
                    let captured_at = clock_w();
                    scheduler.mark_run(captured_at);

                    let (pose_res, search_mode, found) = match frame {
                        None => (
                            tracker.pause(Some(captured_at), "no_capture_frame", 0.0),
                            "paused".to_owned(),
                            false,
                        ),
                        Some(fb) => {
                            let fv = fb.as_view();
                            let gate_peek = tracker.gate.check(Some(fv), false);
                            if !gate_peek.valid {
                                let rsn = gate_peek
                                    .reason
                                    .unwrap_or_else(|| "minimap_not_visible".to_owned());
                                (
                                    tracker.pause(Some(captured_at), &rsn, 0.0),
                                    "gate_pause".to_owned(),
                                    false,
                                )
                            } else {
                                match tracker.step(Some(fv), Some(captured_at), None) {
                                    Ok(p) => {
                                        let sm = p.match_method.clone();
                                        let ok = p.state == TrackerState::Tracking
                                            && p.world_x.is_some();
                                        (Ok(p), sm, ok)
                                    }
                                    Err(e) => (Err(e), "error".to_owned(), false),
                                }
                            }
                        }
                    };

                    let pose = match pose_res {
                        Ok(p) => p,
                        Err(e) => {
                            shared_w.lock().expect("worker shared lock").error =
                                Some(e.to_string());
                            break;
                        }
                    };

                    scheduler.observe_result(found, pose.state);
                    let proc_ms = started.elapsed().as_secs_f64() * 1000.0;

                    let mut g = shared_w.lock().expect("worker shared lock");
                    if stop_w.load(Ordering::Acquire) || current != g.generation || g.paused {
                        continue;
                    }
                    g.latest = Some(LiveResult {
                        pose,
                        captured_at,
                        processing_ms: (proc_ms * 1000.0).round() / 1000.0,
                        generation: current,
                        search_mode,
                    });
                }
            })
            .ok();

        Self {
            shared,
            stop_flag,
            cvar,
            max_age,
            clock: clock_fn,
            thread: handle,
        }
    }

    pub fn generation(&self) -> u64 {
        self.shared.lock().expect("worker lock").generation
    }

    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|h| !h.is_finished())
    }

    pub fn set_paused(&self, paused: bool) {
        let mut g = self.shared.lock().expect("worker lock");
        if paused != g.paused {
            g.paused = paused;
            g.generation += 1;
            g.latest = None;
            self.cvar.notify_all();
        }
    }

    pub fn anchor(
        &self,
        map_id: i32,
        world_x: f64,
        world_y: f64,
        is_underground: bool,
        floor_id: Option<i32>,
        floor_name: &str,
    ) {
        let mut g = self.shared.lock().expect("worker lock");
        g.pending_anchor = Some((
            map_id,
            world_x,
            world_y,
            is_underground,
            floor_id,
            floor_name.to_owned(),
        ));
        g.generation += 1;
        self.cvar.notify_all();
    }

    pub fn latest(&self) -> CvResult<Option<LiveResult>> {
        let g = self.shared.lock().expect("worker lock");
        if let Some(err) = &g.error {
            return Err(CvError::InvalidArgument(format!(
                "Localization worker failed: {err}"
            )));
        }
        Ok(g.latest.clone())
    }

    pub fn visible_snapshot(&self, now: Option<f64>, max_age: Option<f64>) -> CvResult<Option<MinimapPose>> {
        let res = self.latest()?;
        let ts = now.unwrap_or_else(|| (self.clock)());
        let age = max_age.unwrap_or(self.max_age);
        Ok(visible_snapshot(res.as_ref(), Some(ts), age))
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        {
            let mut g = self.shared.lock().expect("worker lock");
            g.generation += 1;
            g.latest = None;
        }
        self.cvar.notify_all();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LocalizationWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locator::TerrainRaster;
    use crate::ops::morph::draw_filled_circle_u8;
    use crate::tile_cache::TileCacheConfig;
    use gh_core::frame::FrameBuf;
    use std::collections::BTreeMap;
    use std::path::Path;

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "{prefix}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_empty_cache(tmp: &Path) -> LruTerrainTileCache {
        LruTerrainTileCache::from_config(TileCacheConfig {
            max_tiles: 16,
            tile_size: 256,
            npz_path: None,
            use_default_npz: false,
            disk_cache_dir: Some(tmp.join("tiles")),
            terrain_data: BTreeMap::new(),
            tile_provider: None,
            async_fetch: false,
        })
        .unwrap()
    }

    fn make_circular_minimap_from_gray(base: ArrayView2<'_, u8>) -> Array3<u8> {
        let (h, w) = base.dim();
        let mut bgr = Array3::<u8>::zeros((h, w, 3));
        let cx = w as f64 * 0.5;
        let cy = h as f64 * 0.5;
        let outer_r = (0.46 * h.min(w) as f64).round_ties_even();
        for y in 0..h {
            for x in 0..w {
                let rr = (x as f64 - cx).hypot(y as f64 - cy);
                if rr <= outer_r - 1.0 {
                    let v = base[[y, x]];
                    bgr[[y, x, 0]] = v;
                    bgr[[y, x, 1]] = v;
                    bgr[[y, x, 2]] = v;
                } else if (rr - outer_r).abs() <= 1.5 {
                    bgr[[y, x, 0]] = 215;
                    bgr[[y, x, 1]] = 224;
                    bgr[[y, x, 2]] = 232;
                } else {
                    bgr[[y, x, 0]] = 18;
                    bgr[[y, x, 1]] = 20;
                    bgr[[y, x, 2]] = 24;
                }
            }
        }
        bgr
    }

    fn make_synthetic_badge_bgr_and_mask() -> (Array3<u8>, Array2<u8>) {
        let (w, h) = (68usize, 77usize);
        let mut bgr = Array3::<u8>::zeros((h, w, 3));
        let mut mask = Array2::<u8>::zeros((h, w));
        for y in 0..h {
            let dy = (y as f64 - 38.0) / 35.0;
            for x in 0..w {
                let dx = (x as f64 - 33.5) / 30.0;
                if dx * dx + dy * dy <= 1.0 {
                    mask[[y, x]] = 255;
                }
                let rr = (x as f64 - 34.0).hypot(y as f64 - 38.0);
                if (rr - 26.0).abs() <= 2.0 {
                    bgr[[y, x, 0]] = 215;
                    bgr[[y, x, 1]] = 225;
                    bgr[[y, x, 2]] = 240;
                } else if rr <= 22.0 {
                    let stripe = if (x as isize - y as isize).abs() < 4 {
                        230
                    } else {
                        75
                    };
                    bgr[[y, x, 0]] = stripe;
                    bgr[[y, x, 1]] = (stripe as u16 / 2 + 40) as u8;
                    bgr[[y, x, 2]] = 165;
                } else {
                    bgr[[y, x, 0]] = 24;
                    bgr[[y, x, 1]] = 24;
                    bgr[[y, x, 2]] = 24;
                }
            }
        }
        (bgr, mask)
    }

    #[test]
    fn config_validation_rejects_invalid_bounds() {
        let c1 = MinimapTrackerConfig {
            smoothing_alpha: 0.0,
            ..Default::default()
        };
        assert!(c1.validate().is_err());

        let c2 = MinimapTrackerConfig {
            smoothing_alpha: 1.1,
            ..Default::default()
        };
        assert!(c2.validate().is_err());

        let c3 = MinimapTrackerConfig {
            acquire_hits: 0,
            ..Default::default()
        };
        assert!(c3.validate().is_err());

        let c4 = MinimapTrackerConfig {
            lost_timeout_seconds: 0.0,
            ..Default::default()
        };
        assert!(c4.validate().is_err());

        let c5 = MinimapTrackerConfig {
            max_phase_fallback_frames: 0,
            ..Default::default()
        };
        assert!(c5.validate().is_err());

        assert!(MinimapTrackerConfig::production_defaults().validate().is_ok());
    }

    #[test]
    fn minimap_gate_rejects_black_white_flat_and_unbordered() {
        let mut gate = MinimapGate::default();
        assert_eq!(gate.check(None, false).reason.as_deref(), Some("empty_frame"));

        let tiny = Array3::<u8>::zeros((20, 20, 3));
        assert_eq!(
            gate.check_array3(Some(tiny.view()), false).reason.as_deref(),
            Some("invalid_dimensions")
        );

        for fill in [0u8, 255, 120] {
            let flat = Array3::<u8>::from_elem((218, 218, 3), fill);
            let res = gate.check_array3(Some(flat.view()), false);
            assert!(!res.valid);
            assert_eq!(res.reason.as_deref(), Some("blank_or_flash_frame"));
        }

        // Unbordered square texture -> fails circular border check
        let mut tex = Array3::<u8>::zeros((218, 218, 3));
        for y in 0..218 {
            for x in 0..218 {
                let v = (((x * 13 + y * 7) % 180) + 30) as u8;
                tex[[y, x, 0]] = v;
                tex[[y, x, 1]] = v;
                tex[[y, x, 2]] = v;
            }
        }
        let unb = gate.check_array3(Some(tex.view()), false);
        assert!(!unb.valid);
        assert_eq!(unb.reason.as_deref(), Some("no_circular_minimap_border"));

        // Circular bordered HDR-washed frame
        let mut gray = Array2::<u8>::from_elem((218, 218), 252);
        for y in 40..170 {
            for x in 40..170 {
                if (x + y) % 14 < 5 {
                    gray[[y, x]] = 180;
                }
            }
        }
        let mm_hdr = make_circular_minimap_from_gray(gray.view());
        let r_hdr = gate.check_array3(Some(mm_hdr.view()), true);
        assert!(r_hdr.valid);
        assert!(r_hdr.hdr_clipped);

        // Identical second frame -> stationary == true
        let r_stat = gate.check_array3(Some(mm_hdr.view()), true);
        assert!(r_stat.valid);
        assert!(r_stat.stationary);
    }

    #[test]
    fn fsm_transitions_pause_and_velocity_gate() {
        let cfg = MinimapTrackerConfig {
            acquire_hits: 2,
            relocate_hits: 3,
            smoothing_alpha: 0.4,
            lost_timeout_seconds: 1.5,
            max_phase_fallback_frames: 5,
            ..MinimapTrackerConfig::default()
        };
        let mut fsm = TrackerFSM::new(cfg).unwrap();
        assert_eq!(fsm.state, TrackerState::Lost);

        let m1 = PoseMeasurement {
            found: true,
            map_id: Some(2),
            world_x: Some(100.0),
            world_y: Some(200.0),
            confidence: 0.85,
            match_method: "global".into(),
            ..PoseMeasurement::default()
        };
        let (acc1, _, _) = fsm.update(&m1, 10.0).unwrap();
        assert!(!acc1);
        assert_eq!(fsm.state, TrackerState::Acquiring);
        assert!(fsm.x.is_none());

        let m2 = PoseMeasurement {
            found: true,
            map_id: Some(2),
            world_x: Some(104.0),
            world_y: Some(204.0),
            confidence: 0.88,
            match_method: "global".into(),
            ..PoseMeasurement::default()
        };
        let (acc2, _, _) = fsm.update(&m2, 10.1).unwrap();
        assert!(acc2);
        assert_eq!(fsm.state, TrackerState::Tracking);
        assert!((fsm.x.unwrap() - 102.0).abs() < 1e-6);

        let m3 = PoseMeasurement {
            found: true,
            map_id: Some(2),
            world_x: Some(112.0),
            world_y: Some(202.0),
            confidence: 0.90,
            match_method: "annulus_template".into(),
            ..PoseMeasurement::default()
        };
        fsm.update(&m3, 10.2).unwrap();
        assert!((fsm.x.unwrap() - 106.0).abs() < 1e-6);

        // Pause freezes across 12s (> 1.5s timeout)
        fsm.pause(10.5).unwrap();
        fsm.pause(22.5).unwrap();
        let m_res = PoseMeasurement {
            found: true,
            map_id: Some(2),
            world_x: Some(106.0),
            world_y: Some(202.0),
            confidence: 0.85,
            match_method: "annulus_template".into(),
            ..PoseMeasurement::default()
        };
        fsm.update(&m_res, 22.6).unwrap();
        assert_eq!(fsm.state, TrackerState::Tracking);

        // Teleport outside velocity gate -> Relocating (3 hits)
        for (i, dt) in [(900.0, 22.7), (902.0, 22.8), (901.0, 22.9)] {
            let mt = PoseMeasurement {
                found: true,
                map_id: Some(2),
                world_x: Some(i),
                world_y: Some(900.0),
                confidence: 0.90,
                match_method: "global".into(),
                ..PoseMeasurement::default()
            };
            fsm.update(&mt, dt).unwrap();
        }
        assert_eq!(fsm.state, TrackerState::Tracking);
        assert!((fsm.x.unwrap() - 901.0).abs() < 2.0);

        // Timeout > 1.5s -> Lost
        let miss = PoseMeasurement::default();
        fsm.update(&miss, 23.5).unwrap();
        assert_eq!(fsm.state, TrackerState::Tracking);
        fsm.update(&miss, 24.6).unwrap();
        assert_eq!(fsm.state, TrackerState::Lost);
        assert!(fsm.x.is_none());
    }

    #[test]
    fn phase_correlate_budget_exhaustion_fails_safe_to_lost() {
        let tmp = TempDirGuard::new("gh_mt_phase");
        let cache = make_empty_cache(&tmp.0);
        let cfg = MinimapTrackerConfig {
            max_phase_fallback_frames: 5,
            hold_on_phase_exhausted: false,
            ..MinimapTrackerConfig::default()
        };
        let mut tracker = HybridMinimapTracker::new(cache, cfg).unwrap();
        let mut t = 100.0;
        tracker
            .set_map_m_anchor(2, 0.0, 0.0, false, None, "G", Some(t))
            .unwrap();

        let mut big_wave = Array2::<u8>::zeros((420, 420));
        for y in 0..420 {
            for x in 0..420 {
                let xf = x as f64;
                let yf = y as f64;
                let v = 120.0
                    + 32.0 * (xf * 0.17 + yf * 0.09).sin()
                    + 26.0 * (xf * 0.11 - yf * 0.21).cos()
                    + 18.0 * ((xf - 210.0).hypot(yf - 210.0) * 0.23).sin();
                big_wave[[y, x]] = v.clamp(20.0, 220.0) as u8;
            }
        }

        let mm0 = make_circular_minimap_from_gray(big_wave.slice(s![100..318, 100..318]));
        let g0 = bgr_to_gray(mm0.view()).unwrap();
        tracker.prev_phase_gray = tracker.prepare_phase_patch(g0.view(), None);

        let mut prev_x = tracker.fsm.x.unwrap();
        for k in 1..=5 {
            t += 0.1;
            let ox = 100 + k * 4;
            let mm_k = make_circular_minimap_from_gray(big_wave.slice(s![100..318, ox..ox + 218]));
            let pk = tracker.step_array3(Some(mm_k.view()), Some(t), None).unwrap();
            assert_eq!(pk.state, TrackerState::Tracking);
            assert_eq!(pk.match_method, "motion");
            assert!(pk.world_x.unwrap() > prev_x);
            prev_x = pk.world_x.unwrap();
        }

        t += 0.1;
        let ox = 100 + 6 * 4;
        let mm_6 = make_circular_minimap_from_gray(big_wave.slice(s![100..318, ox..ox + 218]));
        let p6 = tracker.step_array3(Some(mm_6.view()), Some(t), None).unwrap();
        assert_eq!(p6.state, TrackerState::Lost);
        assert!(p6.world_x.is_none());
        assert_eq!(p6.reason.as_deref(), Some("motion_fallback_budget_exceeded"));
    }

    #[test]
    fn paimon_matcher_auto_bootstrap_and_sobel_guard() {
        let tmp = TempDirGuard::new("gh_mt_paimon");
        let paimon_path = tmp.0.join("paimon_tpl.npz");

        // Build textured 1024x1024 synthetic raster so SIFT achieves >= 12 inliers cleanly
        let mut canvas = Array2::<u8>::zeros((1024, 1024));
        let mut st = 0x5555_1234_9999_0001u64;
        let mut next = || {
            st = st.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            st >> 32
        };
        for y in 0..1024 {
            for x in 0..1024 {
                let xf = x as f64;
                let yf = y as f64;
                let v = 115.0
                    + 35.0 * (xf * 0.17).sin() * (yf * 0.13).cos()
                    + 30.0 * (xf * 0.31 - yf * 0.27).cos()
                    + 25.0 * ((xf * 0.07).sin() + (yf * 0.09).cos());
                canvas[[y, x]] = v.clamp(20.0, 230.0) as u8;
            }
        }
        for _ in 0..1800 {
            let cx = (next() % 980 + 22) as i32;
            let cy = (next() % 980 + 22) as i32;
            let r = (next() % 4 + 1) as i32;
            let col = if (next() & 1) == 0 {
                (next() % 40 + 200) as u8
            } else {
                (next() % 40 + 15) as u8
            };
            draw_filled_circle_u8(&mut canvas, cx, cy, r, col);
        }

        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: canvas,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = LruTerrainTileCache::from_config(TileCacheConfig {
            max_tiles: 16,
            tile_size: 256,
            npz_path: None,
            use_default_npz: false,
            disk_cache_dir: Some(tmp.0.join("tiles")),
            terrain_data: terrain,
            tile_provider: None,
            async_fetch: false,
        })
        .unwrap();

        let mut tracker = HybridMinimapTracker::new(
            Arc::new(cache),
            MinimapTrackerConfig::production_defaults(),
        )
        .unwrap()
        .with_paimon_cache_path(paimon_path.clone());

        let (badge, _) = make_synthetic_badge_bgr_and_mask();
        let lay = compute_ui_layout(1920, 1080, false).unwrap();
        let mut t = 10.0;
        let wx0 = 1024.0;
        let wy0 = 1024.0;
        tracker
            .set_map_m_anchor(2, wx0, wy0, false, None, "G", Some(t))
            .unwrap();

        let hud_w = (lay.minimap_rect.x + lay.minimap_rect.width + 48) as usize;
        let hud_h = (lay.minimap_rect.y + lay.minimap_rect.height + 28) as usize;

        for i in 1..=5 {
            t += 0.2;
            let (patch_opt, _) = tracker.tile_cache.extract_local_patch(
                2,
                wx0 + i as f64 * 12.0,
                wy0 + i as f64 * 8.0,
                180.0,
                218.0 / 360.0,
            );
            let patch = patch_opt.unwrap();
            let mm_sq = resize_u8(patch.view(), 218, 218, Interpolation::Linear).unwrap();
            let mm_bgr = make_circular_minimap_from_gray(mm_sq.view());
            let mut hud = Array3::<u8>::from_elem((hud_h, hud_w, 3), 24);
            let mx = lay.minimap_rect.x as usize;
            let my = lay.minimap_rect.y as usize;
            hud.slice_mut(s![my..my + 218, mx..mx + 218, ..])
                .assign(&mm_bgr);
            let px = lay.paimon_rect.x as usize;
            let py = lay.paimon_rect.y as usize;
            hud.slice_mut(s![py..py + 77, px..px + 68, ..])
                .assign(&badge);

            let pose = tracker
                .step_from_hud_array3(Some(hud.view()), 1920, 1080, Some(t), false, None)
                .unwrap();
            assert_eq!(pose.state, TrackerState::Tracking);
            if !tracker.has_paimon_tpl() {
                assert_ne!(
                    pose.match_method, "hd_sobel_fast",
                    "hd_sobel_fast must be skipped until Paimon bootstrap completes"
                );
            }
        }
        assert!(tracker.has_paimon_tpl(), "Paimon auto-bootstrap did not trigger");
        assert!(paimon_path.is_file());
        let npz = NpzArchive::read_file(&paimon_path).unwrap();
        assert!(npz.get("tpl_gray").is_some() && npz.get("mask").is_some());

        // Remove Paimon badge -> paimon_pause
        t += 0.2;
        let (patch_opt, _) =
            tracker
                .tile_cache
                .extract_local_patch(2, wx0 + 60.0, wy0 + 40.0, 180.0, 218.0 / 360.0);
        let mm_sq = resize_u8(patch_opt.unwrap().view(), 218, 218, Interpolation::Linear).unwrap();
        let mm_bgr = make_circular_minimap_from_gray(mm_sq.view());
        let mut hud_no_pm = Array3::<u8>::from_elem((hud_h, hud_w, 3), 24);
        let mx = lay.minimap_rect.x as usize;
        let my = lay.minimap_rect.y as usize;
        hud_no_pm
            .slice_mut(s![my..my + 218, mx..mx + 218, ..])
            .assign(&mm_bgr);
        let pause_pose = tracker
            .step_from_hud_array3(Some(hud_no_pm.view()), 1920, 1080, Some(t), false, None)
            .unwrap();
        assert_eq!(pause_pose.match_method, "paimon_pause");
        assert!(!pause_pose.should_broadcast_web);
    }

    #[test]
    fn is_ready_guard_does_not_increment_global_query_count() {
        let tmp = TempDirGuard::new("gh_mt_isready");
        let cache = make_empty_cache(&tmp.0);
        let reloc = Arc::new(TeyvatGlobalRelocator::new(
            None,
            Some(tmp.0.join("missing_v3.npz")),
            true,
        ));
        assert!(!reloc.is_ready());
        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::default())
            .unwrap()
            .with_global_relocator(reloc);

        let mm = Array2::<u8>::from_elem((128, 128), 100);
        for k in 0..10 {
            let res = tracker.try_global_teyvat_relocate(
                mm.view(),
                None,
                None,
                None,
                128,
                1.0 + k as f64 * 0.1,
                1.0,
                0.0,
                Instant::now(),
            );
            assert!(res.is_none());
            assert_eq!(
                tracker.global_query_count, 0,
                "global_query_count must remain 0 while relocator is not ready"
            );
        }
    }

    #[test]
    fn localization_scheduler_and_visible_snapshot_staleness() {
        let mut sched = LocalizationScheduler::default();
        assert!((sched.interval_for(TrackerState::Tracking) - 0.10).abs() < 1e-9);
        assert!((sched.interval_for(TrackerState::Lost) - 0.25).abs() < 1e-9);
        let mut prev = 0.25;
        for _ in 0..5 {
            sched.observe_result(false, TrackerState::Lost);
            let nxt = sched.interval_for(TrackerState::Lost);
            assert!(nxt > prev || (nxt - 2.0).abs() < 1e-6);
            prev = nxt;
        }
        assert!(prev <= 2.0 + 1e-6);
        sched.observe_result(true, TrackerState::Tracking);
        assert_eq!(sched.consecutive_misses(), 0);
        assert!((sched.interval_for(TrackerState::Lost) - 0.25).abs() < 1e-9);

        let tmp = TempDirGuard::new("gh_mt_snap");
        let cache = make_empty_cache(&tmp.0);
        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::default()).unwrap();
        let pose = tracker
            .set_map_m_anchor(2, 10.0, 20.0, false, None, "G", Some(1.0))
            .unwrap();
        let lr = LiveResult {
            pose,
            captured_at: 5.0,
            processing_ms: 1.2,
            generation: 1,
            search_mode: "anchor".into(),
        };
        let fresh = visible_snapshot(Some(&lr), Some(5.5), 1.5).unwrap();
        assert_eq!(fresh.state, TrackerState::Tracking);
        assert_eq!(fresh.world_x, Some(10.0));

        let stale = visible_snapshot(Some(&lr), Some(7.0), 1.5).unwrap();
        assert_eq!(stale.state, TrackerState::Lost);
        assert!(stale.world_x.is_none());
        assert_eq!(stale.reason.as_deref(), Some("capture_expired"));
    }

    #[test]
    fn localization_worker_mailbox_anchor_pause_and_shutdown() {
        let tmp = TempDirGuard::new("gh_mt_worker");
        let cache = make_empty_cache(&tmp.0);
        let tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::default()).unwrap();
        let cap: CaptureFrameFn = Box::new(|| {
            Some(FrameBuf::new_zeroed(218, 218, PixelFormat::Bgra8))
        });
        let mut worker = LocalizationWorker::new(
            tracker,
            cap,
            LocalizationScheduler::new(0.02, 0.05, 0.5, 1.45),
            1.5,
            Duration::from_millis(5),
            None,
        );
        assert!(worker.is_running());
        worker.anchor(2, -500.0, -1266.0, false, None, "G");

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut got = None;
        while Instant::now() < deadline {
            if let Ok(Some(res)) = worker.latest() {
                got = Some(res);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let res = got.expect("worker failed to publish anchor");
        assert_eq!(res.pose.state, TrackerState::Tracking);

        let g0 = worker.generation();
        worker.set_paused(true);
        assert_eq!(worker.generation(), g0 + 1);
        assert!(worker.latest().unwrap().is_none());

        worker.set_paused(false);
        assert_eq!(worker.generation(), g0 + 2);
        worker.stop();
        assert!(!worker.is_running());
    }

    #[test]
    fn kalman_2d_eliminates_constant_velocity_lag_and_resets_on_stop() {
        let mut cfg_ema = MinimapTrackerConfig::production_defaults();
        cfg_ema.enable_kalman_filter = false;
        let mut fsm_ema = TrackerFSM::new(cfg_ema).unwrap();

        let mut cfg_kf = MinimapTrackerConfig::production_defaults();
        cfg_kf.enable_kalman_filter = true;
        assert!(cfg_kf.enable_kalman_filter);
        let mut fsm_kf = TrackerFSM::new(cfg_kf).unwrap();

        let mut t = 10.0;
        fsm_ema.set_anchor(2, 0.0, 0.0, t, false, None, "G").unwrap();
        fsm_kf.set_anchor(2, 0.0, 0.0, t, false, None, "G").unwrap();

        // Sprint at 20 w/s East + 10 w/s South at 12.5 Hz (dt = 0.08 s)
        let dt = 0.08;
        let (vx_true, vy_true) = (20.0, 10.0);
        for step in 1..=20 {
            t += dt;
            let tx = vx_true * (step as f64 * dt);
            let ty = vy_true * (step as f64 * dt);
            let m = PoseMeasurement {
                found: true,
                map_id: Some(2),
                world_x: Some(tx),
                world_y: Some(ty),
                confidence: 0.85,
                match_method: "hd_sobel_fast".into(),
                ..PoseMeasurement::default()
            };
            fsm_ema.update(&m, t).unwrap();
            fsm_kf.update(&m, t).unwrap();
        }
        let true_x = vx_true * (20.0 * dt);
        let true_y = vy_true * (20.0 * dt);
        let err_ema = (fsm_ema.x.unwrap() - true_x).hypot(fsm_ema.y.unwrap() - true_y);
        let err_kf = (fsm_kf.x.unwrap() - true_x).hypot(fsm_kf.y.unwrap() - true_y);
        assert!(
            err_kf < 0.35 && err_kf < err_ema * 0.3,
            "Kalman must cut steady-state velocity lag: err_kf={err_kf:.3} vs err_ema={err_ema:.3}"
        );
        let (est_vx, est_vy) = fsm_kf.velocity();
        assert!((est_vx - vx_true).abs() < 3.0 && (est_vy - vy_true).abs() < 2.0);

        // Settle-on-stop snaps position and zeroes velocity cleanly.
        t += dt;
        fsm_kf.settle_position(true_x + 0.5, true_y - 0.5, 0.9, t).unwrap();
        assert_eq!(fsm_kf.velocity(), (0.0, 0.0));
        assert!((fsm_kf.x.unwrap() - (true_x + 0.5)).abs() < 1e-9);
        assert!((fsm_kf.y.unwrap() - (true_y - 0.5)).abs() < 1e-9);
    }

    #[test]
    fn subpixel_pivot_offset_compensates_1440p_crop_rounding_and_follow_view() {
        let tmp = TempDirGuard::new("gh_mt_pivot");
        let cache = make_empty_cache(&tmp.0);
        let mut tracker =
            HybridMinimapTracker::new(cache, MinimapTrackerConfig::production_defaults()).unwrap();

        // Simulate 1440p desktop HUD: lay.minimap_rect = (79, 20, 291, 291), scale_ui = 4/3.
        let lay = compute_ui_layout(2560, 1440, false).unwrap();
        let piv_x = MINIMAP_PIVOT_DESKTOP_1080P.0 * lay.scale_ui;
        let piv_y = MINIMAP_PIVOT_DESKTOP_1080P.1 * lay.scale_ui;
        let crop_cx = lay.minimap_rect.x as f64 + 0.5 * lay.minimap_rect.width as f64;
        let crop_cy = lay.minimap_rect.y as f64 + 0.5 * lay.minimap_rect.height as f64;
        tracker.pivot_offset_frac = (
            (piv_x - crop_cx) / lay.minimap_rect.width as f64,
            (piv_y - crop_cy) / lay.minimap_rect.height as f64,
        );

        let (wx, wy) = tracker.apply_pivot_offset(100.0, 200.0, 363.6, 0.0);
        // Expected shift: dx ≈ -0.50 px * (363.6/291) ≈ -0.625w, dy ≈ +0.767 px * 1.249 ≈ +0.958w
        assert!((wx - 99.375).abs() < 0.05, "wx={wx}");
        assert!((wy - 200.958).abs() < 0.05, "wy={wy}");

        // 90 deg CW map rotation rotates screen offset by -90 deg (CCW): (dx, dy) -> (dy, -dx)
        let (rx, ry) = tracker.apply_pivot_offset(100.0, 200.0, 363.6, 90.0);
        assert!((rx - (100.0 + (wy - 200.0))).abs() < 1e-6);
        assert!((ry - (200.0 - (wx - 100.0))).abs() < 1e-6);
    }

    #[test]
    fn stationary_settle_runs_once_and_snaps_lagged_pose() {
        let tmp = TempDirGuard::new("gh_mt_settle");
        // Build textured 1024x1024 synthetic raster at z=-1 (0.5 ppu)
        let mut canvas = Array2::<u8>::zeros((1024, 1024));
        let mut st = 0x1357_2468_ABCD_EF01u64;
        let mut next = || {
            st = st.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            st >> 32
        };
        for y in 0..1024 {
            for x in 0..1024 {
                let xf = x as f64;
                let yf = y as f64;
                let v = 120.0
                    + 35.0 * (xf * 0.15).sin() * (yf * 0.11).cos()
                    + 28.0 * (xf * 0.27 - yf * 0.23).cos();
                canvas[[y, x]] = v.clamp(20.0, 230.0) as u8;
            }
        }
        for _ in 0..1400 {
            let cx = (next() % 980 + 22) as i32;
            let cy = (next() % 980 + 22) as i32;
            let r = (next() % 4 + 1) as i32;
            let col = if (next() & 1) == 0 { 215 } else { 30 };
            draw_filled_circle_u8(&mut canvas, cx, cy, r, col);
        }

        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: canvas,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = LruTerrainTileCache::from_config(TileCacheConfig {
            max_tiles: 16,
            tile_size: 256,
            npz_path: None,
            use_default_npz: false,
            disk_cache_dir: Some(tmp.0.join("tiles")),
            terrain_data: terrain,
            tile_provider: None,
            async_fetch: false,
        })
        .unwrap();

        let mut cfg = MinimapTrackerConfig::production_defaults();
        cfg.enable_stationary_settle = true;
        cfg.open_world_span_world = 360.0;
        let mut tracker = HybridMinimapTracker::new(Arc::new(cache), cfg).unwrap();

        let (wx_true, wy_true) = (1024.0, 1024.0);
        let mut t = 10.0;
        tracker
            .set_map_m_anchor(2, wx_true, wy_true, false, None, "G", Some(t))
            .unwrap();
        tracker.span_confirmed = true;
        tracker.confirmed_span_world = 360.0;

        // Render static minimap at true position, prime gate keyframe, then inject a 4.5w moving lag!
        let (patch_opt, _) =
            tracker
                .tile_cache
                .extract_local_patch(2, wx_true, wy_true, 180.0, 218.0 / 360.0);
        let mm_sq = resize_u8(patch_opt.unwrap().view(), 218, 218, Interpolation::Linear).unwrap();
        let mm_bgr = make_circular_minimap_from_gray(mm_sq.view());
        tracker.gate.commit_keyframe_array3(mm_bgr.view(), None);

        // Simulate residual lag after moving just before stopping:
        tracker.fsm.x = Some(wx_true - 4.5);
        tracker.fsm.y = Some(wy_true + 3.0);
        tracker.stationary_settled = false;

        // Frame 1 (stationary): settles cleanly onto (wx_true, wy_true) and returns stationary_skip!
        t += 0.1;
        let p1 = tracker
            .step_array3(Some(mm_bgr.view()), Some(t), None)
            .unwrap();
        assert_eq!(p1.match_method, "stationary_skip");
        assert!(!p1.should_broadcast_web);
        let err1 = (p1.world_x.unwrap() - wx_true).hypot(p1.world_y.unwrap() - wy_true);
        assert!(err1 < 1.0, "stationary settle should snap lagged pose: err1={err1:.3}w");
        assert!(tracker.stationary_settled);

        // Frame 2 (stationary): pure 0-ms skip (matcher_calls unchanged).
        let calls_before = tracker.matcher_calls();
        t += 0.1;
        let p2 = tracker
            .step_array3(Some(mm_bgr.view()), Some(t), None)
            .unwrap();
        assert_eq!(p2.match_method, "stationary_skip");
        assert_eq!(tracker.matcher_calls(), calls_before);
    }

    fn make_textured_phase_terrain_grid() -> Array2<f64> {
        let mut canvas = Array2::<u8>::zeros((360, 360));
        for y in 0..360 {
            for x in 0..360 {
                let xf = x as f64;
                let yf = y as f64;
                let v = 122.0
                    + 28.0 * (xf * 0.13 + yf * 0.07).sin()
                    + 22.0 * (xf * 0.09 - yf * 0.19).cos()
                    + 18.0 * ((xf - 180.0).hypot(yf - 180.0) * 0.17).sin();
                canvas[[y, x]] = v.clamp(25.0, 225.0) as u8;
            }
        }
        let mut st = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            st = st.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            st >> 32
        };
        for _ in 0..650 {
            let cx = (next() % 336 + 12) as i32;
            let cy = (next() % 336 + 12) as i32;
            let r = (next() % 6 + 2) as i32;
            let col = if (next() & 1) == 0 {
                (next() % 45 + 195) as u8
            } else {
                (next() % 45 + 20) as u8
            };
            draw_filled_circle_u8(&mut canvas, cx, cy, r, col);
        }
        canvas.mapv(|v| v as f64)
    }

    fn sample_bilinear_u8(grid: &Array2<f64>, sx: f64, sy: f64, size: usize) -> Array2<u8> {
        let (gh, gw) = grid.dim();
        let mut out = Array2::<u8>::zeros((size, size));
        for y in 0..size {
            let fy = (sy + y as f64).clamp(0.0, (gh - 2) as f64);
            let y0 = fy.floor() as usize;
            let wy = fy - y0 as f64;
            for x in 0..size {
                let fx = (sx + x as f64).clamp(0.0, (gw - 2) as f64);
                let x0 = fx.floor() as usize;
                let wx = fx - x0 as f64;
                let v00 = grid[[y0, x0]];
                let v10 = grid[[y0, x0 + 1]];
                let v01 = grid[[y0 + 1, x0]];
                let v11 = grid[[y0 + 1, x0 + 1]];
                let top = v00 + wx * (v10 - v00);
                let bot = v01 + wx * (v11 - v01);
                let val = top + wy * (bot - top);
                out[[y, x]] = val.clamp(0.0, 255.0).round_ties_even() as u8;
            }
        }
        out
    }

    #[test]
    fn phase_correlate_dual_space_keyframe_accumulates_subpixel_motion() {
        let tmp = TempDirGuard::new("gh_mt_phase_kf");
        let cache = make_empty_cache(&tmp.0);
        let cfg = MinimapTrackerConfig {
            max_phase_fallback_frames: 20,
            hold_on_phase_exhausted: false,
            smoothing_alpha: 1.0,
            enable_kalman_filter: false,
            gate_stationary_diff: 0.01,
            ..MinimapTrackerConfig::default()
        };
        let mut tracker = HybridMinimapTracker::new(cache, cfg).unwrap();
        let mut t = 50.0;
        let (wx0, wy0) = (100.0, 200.0);
        tracker
            .set_map_m_anchor(2, wx0, wy0, false, None, "G", Some(t))
            .unwrap();

        let grid = make_textured_phase_terrain_grid();
        let mm0 = make_circular_minimap_from_gray(sample_bilinear_u8(&grid, 40.0, 40.0, 218).view());
        let g0 = bgr_to_gray(mm0.view()).unwrap();
        tracker.seed_phase_keyframe_lazy(g0.view(), 0.0, Some((wx0, wy0)));

        // Sub-pixel motion per frame: (0.50, 0.25) mm_px -> ~0.413 phase_px/frame (< 1 px).
        // Across 14 frames, total motion is (7.0, 3.5) mm_px (~5.78 phase_px), crossing the
        // PHASE_KEYFRAME_STEP_PX (2.5 px) promotion threshold cleanly without rounding drift.
        let (step_mm_x, step_mm_y) = (0.50f64, 0.25f64);
        let n_frames = 14usize;
        let mut promoted_after_step_7 = false;
        let mut prev_x = wx0;

        for k in 1..=n_frames {
            t += 0.1;
            let patch_k = sample_bilinear_u8(
                &grid,
                40.0 + k as f64 * step_mm_x,
                40.0 + k as f64 * step_mm_y,
                218,
            );
            let mm_k = make_circular_minimap_from_gray(patch_k.view());
            let pk = tracker
                .step_array3(Some(mm_k.view()), Some(t), None)
                .unwrap();
            assert_eq!(pk.state, TrackerState::Tracking);
            assert_eq!(pk.match_method, "motion", "frame {k} must use motion fallback");
            assert!(
                pk.world_x.unwrap() > prev_x,
                "frame {k} must accumulate monotonically: prev={prev_x:.3} curr={:.3}",
                pk.world_x.unwrap()
            );
            prev_x = pk.world_x.unwrap();

            if k <= 5 {
                assert_eq!(
                    tracker.phase_keyframe_anchor,
                    Some((wx0, wy0)),
                    "frame {k} (< PHASE_KEYFRAME_STEP_PX) must keep initial keyframe anchor"
                );
            }
            if k == 7
                && let Some((ax, _)) = tracker.phase_keyframe_anchor
                && ax > wx0 + 4.0
            {
                promoted_after_step_7 = true;
            }
        }

        assert!(
            promoted_after_step_7,
            "keyframe must promote once cumulative phase shift crosses {PHASE_KEYFRAME_STEP_PX} px"
        );

        let crop_w_px = (round_usize_even(0.80 * 218.0) - round_usize_even(0.20 * 218.0)) as f64;
        let world_per_mm_px = (0.60 * tracker.config.open_world_span_world) / crop_w_px;
        let expected_x = wx0 + (n_frames as f64 * step_mm_x) * world_per_mm_px;
        let expected_y = wy0 + (n_frames as f64 * step_mm_y) * world_per_mm_px;
        let final_x = tracker.fsm.x.unwrap();
        let final_y = tracker.fsm.y.unwrap();
        let err = (final_x - expected_x).hypot(final_y - expected_y);
        assert!(
            err < 1.5,
            "14-frame sub-pixel accumulation drifted: got=({final_x:.3}, {final_y:.3}) \
             expected=({expected_x:.3}, {expected_y:.3}) err={err:.3}w"
        );
    }

    #[test]
    fn phase_correlate_peak_veto_rejects_flat_ambiguous_and_excessive_shift() {
        let tmp = TempDirGuard::new("gh_mt_phase_veto");
        let cache = make_empty_cache(&tmp.0);
        let cfg = MinimapTrackerConfig {
            max_phase_fallback_frames: 10,
            hold_on_phase_exhausted: true,
            smoothing_alpha: 1.0,
            enable_kalman_filter: false,
            gate_stationary_diff: 0.01,
            ..MinimapTrackerConfig::default()
        };
        let mut tracker = HybridMinimapTracker::new(cache, cfg).unwrap();
        let mut t = 20.0;
        let (wx0, wy0) = (100.0, 200.0);
        tracker
            .set_map_m_anchor(2, wx0, wy0, false, None, "G", Some(t))
            .unwrap();

        let grid = make_textured_phase_terrain_grid();
        let mm0 = make_circular_minimap_from_gray(sample_bilinear_u8(&grid, 40.0, 40.0, 218).view());
        let g0 = bgr_to_gray(mm0.view()).unwrap();
        tracker.seed_phase_keyframe_lazy(g0.view(), 0.0, Some((wx0, wy0)));
        tracker.ensure_phase_keyframe_ready();

        // 1. Flat uniform patch -> vetoed.
        let flat = Array2::<f32>::from_elem((tracker.phase_size, tracker.phase_size), 128.0);
        assert!(
            tracker.run_phase_correlate_fallback(flat.view()).is_none(),
            "flat patch must trigger peak veto"
        );

        // 2. NaN-poisoned patch -> vetoed.
        let kf = tracker.phase_keyframe_gray.clone().unwrap();
        let mut nan_patch = kf.clone();
        nan_patch[[12, 12]] = f32::NAN;
        assert!(
            tracker.run_phase_correlate_fallback(nan_patch.view()).is_none(),
            "NaN patch must trigger peak veto"
        );

        // 3. Symmetric bimodal double-shift (+/-8 px) -> equal competing peaks -> vetoed.
        let sz = tracker.phase_size;
        let mut bimodal = Array2::<f32>::zeros((sz, sz));
        for y in 0..sz {
            for x in 0..sz {
                let left = kf[[y, (x + 8) % sz]];
                let right = kf[[y, (x + sz - 8) % sz]];
                bimodal[[y, x]] = 0.5 * (left + right);
            }
        }
        assert!(
            tracker.run_phase_correlate_fallback(bimodal.view()).is_none(),
            "bimodal ambiguous peak must trigger peak veto"
        );

        // 4. Periodic checkerboard pattern (period 12 px) -> multi-peak ambiguity -> vetoed.
        let mut cb0 = Array2::<f32>::zeros((sz, sz));
        let mut cb1 = Array2::<f32>::zeros((sz, sz));
        for y in 0..sz {
            for x in 0..sz {
                cb0[[y, x]] = if ((x / 6) + (y / 6)).is_multiple_of(2) {
                    215.0
                } else {
                    35.0
                };
                let xs = (x + 2) % sz;
                cb1[[y, x]] = if ((xs / 6) + (y / 6)).is_multiple_of(2) {
                    215.0
                } else {
                    35.0
                };
            }
        }
        let cb_peak = phase_correlate_with_peak_quality(
            cb0.view(),
            cb1.view(),
            Some(tracker.hann_window.view()),
        );
        if let Some(p) = cb_peak {
            assert!(
                p.peak_to_second_ratio < PHASE_PEAK_MIN_RATIO
                    || p.psr < PHASE_PEAK_MIN_PSR
                    || p.response < tracker.config.phase_min_response,
                "periodic checkerboard must fail peak sharpness veto: {p:?}"
            );
        }

        // 5. Excessive shift (> phase_max_shift_frac * phase_size = 24 px) via step_array3:
        //    must be vetoed without corrupting fsm anchor or phase_keyframe_anchor!
        t += 0.1;
        let mm_jump =
            make_circular_minimap_from_gray(sample_bilinear_u8(&grid, 82.0, 40.0, 218).view());
        let p_jump = tracker
            .step_array3(Some(mm_jump.view()), Some(t), None)
            .unwrap();
        assert_eq!(p_jump.state, TrackerState::Tracking);
        assert_eq!(p_jump.match_method, "anchor_hold");
        assert_eq!(tracker.fsm.x, Some(wx0));
        assert_eq!(tracker.fsm.y, Some(wy0));
        assert_eq!(tracker.phase_keyframe_anchor, Some((wx0, wy0)));

        // 6. Subsequent valid small shift still tracks accurately off the uncorrupted keyframe.
        t += 0.1;
        let mm_ok =
            make_circular_minimap_from_gray(sample_bilinear_u8(&grid, 43.0, 40.0, 218).view());
        let p_ok = tracker
            .step_array3(Some(mm_ok.view()), Some(t), None)
            .unwrap();
        assert_eq!(p_ok.match_method, "motion");
        assert!(
            (p_ok.world_x.unwrap() - (wx0 + 4.98)).abs() < 1.2,
            "valid frame after veto must recover cleanly from untouched keyframe: wx={:?}",
            p_ok.world_x
        );
    }

    #[test]
    fn fast_60hz_inner_cone_sector_gate_holds_stationary_snow_and_unlocks_on_turn() {
        let tmp = TempDirGuard::new("gh_mt_snow_cone");
        let cache = make_empty_cache(&tmp.0);
        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::default()).unwrap();
        tracker
            .set_map_m_anchor(2, 100.0, 200.0, false, None, "G", Some(10.0))
            .unwrap();
        assert_eq!(tracker.fsm.state, TrackerState::Tracking);

        let make_frame = |cone_deg: f64, snow_seed: usize| -> Array3<u8> {
            let sz = 212usize;
            let c = sz as f64 * 0.5;
            let mut img = Array3::<u8>::zeros((sz, sz, 3));
            for y in 0..sz {
                for x in 0..sz {
                    let b = (55.0 + 18.0 * (x as f64 / 17.0).sin() + 14.0 * (y as f64 / 23.0).cos())
                        .clamp(15.0, 170.0);
                    let g = (82.0 + 20.0 * (x as f64 / 13.0).cos() + 12.0 * (y as f64 / 19.0).sin())
                        .clamp(20.0, 175.0);
                    let r = (62.0 + 15.0 * ((x + y) as f64 / 21.0).sin()).clamp(15.0, 170.0);
                    let dx = x as f64 - c;
                    let dy = y as f64 - c;
                    let rad = dx.hypot(dy);
                    let ang = wrap_angle_360(dx.atan2(-dy).to_degrees());
                    let in_cone = rad >= 18.0
                        && rad <= c * 0.65
                        && shortest_angle_delta(cone_deg, ang).abs() <= 45.0;
                    let a = if in_cone { 0.25 } else { 0.0 };
                    img[[y, x, 0]] = ((1.0 - a) * b + 255.0 * a).round() as u8;
                    img[[y, x, 1]] = ((1.0 - a) * g + 255.0 * a).round() as u8;
                    img[[y, x, 2]] = ((1.0 - a) * r + 255.0 * a).round() as u8;
                }
            }
            if snow_seed > 0 {
                // Falling snowflakes + pulsing outer rim diamond while camera stays fixed.
                for k in 0..14usize {
                    let sx = 35 + ((k * 29 + snow_seed * 17) % 140);
                    let sy = 35 + ((k * 41 + snow_seed * 23) % 140);
                    for dy in 0..2 {
                        for dx in 0..2 {
                            img[[sy + dy, sx + dx, 0]] = 250;
                            img[[sy + dy, sx + dx, 1]] = 250;
                            img[[sy + dy, sx + dx, 2]] = 250;
                        }
                    }
                }
                let rim_v = if snow_seed.is_multiple_of(2) { 250u8 } else { 140u8 };
                for y in 92..120 {
                    for x in 6..28 {
                        img[[y, x, 0]] = rim_v;
                        img[[y, x, 1]] = rim_v;
                        img[[y, x, 2]] = rim_v;
                    }
                }
            }
            img
        };

        // Initial lock at 120 deg.
        let f0 = make_frame(120.0, 0);
        let p0 = tracker
            .step_headings_only_array3(Some(f0.view()), Some(10.05))
            .expect("initial 60Hz pose");
        let locked = p0.camera_heading.expect("initial cone heading");
        assert!(
            shortest_angle_delta(120.0, locked).abs() < 3.0,
            "initial lock expected ~120 deg, got {locked:.2}"
        );

        // 2 seconds of stationary snow ticks at 60 Hz must hold exact heading (zero jitter, zero Body snap).
        for step in 1..=60 {
            let fs = make_frame(120.0, step);
            let ps = tracker
                .step_headings_only_array3(Some(fs.view()), Some(10.05 + step as f64 * 0.033))
                .expect("stationary snow pose");
            assert_eq!(
                ps.camera_heading,
                Some(locked),
                "stationary snow frame {step} jittered cone: {:?} vs {locked:.2}",
                ps.camera_heading
            );
        }

        // Genuine camera turn to 155 deg unlocks immediately.
        let ft = make_frame(155.0, 61);
        let pt = tracker
            .step_headings_only_array3(Some(ft.view()), Some(12.2))
            .expect("turned pose");
        let after = pt.camera_heading.expect("turned cone heading");
        assert!(
            shortest_angle_delta(155.0, after).abs() < 8.0,
            "real camera turn must unlock immediately: got {after:.2}"
        );
    }

    #[test]
    fn paimon_bootstrapped_desktop_auto_switches_to_gamepad_and_back() {
        use gh_core::ui_layout::compute_tracker_hud_crop_union;

        let tmp = TempDirGuard::new("gh_mt_paimon_gp_switch");
        let paimon_path = tmp.0.join("paimon_tpl.npz");

        let mut canvas = Array2::<u8>::zeros((1024, 1024));
        let mut st = 0x5555_1234_9999_0001u64;
        let mut next = || {
            st = st.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            st >> 32
        };
        for y in 0..1024 {
            for x in 0..1024 {
                let xf = x as f64;
                let yf = y as f64;
                let v = 115.0
                    + 35.0 * (xf * 0.17).sin() * (yf * 0.13).cos()
                    + 30.0 * (xf * 0.31 - yf * 0.27).cos()
                    + 25.0 * ((xf * 0.07).sin() + (yf * 0.09).cos());
                canvas[[y, x]] = v.clamp(20.0, 230.0) as u8;
            }
        }
        for _ in 0..1800 {
            let cx = (next() % 980 + 22) as i32;
            let cy = (next() % 980 + 22) as i32;
            let r = (next() % 4 + 1) as i32;
            let col = if (next() & 1) == 0 {
                (next() % 40 + 200) as u8
            } else {
                (next() % 40 + 15) as u8
            };
            draw_filled_circle_u8(&mut canvas, cx, cy, r, col);
        }

        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: canvas,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = LruTerrainTileCache::from_config(TileCacheConfig {
            max_tiles: 16,
            tile_size: 256,
            npz_path: None,
            use_default_npz: false,
            disk_cache_dir: Some(tmp.0.join("tiles")),
            terrain_data: terrain,
            tile_provider: None,
            async_fetch: false,
        })
        .unwrap();

        let mut tracker = HybridMinimapTracker::new(
            Arc::new(cache),
            MinimapTrackerConfig::production_defaults(),
        )
        .unwrap()
        .with_paimon_cache_path(paimon_path);

        let (badge, _) = make_synthetic_badge_bgr_and_mask();
        let lay_desk = compute_ui_layout(1920, 1080, false).unwrap();
        let lay_gp = compute_ui_layout(1920, 1080, true).unwrap();
        let (hud_w, hud_h) = compute_tracker_hud_crop_union(1920, 1080).unwrap();
        assert_eq!((hud_w, hud_h), (347, 261));

        let mut t = 10.0;
        let wx0 = 1024.0;
        let wy0 = 1024.0;
        tracker
            .set_map_m_anchor(2, wx0, wy0, false, None, "G", Some(t))
            .unwrap();

        let paint_hud = |tr: &HybridMinimapTracker, is_gp: bool, with_paimon: bool, stamp_badge_hint: bool, step: usize| {
            let lay = if is_gp { lay_gp } else { lay_desk };
            let mw = lay.minimap_rect.width as usize;
            let (patch_opt, _) = tr.tile_cache.extract_local_patch(
                2,
                wx0 + step as f64 * 12.0,
                wy0 + step as f64 * 8.0,
                180.0,
                mw as f64 / 360.0,
            );
            let mm_sq = resize_u8(patch_opt.unwrap().view(), mw, mw, Interpolation::Linear).unwrap();
            let mm_bgr = make_circular_minimap_from_gray(mm_sq.view());
            let mut hud = Array3::<u8>::from_elem((hud_h as usize, hud_w as usize, 3), 24);
            let mx = lay.minimap_rect.x as usize;
            let my = lay.minimap_rect.y as usize;
            hud.slice_mut(s![my..my + mw, mx..mx + mw, ..]).assign(&mm_bgr);
            if with_paimon {
                let pw = lay.paimon_rect.width as usize;
                let ph = lay.paimon_rect.height as usize;
                let mut badge_scaled = if (ph, pw) == (77, 68) {
                    badge.clone()
                } else {
                    resize_u8_hwc(badge.view(), pw, ph, Interpolation::Area).unwrap()
                };
                if stamp_badge_hint {
                    // Simulate PS5 Options / Xbox Menu prompt occluding bottom ~22% of Gamepad Paimon.
                    let start_y = (ph * 78) / 100;
                    for y in start_y..ph {
                        for x in (pw / 5)..((pw * 4) / 5) {
                            badge_scaled[[y, x, 0]] = 18;
                            badge_scaled[[y, x, 1]] = 20;
                            badge_scaled[[y, x, 2]] = 22;
                        }
                    }
                }
                let px = lay.paimon_rect.x as usize;
                let py = lay.paimon_rect.y as usize;
                hud.slice_mut(s![py..py + ph, px..px + pw, ..])
                    .assign(&badge_scaled);
            }
            hud
        };

        // 1. Bootstrap Paimon cleanly on Desktop 1080p.
        for i in 1..=5 {
            t += 0.2;
            let hud = paint_hud(&tracker, false, true, false, i);
            let pose = tracker
                .step_from_hud_array3(Some(hud.view()), 1920, 1080, Some(t), false, None)
                .unwrap();
            assert_eq!(pose.state, TrackerState::Tracking);
        }
        assert!(tracker.has_paimon_tpl());
        assert!(!tracker.active_gamepad_hud());

        // 2. Switch game to Controller HUD (with bottom button badge) while caller still passes gamepad_mode=false.
        t += 0.2;
        let hud_gp = paint_hud(&tracker, true, true, true, 6);
        let pose_gp = tracker
            .step_from_hud_array3(Some(hud_gp.view()), 1920, 1080, Some(t), false, None)
            .unwrap();
        assert!(tracker.active_gamepad_hud(), "must auto-switch to Gamepad HUD");
        assert_ne!(pose_gp.match_method, "paimon_pause");
        assert_eq!(pose_gp.state, TrackerState::Tracking);
        let active_rect = tracker.minimap_capture_rect_active(1920, 1080).unwrap();
        assert_eq!(
            (active_rect.width, active_rect.height),
            (lay_gp.minimap_rect.width, lay_gp.minimap_rect.height)
        );
        assert!(
            (active_rect.x - lay_gp.minimap_rect.x).abs() <= 2
                && (active_rect.y - lay_gp.minimap_rect.y).abs() <= 2,
            "Gamepad capture rect {active_rect:?} drifted from {:?}",
            lay_gp.minimap_rect
        );

        // 3. Removing Paimon while on Gamepad HUD must still pause.
        t += 0.2;
        let hud_gp_no_p = paint_hud(&tracker, true, false, false, 7);
        let pose_pause = tracker
            .step_from_hud_array3(Some(hud_gp_no_p.view()), 1920, 1080, Some(t), false, None)
            .unwrap();
        assert_eq!(pose_pause.match_method, "paimon_pause");

        // 4. Switch back to Desktop HUD -> auto-switches back cleanly.
        t += 0.2;
        let hud_desk_back = paint_hud(&tracker, false, true, false, 8);
        let pose_desk_back = tracker
            .step_from_hud_array3(Some(hud_desk_back.view()), 1920, 1080, Some(t), false, None)
            .unwrap();
        assert!(!tracker.active_gamepad_hud(), "must auto-switch back to Desktop HUD");
        assert_ne!(pose_desk_back.match_method, "paimon_pause");
        assert_eq!(pose_desk_back.state, TrackerState::Tracking);
    }

    #[test]
    fn pre_bootstrap_auto_switches_to_gamepad_hud_via_minimap_gate_and_arrow() {
        use crate::ops::{Point2i, morph::draw_filled_convex_poly_u8};
        use gh_core::ui_layout::compute_tracker_hud_crop_union;

        let tmp = TempDirGuard::new("gh_mt_pre_gp_switch");
        let cache = make_empty_cache(&tmp.0);
        let mut tracker =
            HybridMinimapTracker::new(cache, MinimapTrackerConfig::production_defaults()).unwrap();
        assert!(!tracker.has_paimon_tpl());

        let lay_gp = compute_ui_layout(1920, 1080, true).unwrap();
        let (hud_w, hud_h) = compute_tracker_hud_crop_union(1920, 1080).unwrap();

        let make_gp_hud = |offset_px: f64| -> Array3<u8> {
            let mw = lay_gp.minimap_rect.width as usize;
            let mut base = Array2::<u8>::zeros((mw, mw));
            for y in 0..mw {
                for x in 0..mw {
                    let xf = x as f64 + offset_px;
                    let yf = y as f64;
                    let v = 100.0
                        + 40.0 * (xf * 0.16).sin() * (yf * 0.14).cos()
                        + 30.0 * (xf * 0.29).cos();
                    base[[y, x]] = v.clamp(25.0, 225.0) as u8;
                }
            }
            let mut mm_bgr = make_circular_minimap_from_gray(base.view());
            // Draw cyan player arrow at minimap center so extract_player_arrow_360 succeeds (>= 0.55).
            let c = mw as f64 * 0.5;
            let su = mw as f64 / 212.0;
            let nose = Point2i {
                x: c.round() as i32,
                y: (c - 13.0 * su).round() as i32,
            };
            let w_left = Point2i {
                x: (c - 8.5 * su).round() as i32,
                y: (c + 9.0 * su).round() as i32,
            };
            let notch = Point2i {
                x: c.round() as i32,
                y: (c + 4.0 * su).round() as i32,
            };
            let w_right = Point2i {
                x: (c + 8.5 * su).round() as i32,
                y: (c + 9.0 * su).round() as i32,
            };
            let mut mask = Array2::<u8>::zeros((mw, mw));
            draw_filled_convex_poly_u8(&mut mask, &[nose, w_left, notch], 255);
            draw_filled_convex_poly_u8(&mut mask, &[nose, notch, w_right], 255);
            for y in 0..mw {
                for x in 0..mw {
                    if mask[[y, x]] > 0 {
                        mm_bgr[[y, x, 0]] = 255;
                        mm_bgr[[y, x, 1]] = 240;
                        mm_bgr[[y, x, 2]] = 0;
                    }
                }
            }

            let mut hud = Array3::<u8>::from_elem((hud_h as usize, hud_w as usize, 3), 24);
            let mx = lay_gp.minimap_rect.x as usize;
            let my = lay_gp.minimap_rect.y as usize;
            hud.slice_mut(s![my..my + mw, mx..mx + mw, ..]).assign(&mm_bgr);
            hud
        };

        // Blank frame must NOT trigger a switch.
        let blank = Array3::<u8>::from_elem((hud_h as usize, hud_w as usize, 3), 20);
        let _ = tracker
            .step_from_hud_array3(Some(blank.view()), 1920, 1080, Some(1.0), false, None)
            .unwrap();
        assert!(!tracker.active_gamepad_hud());

        // Single GP frame sets streak = 1 (still Desktop until confirmed across 2 frames).
        let gp1 = make_gp_hud(0.0);
        let _ = tracker
            .step_from_hud_array3(Some(gp1.view()), 1920, 1080, Some(1.2), false, None)
            .unwrap();
        assert!(!tracker.active_gamepad_hud());

        // Second GP frame confirms switch to Gamepad HUD!
        let gp2 = make_gp_hud(1.0);
        let pose2 = tracker
            .step_from_hud_array3(Some(gp2.view()), 1920, 1080, Some(1.4), false, None)
            .unwrap();
        assert!(tracker.active_gamepad_hud());
        assert_ne!(pose2.match_method, "gate_rejected");
    }

    #[test]
    fn pre_bootstrap_soft_cyan_arrow_switches_to_gamepad_and_desktop_stays_desktop() {
        use crate::ops::{Point2i, morph::draw_filled_convex_poly_u8};
        use gh_core::ui_layout::compute_tracker_hud_crop_union;

        let make_hud_with_arrow = |gamepad: bool, bgr_color: [u8; 3], offset: f64| -> Array3<u8> {
            let lay = compute_ui_layout(1920, 1080, gamepad).unwrap();
            let (hud_w, hud_h) = compute_tracker_hud_crop_union(1920, 1080).unwrap();
            let mw = lay.minimap_rect.width as usize;
            let mut base = Array2::<u8>::zeros((mw, mw));
            for y in 0..mw {
                for x in 0..mw {
                    let xf = x as f64 + offset;
                    let v = 135.0 + 35.0 * (xf * 0.16).sin() * ((y as f64) * 0.14).cos();
                    base[[y, x]] = v.clamp(35.0, 225.0) as u8;
                }
            }
            let mut mm_bgr = make_circular_minimap_from_gray(base.view());
            let c = mw as f64 * 0.5;
            let su = mw as f64 / 212.0;
            let nose = Point2i {
                x: c.round() as i32,
                y: (c - 15.0 * su).round() as i32,
            };
            let w_left = Point2i {
                x: (c - 10.0 * su).round() as i32,
                y: (c + 10.0 * su).round() as i32,
            };
            let notch = Point2i {
                x: c.round() as i32,
                y: (c + 5.0 * su).round() as i32,
            };
            let w_right = Point2i {
                x: (c + 10.0 * su).round() as i32,
                y: (c + 10.0 * su).round() as i32,
            };
            let mut mask = Array2::<u8>::zeros((mw, mw));
            draw_filled_convex_poly_u8(&mut mask, &[nose, w_left, notch], 255);
            draw_filled_convex_poly_u8(&mut mask, &[nose, notch, w_right], 255);
            for y in 0..mw {
                for x in 0..mw {
                    if mask[[y, x]] > 0 {
                        mm_bgr[[y, x, 0]] = bgr_color[0];
                        mm_bgr[[y, x, 1]] = bgr_color[1];
                        mm_bgr[[y, x, 2]] = bgr_color[2];
                    }
                }
            }
            let mut hud = Array3::<u8>::from_elem((hud_h as usize, hud_w as usize, 3), 24);
            let mx = lay.minimap_rect.x as usize;
            let my = lay.minimap_rect.y as usize;
            hud.slice_mut(s![my..my + mw, mx..mx + mw, ..]).assign(&mm_bgr);
            hud
        };

        // 1) Soft snow-glare cyan arrow (B=225, G=200, R=105) in Gamepad layout must still
        // auto-switch pre-bootstrap after 2 frames even when strict HSV saturation filter misses it.
        let tmp = TempDirGuard::new("gh_mt_pre_gp_soft");
        let mut tr_gp = HybridMinimapTracker::new(
            make_empty_cache(&tmp.0),
            MinimapTrackerConfig::production_defaults(),
        )
        .unwrap();
        for (idx, off) in [0.0, 2.0].iter().enumerate() {
            let frame = make_hud_with_arrow(true, [225, 200, 105], *off);
            let _ = tr_gp
                .step_from_hud_array3(
                    Some(frame.view()),
                    1920,
                    1080,
                    Some(1.0 + idx as f64 * 0.2),
                    false,
                    None,
                )
                .unwrap();
        }
        assert!(tr_gp.active_gamepad_hud());

        // 2) Normal Desktop HUD with centered cyan arrow must stay on Desktop pre-bootstrap.
        let tmp2 = TempDirGuard::new("gh_mt_pre_dt_stay");
        let mut tr_dt = HybridMinimapTracker::new(
            make_empty_cache(&tmp2.0),
            MinimapTrackerConfig::production_defaults(),
        )
        .unwrap();
        for (idx, off) in [0.0, 2.0, 4.0].iter().enumerate() {
            let frame = make_hud_with_arrow(false, [255, 240, 20], *off);
            let _ = tr_dt
                .step_from_hud_array3(
                    Some(frame.view()),
                    1920,
                    1080,
                    Some(1.0 + idx as f64 * 0.2),
                    false,
                    None,
                )
                .unwrap();
        }
        assert!(!tr_dt.active_gamepad_hud());
    }

    fn encode_rgba_png(img: &image::ImageBuffer<image::Rgba<u8>, Vec<u8>>) -> Vec<u8> {
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        buf
    }

    struct MockUgFloorProvider {
        overlays: HashMap<(i32, i32, i32), Vec<u8>>,
    }

    impl UndergroundOverlaySource for MockUgFloorProvider {
        fn get_overlay_bytes(&self, map_id: i32, floor_spec: &str, _async_fetch: bool) -> Option<Vec<u8>> {
            if let Some((g_s, f_s)) = floor_spec.split_once(':')
                && let (Ok(gid), Ok(fid)) = (g_s.parse::<i32>(), f_s.parse::<i32>())
                && let Some(bytes) = self.overlays.get(&(map_id, gid, fid))
            {
                return Some(bytes.clone());
            }
            if let Ok(fid) = floor_spec.parse::<i32>() {
                for (&(m, _, f), bytes) in &self.overlays {
                    if m == map_id && f == fid {
                        return Some(bytes.clone());
                    }
                }
            }
            None
        }
    }

    fn build_textured_gray(h: usize, w: usize, freq_a: f64, freq_b: f64, phase: f64) -> Array2<u8> {
        let mut arr = Array2::<u8>::zeros((h, w));
        for y in 0..h {
            let yf = y as f64;
            for x in 0..w {
                let xf = x as f64;
                let v = 128.0
                    + 55.0 * (xf * freq_a + phase).sin() * (yf * freq_b - phase).cos()
                    + 35.0 * ((xf - yf) * (freq_a * 1.7)).cos();
                arr[[y, x]] = v.clamp(25.0, 240.0) as u8;
            }
        }
        arr
    }

    fn make_rgba_png_from_fn(
        w: u32,
        h: u32,
        mut px_fn: impl FnMut(u32, u32) -> [u8; 4],
    ) -> Vec<u8> {
        let mut img = image::ImageBuffer::<image::Rgba<u8>, Vec<u8>>::new(w, h);
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(x, y, image::Rgba(px_fn(x, y)));
            }
        }
        encode_rgba_png(&img)
    }

    #[test]
    fn extract_ug_composite_patch_blends_active_lower_sibling_and_surface() {
        let tmp = TempDirGuard::new("gh_mt_comp_blend");
        let surface = Array2::<u8>::from_elem((1024, 1024), 100);
        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: surface,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );

        let mm_json = r#"{
            "version": "4.0.0",
            "maps": {
                "2": {
                    "id": 2,
                    "name": "Teyvat",
                    "point_groups": [{
                        "id": 144,
                        "map_id": 2,
                        "name": "Natlan Cave",
                        "floors": [
                            {
                                "id": 185,
                                "floor_name": "B1",
                                "floor_short": "B1",
                                "index": 0,
                                "overlay": {"url": "https://x/185.png", "l_x": 984.0, "l_y": 984.0, "r_x": 1064.0, "r_y": 1064.0}
                            },
                            {
                                "id": 186,
                                "floor_name": "B2",
                                "floor_short": "B2",
                                "index": 1,
                                "overlay": {"url": "https://x/186.png", "l_x": 924.0, "l_y": 924.0, "r_x": 1124.0, "r_y": 1124.0}
                            }
                        ]
                    }]
                }
            }
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(mm_json).unwrap());

        let png_185 = make_rgba_png_from_fn(80, 80, |x, y| {
            if (20..60).contains(&x) && (20..60).contains(&y) {
                [220, 220, 220, 255]
            } else {
                [220, 220, 220, 0]
            }
        });
        let png_186 = make_rgba_png_from_fn(200, 200, |_, _| [200, 200, 200, 255]);
        let mut overlays = HashMap::new();
        overlays.insert((2, 144, 185), png_185);
        overlays.insert((2, 144, 186), png_186);

        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::production_defaults())
            .unwrap()
            .with_multimap_db(db)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays }));

        let seq0 = tracker.ug_overlay_load_seq;
        let (comp_opt, _, pending) = tracker.extract_ug_composite_patch(2, 185, 1024.0, 1024.0, 150.0, 1.0);
        assert!(!pending);
        assert!(tracker.ug_overlay_load_seq >= seq0 + 2);
        let comp = comp_opt.expect("composite patch should build");
        let (ch, cw) = comp.dim();
        assert_eq!((ch, cw), (300, 300));
        // Center (1024,1024) -> active floor 185 at 1.0x (~220)
        assert!(comp[[150, 150]] >= 215, "active={}", comp[[150, 150]]);
        // Exposed lower sibling 186 ring (~70 px from center, still inside [924..1124]) -> 0.65 * 200 = 130
        assert!(
            (comp[[150, 80]] as i32 - 130).abs() <= 4,
            "sibling={}",
            comp[[150, 80]]
        );
        // Outside 186 -> dimmed surface 0.38 * 100 = 38
        assert!(
            (comp[[10, 10]] as i32 - 38).abs() <= 4,
            "surface={}",
            comp[[10, 10]]
        );
    }

    #[test]
    fn verify_active_floor_composite_stacked_small_cave_and_surface_negative() {
        let tmp = TempDirGuard::new("gh_mt_verify_floor");
        let surf_raster = build_textured_gray(1024, 1024, 0.21, 0.17, 0.2);
        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: surf_raster,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );

        let mm_json = r#"{
            "version": "4.0.0",
            "maps": {
                "2": {
                    "id": 2,
                    "name": "Teyvat",
                    "point_groups": [{
                        "id": 144,
                        "map_id": 2,
                        "name": "Stacked Cave",
                        "floors": [
                            {
                                "id": 185,
                                "floor_name": "B1",
                                "floor_short": "B1",
                                "index": 0,
                                "overlay": {"url": "https://x/185.png", "l_x": 964.0, "l_y": 964.0, "r_x": 1084.0, "r_y": 1084.0}
                            },
                            {
                                "id": 186,
                                "floor_name": "B2",
                                "floor_short": "B2",
                                "index": 1,
                                "overlay": {"url": "https://x/186.png", "l_x": 884.0, "l_y": 884.0, "r_x": 1164.0, "r_y": 1164.0}
                            }
                        ]
                    }]
                }
            }
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(mm_json).unwrap());

        let pat_185 = build_textured_gray(120, 120, 0.37, 0.29, 1.3);
        let pat_186 = build_textured_gray(280, 280, 0.11, 0.43, 2.7);
        // Upper small island (opaque on [25..95]x[25..95] => 70x70 = 15% of 180x180 City minimap).
        let png_185 = make_rgba_png_from_fn(120, 120, |x, y| {
            let v = pat_185[[y as usize, x as usize]];
            let a = if (25..95).contains(&x) && (25..95).contains(&y) { 255 } else { 0 };
            [v, v, v, a]
        });
        let png_186 = make_rgba_png_from_fn(280, 280, |x, y| {
            let v = pat_186[[y as usize, x as usize]];
            [v, v, v, 255]
        });
        let mut overlays = HashMap::new();
        overlays.insert((2, 144, 185), png_185.clone());
        overlays.insert((2, 144, 186), png_186);

        let mut tracker = HybridMinimapTracker::new(cache.clone(), MinimapTrackerConfig::production_defaults())
            .unwrap()
            .with_multimap_db(db)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays }));
        tracker.span_confirmed = true;
        tracker.confirmed_span_world = 180.0;

        // Case A: Small upper B1 (185) over B2 (186) -> must switch from wrong B2 to B1.
        let (mm_185_opt, _, _) = tracker.extract_ug_composite_patch(2, 185, 1024.0, 1024.0, 90.0, 1.0);
        let mm_185 = mm_185_opt.unwrap();
        tracker.fsm.set_anchor(2, 1024.0, 1024.0, 1.0, true, Some(186), "B2").unwrap();
        assert!(!tracker.verify_active_floor_composite(mm_185.view(), 2, 1024.0, 1024.0, None, 1.2, false));
        assert!(tracker.verify_active_floor_composite(mm_185.view(), 2, 1024.0, 1024.0, None, 1.4, false));
        assert_eq!(tracker.fsm.floor_id, Some(185));

        // Case C (Negative): Surface above cave -> must stay on G, never false-trigger cave.
        let (surf_mm_opt, _) = cache.extract_local_patch(2, 1024.0, 1024.0, 90.0, 1.0);
        let surf_mm = surf_mm_opt.unwrap();
        tracker.fsm.set_anchor(2, 1024.0, 1024.0, 2.0, false, None, "G").unwrap();
        for k in 0..4 {
            assert!(!tracker.verify_active_floor_composite(
                surf_mm.view(),
                2,
                1024.0,
                1024.0,
                None,
                2.2 + k as f64 * 0.2,
                false
            ));
        }
        assert!(!tracker.fsm.is_underground);

        // Case B: Small floating cave (184 L1) surrounded by 0.38x surface -> switches G -> L1.
        let mm_single = r#"{
            "version": "4.0.0",
            "maps": {
                "2": {
                    "id": 2,
                    "name": "Teyvat",
                    "point_groups": [{
                        "id": 143,
                        "map_id": 2,
                        "name": "Floating",
                        "floors": [{
                            "id": 184,
                            "floor_name": "L1",
                            "floor_short": "L1",
                            "index": 0,
                            "overlay": {"url": "https://x/184.png", "l_x": 964.0, "l_y": 964.0, "r_x": 1084.0, "r_y": 1084.0}
                        }]
                    }]
                }
            }
        }"#;
        let db_single = Arc::new(MultimapDb::from_json_str(mm_single).unwrap());
        let mut ov_single = HashMap::new();
        ov_single.insert((2, 143, 184), png_185);
        let mut tr_single = HybridMinimapTracker::new(cache, MinimapTrackerConfig::production_defaults())
            .unwrap()
            .with_multimap_db(db_single)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays: ov_single }));
        tr_single.span_confirmed = true;
        tr_single.confirmed_span_world = 180.0;
        let (mm_184, _, _) = tr_single.extract_ug_composite_patch(2, 184, 1024.0, 1024.0, 90.0, 1.0);
        let mm_184 = mm_184.unwrap();
        tr_single.fsm.set_anchor(2, 1024.0, 1024.0, 1.0, false, None, "G").unwrap();
        assert!(!tr_single.verify_active_floor_composite(mm_184.view(), 2, 1024.0, 1024.0, None, 1.2, false));
        assert!(tr_single.verify_active_floor_composite(mm_184.view(), 2, 1024.0, 1024.0, None, 1.4, false));
        assert!(tr_single.fsm.is_underground);
        assert_eq!(tr_single.fsm.floor_id, Some(184));
    }

    #[test]
    fn pause_map_m_open_preserves_anchor_and_grace_window() {
        let tmp = TempDirGuard::new("gh_mt_map_m_grace");
        let mut tracker = HybridMinimapTracker::new(
            make_empty_cache(&tmp.0),
            MinimapTrackerConfig::production_defaults(),
        )
        .unwrap();

        tracker
            .set_map_m_anchor(2, 1024.0, 1024.0, true, Some(185), "B1", Some(10.0))
            .unwrap();
        assert!(tracker.anchored_while_map_m_open);
        assert!(tracker.is_within_map_m_grace(1024.0, 1024.0, 11.5));
        assert!(tracker.is_within_map_m_grace(1040.0, 1024.0, 12.0));
        assert!(!tracker.is_within_map_m_grace(1024.0, 1024.0, 13.0));
        assert!(!tracker.is_within_map_m_grace(1060.0, 1024.0, 11.5));

        // pause("map_m_open") preserves teleport/fade recovery arming AND refreshes the floor grace
        // window to 2.5s past M-Map close.
        let p_m1 = tracker.pause(Some(11.0), "map_m_open", 0.0).unwrap();
        assert!(tracker.pause_start_ts.is_some());
        assert!(tracker.just_resumed_from_pause);
        assert_eq!(p_m1.floor_id, Some(185));

        let _ = tracker.pause(Some(12.5), "map_m_open", 0.0).unwrap();
        assert!(tracker.long_pause_pending);
        assert!(tracker.is_within_map_m_grace(1024.0, 1024.0, 14.5));
        assert!(!tracker.is_within_map_m_grace(1024.0, 1024.0, 15.5));
    }

    #[test]
    fn manual_anchor_and_floor_lock_lifecycle() {
        let tmp = TempDirGuard::new("gh_mt_manual_lock");
        let surf_raster = build_textured_gray(1024, 1024, 0.21, 0.17, 0.2);
        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: surf_raster,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let mm_json = r#"{
            "version": "4.0.0",
            "maps": {
                "2": {
                    "id": 2,
                    "name": "Teyvat",
                    "point_groups": [{
                        "id": 144,
                        "map_id": 2,
                        "name": "Lock Cave",
                        "floors": [{
                            "id": 185,
                            "floor_name": "B1",
                            "floor_short": "B1",
                            "index": 0,
                            "overlay": {"url": "https://x/185.png", "l_x": 980.0, "l_y": 980.0, "r_x": 1060.0, "r_y": 1060.0}
                        }]
                    }]
                }
            }
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(mm_json).unwrap());
        let png_185 = make_rgba_png_from_fn(80, 80, |x, y| {
            let v = (((x * 13 + y * 29) % 180) + 40) as u8;
            [v, v, v, 255]
        });
        let mut overlays = HashMap::new();
        overlays.insert((2, 144, 185), png_185);

        let mut tracker = HybridMinimapTracker::new(cache.clone(), MinimapTrackerConfig::production_defaults())
            .unwrap()
            .with_multimap_db(db)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays }));
        tracker.span_confirmed = true;
        tracker.confirmed_span_world = 180.0;

        // 1. Set manual anchor with floor lock -> stays locked even on pure surface minimap nearby.
        tracker
            .set_manual_anchor(2, 1024.0, 1024.0, true, Some(185), "B1", true, Some(20.0))
            .unwrap();
        assert!(tracker.manual_floor_locked());
        assert_eq!(tracker.fsm.floor_id, Some(185));

        let surf_mm = cache.extract_local_patch(2, 1024.0, 1024.0, 90.0, 1.0).0.unwrap();
        for k in 0..4 {
            assert!(!tracker.verify_active_floor_composite(
                surf_mm.view(),
                2,
                1024.0,
                1024.0,
                None,
                20.2 + k as f64 * 0.2,
                false
            ));
        }
        assert!(tracker.manual_floor_locked());
        assert_eq!(tracker.fsm.floor_id, Some(185));

        // 2. Moving >200w outside the locked floor's bounds auto-unlocks.
        assert!(!tracker.verify_active_floor_composite(
            surf_mm.view(),
            2,
            1350.0,
            1024.0,
            None,
            21.2,
            false
        ));
        assert!(!tracker.manual_floor_locked());

        // 3. Explicit clear_manual_floor_lock & set_map_m_anchor both clear the lock.
        tracker
            .set_manual_anchor(2, 1024.0, 1024.0, true, Some(185), "B1", true, Some(22.0))
            .unwrap();
        assert!(tracker.clear_manual_floor_lock());
        assert!(!tracker.manual_floor_locked());

        tracker
            .set_manual_anchor(2, 1024.0, 1024.0, true, Some(185), "B1", true, Some(23.0))
            .unwrap();
        assert!(tracker.manual_floor_locked());
        tracker
            .set_map_m_anchor(2, 1024.0, 1024.0, false, None, "G", Some(24.0))
            .unwrap();
        assert!(!tracker.manual_floor_locked());
    }

    #[test]
    fn step_core_sobel_fallback_uses_active_floor_after_layer_probe() {
        let tmp = TempDirGuard::new("gh_mt_stale_cell_sobel");
        let surf_raster = build_textured_gray(1024, 1024, 0.05, 0.05, 0.0);
        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: surf_raster,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );

        let mm_json = r#"{
            "version": "4.0.0",
            "maps": {
                "2": {
                    "id": 2,
                    "name": "Teyvat",
                    "point_groups": [{
                        "id": 144,
                        "map_id": 2,
                        "name": "Stacked Bureau",
                        "floors": [
                            {
                                "id": 185,
                                "floor_name": "B1",
                                "floor_short": "B1",
                                "index": 0,
                                "overlay": {"url": "https://x/185.png", "l_x": 800.0, "l_y": 800.0, "r_x": 1248.0, "r_y": 1248.0}
                            },
                            {
                                "id": 186,
                                "floor_name": "B2",
                                "floor_short": "B2",
                                "index": 1,
                                "overlay": {"url": "https://x/186.png", "l_x": 800.0, "l_y": 800.0, "r_x": 1248.0, "r_y": 1248.0}
                            }
                        ]
                    }]
                }
            }
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(mm_json).unwrap());

        let mut base = Array2::<u8>::from_elem((448, 448), 55);
        for y in 0..448usize {
            for x in 0..448usize {
                let dx = x as f64 - 224.0;
                let dy = y as f64 - 224.0;
                let ring = ((dx * 0.14).sin() + (dy * 0.11).cos()) * 20.0;
                base[[y, x]] = (65.0 + ring).clamp(25.0, 230.0) as u8;
            }
        }
        // Distinct non-periodic tunnel features around center (224, 224) so Sobel has a unique peak.
        for y in 185..245usize {
            for x in 190..260usize {
                if ((200..=214).contains(&x) && (195..=238).contains(&y))
                    || ((214..=250).contains(&x) && (212..=226).contains(&y))
                {
                    base[[y, x]] = 225;
                }
            }
        }
        draw_filled_circle_u8(&mut base, 206, 202, 9, 235);
        draw_filled_circle_u8(&mut base, 246, 234, 7, 195);

        let png_185 = make_rgba_png_from_fn(448, 448, |x, y| {
            let v = base[[y as usize, x as usize]];
            [v, v, v, 255]
        });
        let png_186 = make_rgba_png_from_fn(448, 448, |x, y| {
            let sx = (x as usize + 14).min(447);
            let v = base[[y as usize, sx]];
            [v, v, v, 255]
        });
        let mut overlays = HashMap::new();
        overlays.insert((2, 144, 185), png_185);
        overlays.insert((2, 144, 186), png_186);

        let mut cfg = MinimapTrackerConfig::production_defaults();
        cfg.sift_min_inliers = 999; // Force SIFT miss on both 185 & 186 so 5B runs and falls back to 6 (hd_sobel).
        cfg.enable_interframe_sobel = false;

        let mut tracker = HybridMinimapTracker::new(cache, cfg)
            .unwrap()
            .with_multimap_db(db)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays }));
        tracker
            .set_map_m_anchor(2, 1024.0, 1024.0, true, Some(185), "B1", Some(10.0))
            .unwrap();
        tracker.span_confirmed = true;
        tracker.confirmed_span_world = 180.0;
        tracker.consecutive_sift_misses = 1;

        let (patch_185, _, _) = tracker.extract_ug_pure_patch(2, 185, 1024.0, 1024.0, 90.0, 1.0);
        let mm_sq = resize_u8(patch_185.unwrap().view(), 218, 218, Interpolation::Linear).unwrap();
        let mm_bgr = make_circular_minimap_from_gray(mm_sq.view());

        let pose = tracker
            .step_array3(Some(mm_bgr.view()), Some(10.1), None)
            .unwrap();
        assert_eq!(pose.state, TrackerState::Tracking);
        assert_eq!(pose.match_method, "hd_sobel");
        assert_eq!(pose.floor_id, Some(185));
        let err = (pose.world_x.unwrap() - 1024.0).hypot(pose.world_y.unwrap() - 1024.0);
        assert!(err < 3.0, "expected active floor 185 near (1024, 1024), got ({:?}, {:?}), err={err:.2}w", pose.world_x, pose.world_y);

        // Photometric veto helper must score the true anchor far above a 40w-shifted false jump.
        let cur_z = tracker
            .eval_ug_composite_zncc(mm_sq.view(), 2, 185, 1024.0, 1024.0, 180.0, 0.0)
            .unwrap();
        let jump_z = tracker
            .eval_ug_composite_zncc(mm_sq.view(), 2, 185, 1024.0, 1064.0, 180.0, 0.0)
            .unwrap();
        assert!(
            cur_z >= jump_z + 0.20,
            "expected true anchor ZNCC ({cur_z:.3}) >= 40w jump ZNCC ({jump_z:.3}) + 0.20"
        );
    }

    #[test]
    fn ug_sobel_with_sift_misses_accepts_photometrically_verified_match_and_rejects_false_jump() {
        let tmp = TempDirGuard::new("gh_mt_ug_sobel_zncc");
        let surf_raster = build_textured_gray(1024, 1024, 0.04, 0.04, 0.0);
        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: surf_raster,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );

        let mm_json = r#"{
            "version": "4.0.0",
            "maps": {
                "2": {
                    "id": 2,
                    "name": "Teyvat",
                    "point_groups": [{
                        "id": 144,
                        "map_id": 2,
                        "name": "Stacked Bureau",
                        "floors": [{
                            "id": 185,
                            "floor_name": "B1",
                            "floor_short": "B1",
                            "index": 0,
                            "overlay": {"url": "https://x/185.png", "l_x": 800.0, "l_y": 800.0, "r_x": 1248.0, "r_y": 1248.0}
                        }]
                    }]
                }
            }
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(mm_json).unwrap());

        let mut base = Array2::<u8>::from_elem((448, 448), 55);
        for y in 0..448usize {
            for x in 0..448usize {
                let dx = x as f64 - 224.0;
                let dy = y as f64 - 224.0;
                let ring = ((dx * 0.14).sin() + (dy * 0.11).cos()) * 22.0;
                base[[y, x]] = (70.0 + ring).clamp(25.0, 230.0) as u8;
            }
        }
        draw_filled_circle_u8(&mut base, 204, 200, 10, 235);
        draw_filled_circle_u8(&mut base, 248, 234, 8, 200);
        // Leave left half of the map transparent so pure_patch sees an artificial alpha cliff
        // while the live minimap blends dimmed surface (`0.38x`) underneath (mirroring real caves).
        let png_185 = make_rgba_png_from_fn(448, 448, |x, y| {
            let v = base[[y as usize, x as usize]];
            if x >= 210 {
                [v, v, v, 255]
            } else {
                [0, 0, 0, 0]
            }
        });
        let mut overlays = HashMap::new();
        overlays.insert((2, 144, 185), png_185);

        let mut cfg = MinimapTrackerConfig::production_defaults();
        cfg.sift_min_inliers = 999; // Force SIFT miss cleanly.
        cfg.enable_interframe_sobel = false;
        cfg.enable_auto_layer = false;

        let mut tracker = HybridMinimapTracker::new(cache, cfg)
            .unwrap()
            .with_multimap_db(db)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays }));
        tracker
            .set_map_m_anchor(2, 1024.0, 1024.0, true, Some(185), "B1", Some(10.0))
            .unwrap();
        tracker.span_confirmed = true;
        tracker.confirmed_span_world = 180.0;
        tracker.consecutive_sift_misses = 2; // Triggers `ug_strict_sobel`.

        let (patch_185, _, _) = tracker.extract_ug_composite_patch(2, 185, 1024.0, 1024.0, 90.0, 1.0);
        let mm_raw = resize_u8(patch_185.unwrap().view(), 218, 218, Interpolation::Linear).unwrap();
        let mut mm_noisy = mm_raw.clone();
        for (px, py) in [(66i32, 74i32), (154, 72), (146, 152), (70, 148), (112, 54), (160, 118)] {
            draw_filled_circle_u8(&mut mm_noisy, px, py, 7, 245);
            draw_filled_circle_u8(&mut mm_noisy, px, py, 4, 25);
        }
        let mm_bgr = make_circular_minimap_from_gray(mm_noisy.view());

        let pose_ok = tracker
            .step_array3(Some(mm_bgr.view()), Some(10.1), None)
            .unwrap();
        assert_eq!(pose_ok.state, TrackerState::Tracking);
        assert_eq!(
            pose_ok.match_method, "hd_sobel",
            "expected photometric ZNCC verification to accept genuine underground Sobel match even with noisy gradients (< 0.58) and consecutive_sift_misses >= 2, got {}",
            pose_ok.match_method
        );
        assert!(
            pose_ok.confidence < 0.58,
            "test fixture must exercise 0.34..0.58 Sobel band (got conf={:.3})",
            pose_ok.confidence
        );
        assert!(pose_ok.should_broadcast_web);
        let err = (pose_ok.world_x.unwrap() - 1024.0).hypot(pose_ok.world_y.unwrap() - 1024.0);
        assert!(err < 4.0, "expected true anchor lock (<4w), got err={err:.2}w");

        // Now present a non-matching orthogonal/checkerboard frame while consecutive_sift_misses >= 2:
        // even if synthetic edges correlate on Sobel, composite ZNCC (< 0.45) must reject it.
        tracker.consecutive_sift_misses = 2;
        tracker.sift_interframe_budget = 0;
        let mm_wrong = Array2::from_shape_fn((218, 218), |(y, x)| {
            let rx = (x as isize - 109) as f64;
            let ry = (y as isize - 109) as f64;
            if rx.abs() < 42.0 && ry.abs() < 42.0 {
                210
            } else {
                45
            }
        });
        let mm_wrong_bgr = make_circular_minimap_from_gray(mm_wrong.view());
        let pose_rej = tracker
            .step_array3(Some(mm_wrong_bgr.view()), Some(10.2), None)
            .unwrap();
        assert_ne!(
            pose_rej.match_method, "hd_sobel",
            "expected mismatched underground frame to be rejected by photometric ZNCC gate"
        );
        assert!(!pose_rej.should_broadcast_web);
    }

    #[test]
    fn verify_active_floor_composite_rejects_dimmed_bright_upper_cloud_overlay() {
        let tmp = TempDirGuard::new("gh_mt_bright_cloud");
        let surf_raster = build_textured_gray(1024, 1024, 0.19, 0.23, 0.5);
        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: surf_raster,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );

        let mm_json = r#"{
            "version": "4.0.0",
            "maps": {
                "2": {
                    "id": 2,
                    "name": "Teyvat",
                    "point_groups": [{
                        "id": 233,
                        "map_id": 2,
                        "name": "Cloud Palace",
                        "floors": [
                            {
                                "id": 342,
                                "floor_name": "L1",
                                "floor_short": "L1",
                                "index": 0,
                                "overlay": {"url": "https://x/342.png", "l_x": 924.0, "l_y": 924.0, "r_x": 1124.0, "r_y": 1124.0}
                            },
                            {
                                "id": 338,
                                "floor_name": "L5",
                                "floor_short": "L5",
                                "index": 1,
                                "overlay": {"url": "https://x/338.png", "l_x": 924.0, "l_y": 924.0, "r_x": 1124.0, "r_y": 1124.0}
                            }
                        ]
                    }]
                }
            }
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(mm_json).unwrap());

        // Upper floor 342: bright cloud ring (~215) with transparent center (±14 px around center).
        let png_342 = make_rgba_png_from_fn(200, 200, |x, y| {
            let dx = x as isize - 100;
            let dy = y as isize - 100;
            if dx.abs() <= 14 && dy.abs() <= 14 {
                [215, 215, 215, 0]
            } else {
                let v = (212 + ((x * 3 + y * 5) % 8)) as u8;
                [v, v, v, 255]
            }
        });
        // Active lower floor 338: darker rich texture (~150) covering the player center.
        let pat_338 = build_textured_gray(200, 200, 0.31, 0.27, 0.8);
        let png_338 = make_rgba_png_from_fn(200, 200, |x, y| {
            let v = ((pat_338[[y as usize, x as usize]] as f64) * 0.75 + 45.0).round() as u8;
            [v, v, v, 255]
        });

        let mut overlays = HashMap::new();
        overlays.insert((2, 233, 342), png_342);
        overlays.insert((2, 233, 338), png_338);

        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::production_defaults())
            .unwrap()
            .with_multimap_db(db)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays }));
        tracker.span_confirmed = true;
        tracker.confirmed_span_world = 180.0;

        // Live minimap on floor 338: true 338 in center, dimmed perimeter (~130) mimicking clouds
        // above lower floor rather than native 215 brightness of floor 342.
        let (patch_338, _, _) =
            tracker.extract_ug_composite_patch(2, 338, 1024.0, 1024.0, 90.0, 1.0);
        let mut mm_338 = patch_338.unwrap();
        for y in 0..180 {
            for x in 0..180 {
                let d = ((x as f64 - 90.0).powi(2) + (y as f64 - 90.0).powi(2)).sqrt();
                if d > 22.0 && d < 75.0 {
                    // Dimmed bright upper cloud correlation (~130 mean instead of 215).
                    mm_338[[y, x]] =
                        ((mm_338[[y, x]] as f64) * 0.45 + 62.0 + ((x + y) % 6) as f64).round()
                            as u8;
                }
            }
        }

        tracker
            .fsm
            .set_anchor(2, 1024.0, 1024.0, 1.0, true, Some(338), "L5")
            .unwrap();
        for k in 0..5 {
            assert!(!tracker.verify_active_floor_composite(
                mm_338.view(),
                2,
                1024.0,
                1024.0,
                None,
                1.2 + k as f64 * 0.2,
                false,
            ));
        }
        assert_eq!(tracker.fsm.floor_id, Some(338));
    }

    #[test]
    fn map_m_grace_survives_long_map_open_and_paimon_fade_until_first_valid_minimap() {
        let tmp = TempDirGuard::new("gh_mt_long_map_grace");
        let mut tracker = HybridMinimapTracker::new(
            make_empty_cache(&tmp.0),
            MinimapTrackerConfig::production_defaults(),
        )
        .unwrap();

        tracker
            .set_map_m_anchor(2, 1024.0, 1024.0, true, Some(185), "B1", Some(10.0))
            .unwrap();
        assert!(tracker.anchored_while_map_m_open);

        // Long Map M open (18s) + fade-out Paimon-hidden pause frames must NOT burn grace early.
        let _ = tracker.pause(Some(28.0), "map_m_open", 0.0).unwrap();
        let _ = tracker.pause(Some(31.0), "paimon_hidden", 0.0).unwrap();

        // An invalid fade-in frame (flat blank -> fails gate) still keeps grace armed.
        let blank_bgr = Array3::<u8>::from_elem((218, 218, 3), 240);
        let _ = tracker
            .step_array3(Some(blank_bgr.view()), Some(32.0), None)
            .unwrap();
        assert!(tracker.anchored_while_map_m_open);

        // First valid minimap frame at t=33.0 consumes the pending flag and arms 2.5s live grace.
        let mm_pat = build_textured_gray(218, 218, 0.23, 0.19, 0.4);
        let mm_bgr = make_circular_minimap_from_gray(mm_pat.view());
        let _ = tracker
            .step_array3(Some(mm_bgr.view()), Some(33.0), None)
            .unwrap();
        assert!(!tracker.anchored_while_map_m_open);
        assert!(tracker.is_within_map_m_grace(1024.0, 1024.0, 35.0));
        assert!(!tracker.is_within_map_m_grace(1024.0, 1024.0, 36.0));
    }

    #[test]
    fn ug_photometric_eval_works_on_odd_span_and_rejects_transparent_center() {
        let tmp = TempDirGuard::new("gh_mt_odd_span_center");
        let surf_raster = build_textured_gray(1024, 1024, 0.17, 0.29, 0.1);
        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: surf_raster,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let mm_json = r#"{
            "version": "4.0.0",
            "maps": {
                "2": {
                    "id": 2,
                    "name": "Teyvat",
                    "point_groups": [{
                        "id": 144,
                        "map_id": 2,
                        "name": "Cave",
                        "floors": [{
                            "id": 185,
                            "floor_name": "B1",
                            "floor_short": "B1",
                            "index": 0,
                            "overlay": {"url": "https://x/185.png", "l_x": 924.0, "l_y": 924.0, "r_x": 1124.0, "r_y": 1124.0}
                        }]
                    }]
                }
            }
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(mm_json).unwrap());
        let pat_185 = build_textured_gray(200, 200, 0.35, 0.25, 1.1);
        let png_185 = make_rgba_png_from_fn(200, 200, |x, y| {
            let v = pat_185[[y as usize, x as usize]];
            [v, v, v, 255]
        });
        let mut overlays = HashMap::new();
        overlays.insert((2, 144, 185), png_185);
        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::production_defaults())
            .unwrap()
            .with_multimap_db(db)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays }));

        // span_w = 182.0 => half = 91.0 (odd!) whereas tpl_sz = round_usize_even(91.0) = 92 (even).
        let (comp_opt, _, _) =
            tracker.extract_ug_composite_patch(2, 185, 1024.0, 1024.0, 92.0, 0.5);
        let mm_182 = resize_u8(comp_opt.unwrap().view(), 218, 218, Interpolation::Linear).unwrap();
        let z_odd = tracker
            .eval_ug_composite_zncc(mm_182.view(), 2, 185, 1024.0, 1024.0, 182.0, 0.0)
            .expect("odd-half span must match tpl_sz instead of silently returning None");
        assert!(z_odd > 0.85, "expected high ZNCC on matching patch, got {z_odd:.3}");

        // Tight center_hit: transparent ±4 px center rejects, >=25% opaque center accepts.
        let mut fa_void = Array2::<u8>::from_elem((92, 92), 255);
        for y in 41..=51 {
            for x in 41..=51 {
                fa_void[[y, x]] = 0;
            }
        }
        assert!(!HybridMinimapTracker::alpha_passes_center_hit(fa_void.view(), 0.5));

        let mut fa_corridor = Array2::<u8>::zeros((92, 92));
        for y in 42..=50 {
            for x in 44..=48 {
                fa_corridor[[y, x]] = 255;
            }
        }
        assert!(HybridMinimapTracker::alpha_passes_center_hit(fa_corridor.view(), 0.5));
    }

    #[test]
    fn ug_relocating_guard_exits_via_photometric_sobel_after_map_m_anchor_without_confirmed_span() {
        let tmp = TempDirGuard::new("gh_mt_5d_ug_photometric");
        let surf_raster = build_textured_gray(1024, 1024, 0.21, 0.17, 0.2);
        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: surf_raster,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let mm_json = r#"{
            "version": "4.0.0",
            "maps": {
                "2": {
                    "id": 2,
                    "name": "Teyvat",
                    "point_groups": [{
                        "id": 144,
                        "map_id": 2,
                        "name": "Cave",
                        "floors": [{
                            "id": 185,
                            "floor_name": "B1",
                            "floor_short": "B1",
                            "index": 0,
                            "overlay": {"url": "https://x/185.png", "l_x": 800.0, "l_y": 800.0, "r_x": 1248.0, "r_y": 1248.0}
                        }]
                    }]
                }
            }
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(mm_json).unwrap());
        let pat_185 = build_textured_gray(448, 448, 0.14, 0.11, 1.3);
        let png_185 = make_rgba_png_from_fn(448, 448, |x, y| {
            let v = pat_185[[y as usize, x as usize]];
            if (120..=328).contains(&x) && (120..=328).contains(&y) {
                [v, v, v, 255]
            } else {
                [0, 0, 0, 0]
            }
        });
        let mut overlays = HashMap::new();
        overlays.insert((2, 144, 185), png_185);

        let mut cfg = MinimapTrackerConfig::production_defaults();
        cfg.sift_min_inliers = 999; // Force SIFT miss cleanly.
        cfg.enable_interframe_sobel = false;
        cfg.enable_auto_layer = false;

        let mut tracker = HybridMinimapTracker::new(cache, cfg)
            .unwrap()
            .with_multimap_db(db)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays }));
        tracker
            .set_map_m_anchor(2, 1024.0, 1024.0, true, Some(185), "B1", Some(10.0))
            .unwrap();
        assert!(!tracker.span_confirmed);
        let _ = tracker.pause(Some(10.5), "map_m_open", 0.0).unwrap();
        let _ = tracker.pause(Some(12.5), "map_m_open", 0.0).unwrap();
        assert!(tracker.long_pause_pending);

        // 1. Mismatched frame must keep tracker in `relocating_hold` without broadcasting.
        let mm_wrong = Array2::from_shape_fn((218, 218), |(y, x)| {
            if (x as isize - 109).abs() < 42 && (y as isize - 109).abs() < 42 {
                215
            } else {
                35
            }
        });
        let mm_wrong_bgr = make_circular_minimap_from_gray(mm_wrong.view());
        let p_hold = tracker
            .step_array3(Some(mm_wrong_bgr.view()), Some(13.0), None)
            .unwrap();
        assert_eq!(p_hold.match_method, "relocating_hold");
        assert!(tracker.long_pause_pending);
        assert!(!p_hold.should_broadcast_web);

        // 2. Genuine matching underground frame (city span 180w) exits `relocating_hold` even
        // while `span_confirmed == false`, confirming zoom span and locking within 4w.
        let (patch_185, _, _) =
            tracker.extract_ug_composite_patch(2, 185, 1024.0, 1024.0, 90.0, 1.0);
        let mm_ok = resize_u8(patch_185.unwrap().view(), 218, 218, Interpolation::Linear).unwrap();
        let mm_ok_bgr = make_circular_minimap_from_gray(mm_ok.view());
        let p_ok = tracker
            .step_array3(Some(mm_ok_bgr.view()), Some(13.1), None)
            .unwrap();
        assert_eq!(p_ok.match_method, "hd_sobel");
        assert!(!tracker.long_pause_pending);
        assert!(tracker.span_confirmed);
        let err = (p_ok.world_x.unwrap() - 1024.0).hypot(p_ok.world_y.unwrap() - 1024.0);
        assert!(err < 4.0, "expected <4w error on Step 5D UG recovery, got {err:.2}w");
    }

    #[test]
    fn surface_step5d_relocating_hold_recovers_contrast_inverted_sparse_terrain_without_span_confirmed() {
        let tmp = TempDirGuard::new("gh_mt_5d_surface_sparse");
        let mut surf_raster = Array2::from_elem((1024, 1024), 55u8);
        // Build an asymmetric sparse floating-island complex around pixel (512, 512) = world (1024, 1024).
        for y in 420..605usize {
            for x in 420..605usize {
                let dx = x as f64 - 512.0;
                let dy = y as f64 - 512.0;
                let r = dx.hypot(dy);
                let in_center_ring = (10.0..=24.0).contains(&r)
                    || ((dx - 26.0).abs() <= 4.0 && dy.abs() <= 14.0);
                let in_north_bridge = dx.abs() <= 5.0 && (-68.0..=-22.0).contains(&dy);
                let in_west_island =
                    ((dx + 58.0) / 18.0).powi(2) + ((dy - 12.0) / 28.0).powi(2) <= 1.0;
                let in_se_shard = (dx - 44.0).abs() <= 9.0 && (dy - 46.0).abs() <= 5.0;
                if in_center_ring || in_north_bridge || in_west_island || in_se_shard {
                    let tex = (((x * 7 + y * 13) % 24) as u8).saturating_add(145);
                    surf_raster[[y, x]] = tex;
                }
            }
        }
        let mut terrain = BTreeMap::new();
        terrain.insert(
            36,
            Arc::new(TerrainRaster {
                gray: surf_raster.clone(),
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let mut cfg = MinimapTrackerConfig::production_defaults();
        cfg.sift_min_inliers = 999; // Force SIFT miss cleanly.
        cfg.enable_interframe_sobel = false;
        cfg.enable_auto_layer = false;

        let mut tracker = HybridMinimapTracker::new(cache, cfg).unwrap();
        tracker
            .set_map_m_anchor(36, 1024.0, 1024.0, false, None, "G", Some(10.0))
            .unwrap();
        assert!(!tracker.span_confirmed);
        let _ = tracker.pause(Some(10.5), "map_m_open", 0.0).unwrap();
        let _ = tracker.pause(Some(12.5), "map_m_open", 0.0).unwrap();
        assert!(tracker.long_pause_pending);

        // 1. Mismatched checkerboard domain frame must remain in `relocating_hold`.
        let mm_wrong = Array2::from_shape_fn((218, 218), |(y, x)| {
            if ((x / 18) + (y / 18)).is_multiple_of(2) {
                195
            } else {
                15
            }
        });
        let mm_wrong_bgr = make_circular_minimap_from_gray(mm_wrong.view());
        let p_hold = tracker
            .step_array3(Some(mm_wrong_bgr.view()), Some(13.0), None)
            .unwrap();
        assert_eq!(p_hold.match_method, "relocating_hold");
        assert!(tracker.long_pause_pending);
        assert!(!p_hold.should_broadcast_web);

        // 2. Contrast-inverted sparse 360w sky-island frame near (1028, 1020) -> pixel (514, 510),
        // with a bright center diamond marker mimicking Map 36 quest occlusion, must exit
        // `relocating_hold`, confirm 360w span, and lock within 6w.
        let cx_px = 514usize;
        let cy_px = 510usize;
        let patch_inv = Array2::from_shape_fn((180, 180), |(y, x)| {
            let sx = cx_px - 90 + x;
            let sy = cy_px - 90 + y;
            let dx = x as isize - 90;
            let dy = y as isize - 90;
            if dx.abs() + dy.abs() <= 14 {
                245 // Bright center marker
            } else {
                255u8.saturating_sub(surf_raster[[sy, sx]])
            }
        });
        let mm_ok = resize_u8(patch_inv.view(), 218, 218, Interpolation::Linear).unwrap();
        let mm_ok_bgr = make_circular_minimap_from_gray(mm_ok.view());
        let p_ok = tracker
            .step_array3(Some(mm_ok_bgr.view()), Some(13.1), None)
            .unwrap();
        assert_eq!(p_ok.match_method, "hd_sobel");
        assert!(!tracker.long_pause_pending);
        assert!(tracker.span_confirmed);
        assert!(
            (tracker.confirmed_span_world - 360.0).abs() < 10.0,
            "expected 360w span confirmed, got {:.1}w",
            tracker.confirmed_span_world
        );
        let err = (p_ok.world_x.unwrap() - 1028.0).hypot(p_ok.world_y.unwrap() - 1020.0);
        assert!(err < 6.0, "expected <6w error on Step 5D surface recovery, got {err:.2}w");
    }

    #[test]
    fn ultrawide_pivot_offset_includes_hud_inset_without_west_clamp() {
        for (w, h, is_gp) in [
            (1920u32, 1080u32, false),
            (2560, 1440, false),
            (2560, 1080, false),
            (3440, 1440, false),
            (3440, 1440, true),
            (5120, 1440, false),
        ] {
            let lay = compute_ui_layout(w, h, is_gp).unwrap();
            let (ox, oy) = HybridMinimapTracker::compute_pivot_offset_frac(
                is_gp,
                lay.scale_ui,
                lay.hud_inset_x_canvas(),
                (0, 0),
                (lay.minimap_rect.x as usize, lay.minimap_rect.y as usize),
                (lay.minimap_rect.width as usize, lay.minimap_rect.height as usize),
            );
            assert!(
                ox.abs() < 0.015 && oy.abs() < 0.015,
                "{w}x{h} gp={is_gp}: pivot offset drifted ({ox:.4}, {oy:.4})"
            );
        }
    }

    #[test]
    fn global_relocate_backoff_throttles_after_misses_and_resets_on_anchor() {
        let tmp = TempDirGuard::new("gh_mt_backoff");
        let cache = make_empty_cache(&tmp.0);
        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::default()).unwrap();
        let gray = Array2::from_shape_fn((256, 256), |(y, x)| {
            ((x * 17 + y * 31 + ((x * y) % 47)) % 230) as u8
        });
        let raster = Arc::new(TerrainRaster {
            gray,
            meta: [0.0, 0.0, 0.0, 0.0, 0.0],
        });
        let reloc = Arc::new(TeyvatGlobalRelocator::new(
            Some(raster),
            Some(tmp.0.join("backoff_idx.npz")),
            false,
        ));
        assert!(reloc.ensure_ready(), "synthetic global index must be ready");
        tracker = tracker.with_global_relocator(reloc);

        let blank_mm = Array2::<u8>::from_elem((100, 100), 120);
        // First 6 misses run freely (counts 1..=6), triggering backoff after miss >= 3
        for step in 0..6usize {
            let _ = tracker.try_global_teyvat_relocate(
                blank_mm.view(),
                None,
                None,
                None,
                100,
                10.0 + step as f64 * 0.05,
                1.0,
                0.0,
                Instant::now(),
            );
        }
        assert_eq!(tracker.global_query_count, 6);
        assert!(tracker.global_consec_fails >= 3);
        let locked_until = tracker.global_next_allowed_ts;
        assert!(locked_until > 10.25);

        // Next call before backoff expires must not increment global_query_count
        let _ = tracker.try_global_teyvat_relocate(
            blank_mm.view(),
            None,
            None,
            None,
            100,
            10.26,
            1.0,
            0.0,
            Instant::now(),
        );
        assert_eq!(tracker.global_query_count, 6);

        // External anchor reset clears backoff state
        let _ = tracker.set_map_m_anchor(2, 100.0, 100.0, false, None, "G", Some(12.0));
        assert_eq!(tracker.global_consec_fails, 0);
        assert_eq!(tracker.global_next_allowed_ts, 0.0);
    }

    #[test]
    fn submap_relocate_async_guard_and_sync_recovery() {
        let mut gray = Array2::<u8>::zeros((512, 512));
        let mut state = 0xfeed_face_caf0_5678u64;
        let mut next_u64 = || {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        for y in 0..512 {
            for x in 0..512 {
                let xf = x as f64;
                let yf = y as f64;
                let base = 118.0
                    + 42.0 * (xf * 0.031).sin() * (yf * 0.029).cos()
                    + 32.0 * (xf * 0.073 - yf * 0.061).cos()
                    + 22.0 * ((xf - 256.0).hypot(yf - 256.0) * 0.085).sin();
                gray[[y, x]] = base.clamp(12.0, 240.0) as u8;
            }
        }
        for _ in 0..220 {
            let cx = (next_u64() % 452 + 30) as isize;
            let cy = (next_u64() % 452 + 30) as isize;
            let rad = (next_u64() % 8 + 4) as isize;
            let col = if next_u64() % 2 == 0 {
                (200 + (next_u64() % 45)) as u8
            } else {
                (20 + (next_u64() % 45)) as u8
            };
            for dy in -rad..=rad {
                for dx in -rad..=rad {
                    if dx * dx + dy * dy <= rad * rad {
                        gray[[(cy + dy) as usize, (cx + dx) as usize]] = col;
                    }
                }
            }
        }
        let raster_m7 = Arc::new(TerrainRaster {
            gray,
            meta: [0.0, 0.0, -1.0, 500.0, 500.0],
        });
        let mut terrain_data = BTreeMap::new();
        terrain_data.insert(7, raster_m7);

        let tmp_async = TempDirGuard::new("gh_mt_submap_async");
        let cache_async = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp_async.0.join("tiles")),
                terrain_data: terrain_data.clone(),
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let reloc_async = Arc::new(TeyvatGlobalRelocator::from_terrain_data_with_fallback(
            &terrain_data,
            Some(tmp_async.0.join("global.npz")),
            true,
            false,
        ));
        let mut tracker_async =
            HybridMinimapTracker::new(cache_async, MinimapTrackerConfig::default())
                .unwrap()
                .with_global_relocator(Arc::clone(&reloc_async));
        let dummy_mm = Array2::<u8>::from_elem((128, 128), 110);
        assert!(
            tracker_async
                .try_global_relocate(
                    99,
                    dummy_mm.view(),
                    None,
                    None,
                    None,
                    128,
                    1.0,
                    1.0,
                    0.0,
                    Instant::now(),
                )
                .is_none()
        );
        assert_eq!(tracker_async.global_query_count, 0);
        assert!(
            tracker_async
                .try_global_relocate(
                    7,
                    dummy_mm.view(),
                    None,
                    None,
                    None,
                    128,
                    1.1,
                    1.0,
                    0.0,
                    Instant::now(),
                )
                .is_none()
        );
        assert_eq!(
            tracker_async.global_query_count, 0,
            "async sub-map warmup must not consume global_query_count before ready"
        );
        // Wait for background warmup thread before TempDirGuard cleans up `tmp_async`.
        let deadline = Instant::now() + std::time::Duration::from_secs(15);
        while !reloc_async.is_ready_for_map(7) && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let tmp_sync = TempDirGuard::new("gh_mt_submap_sync");
        let cache_sync = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp_sync.0.join("tiles")),
                terrain_data: terrain_data.clone(),
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let reloc_sync = Arc::new(TeyvatGlobalRelocator::from_terrain_data_with_fallback(
            &terrain_data,
            Some(tmp_sync.0.join("global.npz")),
            false,
            false,
        ));
        let mut tracker_sync =
            HybridMinimapTracker::new(Arc::clone(&cache_sync), MinimapTrackerConfig::default())
                .unwrap()
                .with_global_relocator(reloc_sync);
        let _ = tracker_sync.set_map_m_anchor(7, -400.0, -400.0, false, None, "G", Some(1.0));
        let (wx, wy) = (13.0, 13.0);
        let (patch_opt, _) = cache_sync.extract_local_patch(7, wx, wy, 180.0, 218.0 / 360.0);
        let patch = patch_opt.expect("Map 7 query patch");
        let mm_sz = patch.dim().0.min(patch.dim().1);
        let pose = tracker_sync
            .try_global_relocate(
                7,
                patch.view(),
                None,
                None,
                None,
                mm_sz,
                2.0,
                1.0,
                0.0,
                Instant::now(),
            )
            .expect("sync sub-map global relocate must succeed on Map 7");
        assert_eq!(pose.match_method, "global_teyvat_relocate");
        assert_eq!(tracker_sync.fsm.map_id, Some(7));
        let err = (pose.world_x.unwrap() - wx).hypot(pose.world_y.unwrap() - wy);
        assert!(err <= 30.0, "Map 7 recovered pose error too large: {err}");
    }

    #[test]
    fn paimon_less_live_minimap_resumes_after_hysteresis_and_pauses_on_cutscene() {
        use crate::ops::{Point2i, morph::draw_filled_convex_poly_u8};

        let tmp = TempDirGuard::new("gh_mt_paimon_less");
        let paimon_path = tmp.0.join("paimon_tpl.npz");

        let mut canvas = Array2::<u8>::zeros((1024, 1024));
        let mut st = 0x5555_1234_9999_0001u64;
        let mut next = || {
            st = st.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            st >> 32
        };
        for y in 0..1024 {
            for x in 0..1024 {
                let xf = x as f64;
                let yf = y as f64;
                let v = 115.0
                    + 35.0 * (xf * 0.17).sin() * (yf * 0.13).cos()
                    + 30.0 * (xf * 0.31 - yf * 0.27).cos()
                    + 25.0 * ((xf * 0.07).sin() + (yf * 0.09).cos());
                canvas[[y, x]] = v.clamp(20.0, 230.0) as u8;
            }
        }
        for _ in 0..1800 {
            let cx = (next() % 980 + 22) as i32;
            let cy = (next() % 980 + 22) as i32;
            let r = (next() % 4 + 1) as i32;
            let col = if (next() & 1) == 0 {
                (next() % 40 + 200) as u8
            } else {
                (next() % 40 + 15) as u8
            };
            draw_filled_circle_u8(&mut canvas, cx, cy, r, col);
        }

        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: canvas,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = LruTerrainTileCache::from_config(TileCacheConfig {
            max_tiles: 16,
            tile_size: 256,
            npz_path: None,
            use_default_npz: false,
            disk_cache_dir: Some(tmp.0.join("tiles")),
            terrain_data: terrain,
            tile_provider: None,
            async_fetch: false,
        })
        .unwrap();

        let mut tracker = HybridMinimapTracker::new(
            Arc::new(cache),
            MinimapTrackerConfig::production_defaults(),
        )
        .unwrap()
        .with_paimon_cache_path(paimon_path);

        let (badge, _) = make_synthetic_badge_bgr_and_mask();
        let lay = compute_ui_layout(1920, 1080, false).unwrap();
        let mut t = 10.0;
        let wx0 = 1024.0;
        let wy0 = 1024.0;
        tracker
            .set_map_m_anchor(2, wx0, wy0, false, None, "G", Some(t))
            .unwrap();

        let hud_w = (lay.minimap_rect.x + lay.minimap_rect.width + 48) as usize;
        let hud_h = (lay.minimap_rect.y + lay.minimap_rect.height + 28) as usize;

        let paint_hud = |tr: &HybridMinimapTracker, step: usize, with_paimon: bool, with_arrow: bool| {
            let (patch_opt, _) = tr.tile_cache.extract_local_patch(
                2,
                wx0 + step as f64 * 4.0,
                wy0 + step as f64 * 3.0,
                180.0,
                218.0 / 360.0,
            );
            let mm_sq = resize_u8(patch_opt.unwrap().view(), 218, 218, Interpolation::Linear).unwrap();
            let mut mm_bgr = make_circular_minimap_from_gray(mm_sq.view());
            if with_arrow {
                let c = 109.0f64;
                let nose = Point2i {
                    x: c.round() as i32,
                    y: (c - 13.0).round() as i32,
                };
                let w_left = Point2i {
                    x: (c - 8.5).round() as i32,
                    y: (c + 9.0).round() as i32,
                };
                let notch = Point2i {
                    x: c.round() as i32,
                    y: (c + 4.0).round() as i32,
                };
                let w_right = Point2i {
                    x: (c + 8.5).round() as i32,
                    y: (c + 9.0).round() as i32,
                };
                let mut mask = Array2::<u8>::zeros((218, 218));
                draw_filled_convex_poly_u8(&mut mask, &[nose, w_left, notch], 255);
                draw_filled_convex_poly_u8(&mut mask, &[nose, notch, w_right], 255);
                for y in 0..218 {
                    for x in 0..218 {
                        if mask[[y, x]] > 0 {
                            mm_bgr[[y, x, 0]] = 255;
                            mm_bgr[[y, x, 1]] = 240;
                            mm_bgr[[y, x, 2]] = 0;
                        }
                    }
                }
            }
            let mut hud = Array3::<u8>::from_elem((hud_h, hud_w, 3), 24);
            let mx = lay.minimap_rect.x as usize;
            let my = lay.minimap_rect.y as usize;
            hud.slice_mut(s![my..my + 218, mx..mx + 218, ..]).assign(&mm_bgr);
            if with_paimon {
                let px = lay.paimon_rect.x as usize;
                let py = lay.paimon_rect.y as usize;
                hud.slice_mut(s![py..py + 77, px..px + 68, ..]).assign(&badge);
            }
            hud
        };

        // 1. Bootstrap Paimon cleanly with normal HUD.
        for i in 1..=5 {
            t += 0.2;
            let hud = paint_hud(&tracker, i, true, true);
            let pose = tracker
                .step_from_hud_array3(Some(hud.view()), 1920, 1080, Some(t), false, None)
                .unwrap();
            assert_eq!(pose.state, TrackerState::Tracking);
        }
        assert!(tracker.has_paimon_tpl());

        // 2. Remove Paimon badge while keeping circular minimap + cyan arrow (playable-Paimon quest UI).
        // Frames 1..=5 (0.00..=0.24s) hold paimon_pause; frame 6 (>=5 frames & >=0.25s) resumes tracking.
        for f in 1..=5 {
            t += 0.06;
            let hud = paint_hud(&tracker, 5 + f, false, true);
            let pose = tracker
                .step_from_hud_array3(Some(hud.view()), 1920, 1080, Some(t), false, None)
                .unwrap();
            assert_eq!(pose.match_method, "paimon_pause", "frame {f} should hold");
        }
        t += 0.06;
        let hud_resume = paint_hud(&tracker, 11, false, true);
        let resume_pose = tracker
            .step_from_hud_array3(Some(hud_resume.view()), 1920, 1080, Some(t), false, None)
            .unwrap();
        assert_eq!(resume_pose.state, TrackerState::Tracking);
        assert_ne!(resume_pose.match_method, "paimon_pause");
        assert!(resume_pose.should_broadcast_web);

        // 3. Blank/black HUD frame (cutscene/loading) pauses immediately on frame 1.
        t += 0.06;
        let hud_blank = Array3::<u8>::zeros((hud_h, hud_w, 3));
        let cutscene_pose = tracker
            .step_from_hud_array3(Some(hud_blank.view()), 1920, 1080, Some(t), false, None)
            .unwrap();
        assert_eq!(cutscene_pose.match_method, "paimon_pause");

        // 4. Circular minimap WITHOUT cyan player arrow and without Paimon stays paused.
        for f in 1..=8 {
            t += 0.06;
            let hud_no_arrow = paint_hud(&tracker, 11 + f, false, false);
            let pose = tracker
                .step_from_hud_array3(Some(hud_no_arrow.view()), 1920, 1080, Some(t), false, None)
                .unwrap();
            assert_eq!(pose.match_method, "paimon_pause", "no-arrow frame {f} must stay paused");
        }
    }

    #[test]
    fn crop_frame_view_gray_and_bgr_matches_formats_with_padded_stride() {
        let (vw, vh) = (16usize, 12usize);
        let (x0, y0, cw, ch_h) = (3usize, 2usize, 7usize, 5usize);
        for fmt in [
            PixelFormat::Gray8,
            PixelFormat::Bgr8,
            PixelFormat::Bgra8,
            PixelFormat::Rgba8,
        ] {
            let ch = fmt.channels();
            let stride = vw * ch + 13;
            let mut data = vec![0x5Au8; (vh - 1) * stride + vw * ch + 5];
            for y in 0..vh {
                for x in 0..vw {
                    let off = y * stride + x * ch;
                    match fmt {
                        PixelFormat::Gray8 => data[off] = ((y * 17 + x * 11) % 256) as u8,
                        PixelFormat::Bgr8 => {
                            data[off] = (x * 13) as u8;
                            data[off + 1] = (y * 19) as u8;
                            data[off + 2] = ((x + y) * 7) as u8;
                        }
                        PixelFormat::Bgra8 | PixelFormat::Rgba8 => {
                            data[off] = (x * 13) as u8;
                            data[off + 1] = (y * 19) as u8;
                            data[off + 2] = ((x + y) * 7) as u8;
                            data[off + 3] = 200;
                        }
                    }
                }
            }
            let view = FrameView {
                width: vw as u32,
                height: vh as u32,
                stride,
                format: fmt,
                data: &data,
            };
            let g_only = crop_frame_view_gray(view, x0, y0, cw, ch_h).unwrap();
            let (g_both, bgr_opt) = crop_frame_view_gray_and_bgr(view, x0, y0, cw, ch_h);
            let g_both = g_both.unwrap();
            assert_eq!(g_only, g_both);
            for dy in 0..ch_h {
                for dx in 0..cw {
                    let off = (y0 + dy) * stride + (x0 + dx) * ch;
                    match fmt {
                        PixelFormat::Gray8 => {
                            assert!(bgr_opt.is_none());
                            assert_eq!(g_both[[dy, dx]], data[off]);
                        }
                        PixelFormat::Bgr8 => {
                            let bgr = bgr_opt.as_ref().unwrap();
                            assert_eq!(
                                [bgr[[dy, dx, 0]], bgr[[dy, dx, 1]], bgr[[dy, dx, 2]]],
                                [data[off], data[off + 1], data[off + 2]]
                            );
                            assert_eq!(
                                g_both[[dy, dx]],
                                bgr_px_to_gray(data[off], data[off + 1], data[off + 2])
                            );
                        }
                        PixelFormat::Bgra8 => {
                            let bgr = bgr_opt.as_ref().unwrap();
                            assert_eq!(
                                [bgr[[dy, dx, 0]], bgr[[dy, dx, 1]], bgr[[dy, dx, 2]], bgr[[dy, dx, 3]]],
                                [data[off], data[off + 1], data[off + 2], data[off + 3]]
                            );
                            assert_eq!(
                                g_both[[dy, dx]],
                                bgr_px_to_gray(data[off], data[off + 1], data[off + 2])
                            );
                        }
                        PixelFormat::Rgba8 => {
                            let bgr = bgr_opt.as_ref().unwrap();
                            assert_eq!(
                                [bgr[[dy, dx, 0]], bgr[[dy, dx, 1]], bgr[[dy, dx, 2]], bgr[[dy, dx, 3]]],
                                [data[off + 2], data[off + 1], data[off], data[off + 3]]
                            );
                            assert_eq!(
                                g_both[[dy, dx]],
                                bgr_px_to_gray(data[off + 2], data[off + 1], data[off])
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn minimap_gate_last_checked_cache_matches_recommit_array3_and_gray() {
        let mut g_ref = MinimapGate::default();
        let mut g_opt = MinimapGate::default();
        let img = Array3::from_shape_fn((96, 96, 4), |(y, x, c)| {
            let dx = x as f64 - 47.5;
            let dy = y as f64 - 47.5;
            let r = dx.hypot(dy);
            if c == 3 {
                if r < 40.0 { 255 } else { 128 }
            } else if r < 38.0 {
                (60 + ((x * 5 + y * 3 + c * 40) % 120)) as u8
            } else if r < 42.5 {
                210
            } else {
                10
            }
        });
        let r1 = g_ref.check_array3(Some(img.view()), false);
        let r2 = g_opt.check_array3(Some(img.view()), false);
        assert_eq!(r1.valid, r2.valid);
        assert!(r1.valid, "reason: {:?}", r1.reason);

        g_ref.commit_keyframe_array3(img.view(), Some(42.5));
        g_opt.commit_last_checked_keyframe_or_array3(img.view(), Some(42.5));
        assert_eq!(g_ref.keyframe_annulus, g_opt.keyframe_annulus);
        assert_eq!(g_ref.keyframe_center, g_opt.keyframe_center);
        assert_eq!(g_ref.keyframe_alpha, g_opt.keyframe_alpha);
        assert_eq!(g_ref.keyframe_cam_deg, g_opt.keyframe_cam_deg);

        g_ref.commit_heading_keyframe_array3(img.view());
        g_opt.commit_last_checked_heading_keyframe_or_array3(img.view());
        assert_eq!(g_ref.keyframe_center, g_opt.keyframe_center);
        assert_eq!(g_ref.keyframe_alpha, g_opt.keyframe_alpha);

        let gray = bgr_to_gray(img.view()).unwrap();
        let mut g_ref_g = MinimapGate::default();
        let mut g_opt_g = MinimapGate::default();
        assert!(g_ref_g.check_gray(Some(gray.view()), false).valid);
        assert!(g_opt_g.check_gray(Some(gray.view()), false).valid);
        g_ref_g.commit_keyframe_gray(gray.view(), Some(15.0));
        g_opt_g.commit_last_checked_keyframe_or_gray(gray.view(), Some(15.0));
        assert_eq!(g_ref_g.keyframe_annulus, g_opt_g.keyframe_annulus);
        assert_eq!(g_ref_g.keyframe_center, g_opt_g.keyframe_center);
        assert_eq!(g_ref_g.keyframe_alpha, g_opt_g.keyframe_alpha);
        g_ref_g.commit_heading_keyframe_gray(gray.view());
        g_opt_g.commit_last_checked_heading_keyframe_or_gray(gray.view());
        assert_eq!(g_ref_g.keyframe_center, g_opt_g.keyframe_center);
    }

    #[test]
    fn sobel_cone_boundary_rays_rescue_tracks_sparse_terrain_inside_camera_cone() {
        use crate::ops::morph::draw_filled_convex_poly_u8;
        use crate::ops::Point2i;

        let tmp = TempDirGuard::new("gh_mt_cone_rays_rescue");
        let mut surf_raster = Array2::from_elem((1024, 1024), 55u8);
        // Sparse Map-36-style floating terrain around pixel (512, 512) = world (1024, 1024):
        // main asymmetric platform lies due South (dy in 28..=78 -> inside 185 deg +-50 deg cone),
        // while a narrow northern bridge holds 3 waypoint icons.
        for y in 420..610usize {
            for x in 420..610usize {
                let dx = x as f64 - 512.0;
                let dy = y as f64 - 512.0;
                let in_south_ring = (28.0..=78.0).contains(&dy)
                    && dx.abs() <= 24.0
                    && ((dx.hypot(dy - 52.0) - 18.0).abs() <= 6.0 || (dx > 0.0 && dy < 48.0));
                let in_north_bridge = dx.abs() <= 4.0 && (-72.0..=-24.0).contains(&dy);
                if in_south_ring || in_north_bridge {
                    let tex = (((x * 7 + y * 13) % 24) as u8).saturating_add(145);
                    surf_raster[[y, x]] = tex;
                }
            }
        }
        let mut terrain = BTreeMap::new();
        terrain.insert(
            36,
            Arc::new(TerrainRaster {
                gray: surf_raster.clone(),
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let mut cfg = MinimapTrackerConfig::production_defaults();
        cfg.sift_min_inliers = 999; // Force SIFT miss cleanly.
        cfg.enable_interframe_sobel = false;
        cfg.enable_auto_layer = false;

        let mut tracker = HybridMinimapTracker::new(cache, cfg).unwrap();
        tracker
            .set_map_m_anchor(36, 1024.0, 1024.0, false, None, "G", Some(10.0))
            .unwrap();

        // Build contrast-inverted 360w minimap centered at (1028, 1020) = pixel (514, 510),
        // with a translucent white 185 deg camera cone and 3 cyan+white waypoint icons on the north bridge.
        let (cx_px, cy_px) = (514usize, 510usize);
        let patch_inv = Array2::from_shape_fn((180, 180), |(y, x)| {
            255u8.saturating_sub(surf_raster[[cy_px - 90 + y, cx_px - 90 + x]])
        });
        let mm_sz = 218usize;
        let mm_gray_raw = resize_u8(patch_inv.view(), mm_sz, mm_sz, Interpolation::Linear).unwrap();
        let mut mm_bgr = make_circular_minimap_from_gray(mm_gray_raw.view());

        let c = (mm_sz - 1) as f64 * 0.5;
        let r_max = mm_sz as f64 * 0.5;
        let cone_deg = 185.0_f64;
        for y in 0..mm_sz {
            let dy = y as f64 - c;
            for x in 0..mm_sz {
                let dx = x as f64 - c;
                let r_norm = dx.hypot(dy) / r_max;
                if !(0.16..=0.88).contains(&r_norm) {
                    continue;
                }
                let d_ang = shortest_angle_delta(dx.atan2(-dy).to_degrees(), cone_deg).abs();
                if d_ang <= 45.0 {
                    let a_rad = (0.44 - 0.50 * r_norm).clamp(0.0, 0.40);
                    let taper = if d_ang <= 38.0 {
                        1.0
                    } else {
                        (45.0 - d_ang) / 7.0
                    };
                    let a = (a_rad * taper).clamp(0.0, 0.45);
                    for ch in 0..3 {
                        let v = mm_bgr[[y, x, ch]] as f64;
                        mm_bgr[[y, x, ch]] = ((1.0 - a) * v + 255.0 * a).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        // Paint 3 compact cyan/white waypoint teardrop icons along the northern bridge.
        for &(iy, ix) in &[(44usize, 108usize), (62, 109), (79, 108)] {
            for dy in -5isize..=5 {
                for dx in -4isize..=4 {
                    let py = (iy as isize + dy) as usize;
                    let px = (ix as isize + dx) as usize;
                    if dy.abs() <= 1 && dx.abs() <= 1 {
                        mm_bgr[[py, px, 0]] = 240;
                        mm_bgr[[py, px, 1]] = 220;
                        mm_bgr[[py, px, 2]] = 50;
                    } else {
                        mm_bgr[[py, px, 0]] = 232;
                        mm_bgr[[py, px, 1]] = 235;
                        mm_bgr[[py, px, 2]] = 238;
                    }
                }
            }
        }
        // Paint center cyan player arrow so extract_player_arrow_360 succeeds.
        let su = mm_sz as f64 / 212.0;
        let mut arrow_mask = Array2::<u8>::zeros((mm_sz, mm_sz));
        let nose = Point2i {
            x: (mm_sz as f64 * 0.5).round() as i32,
            y: (mm_sz as f64 * 0.5 - 13.0 * su).round() as i32,
        };
        let w_left = Point2i {
            x: (mm_sz as f64 * 0.5 - 8.5 * su).round() as i32,
            y: (mm_sz as f64 * 0.5 + 9.0 * su).round() as i32,
        };
        let notch = Point2i {
            x: (mm_sz as f64 * 0.5).round() as i32,
            y: (mm_sz as f64 * 0.5 + 4.0 * su).round() as i32,
        };
        let w_right = Point2i {
            x: (mm_sz as f64 * 0.5 + 8.5 * su).round() as i32,
            y: (mm_sz as f64 * 0.5 + 9.0 * su).round() as i32,
        };
        draw_filled_convex_poly_u8(&mut arrow_mask, &[nose, w_left, notch], 255);
        draw_filled_convex_poly_u8(&mut arrow_mask, &[nose, notch, w_right], 255);
        for y in 0..mm_sz {
            for x in 0..mm_sz {
                if arrow_mask[[y, x]] > 0 {
                    mm_bgr[[y, x, 0]] = 255;
                    mm_bgr[[y, x, 1]] = 240;
                    mm_bgr[[y, x, 2]] = 0;
                }
            }
        }

        let mm_gray = bgr_to_gray(mm_bgr.view()).unwrap();
        let c_idx = tracker
            .get_or_build_ref_cell(36, 1024.0, 1024.0, false, None, -1)
            .unwrap();
        let (wx, wy, corr) = tracker
            .match_sobel_fast_clean(
                mm_gray.view(),
                Some(mm_bgr.view()),
                false,
                c_idx,
                1024.0,
                1024.0,
                360.0,
                24.0,
                0.0,
                Some(185.0),
            )
            .expect("BoundaryRaysOnly + compact icon halo rescue must recover match");
        assert!(corr >= 0.55, "expected rescued Sobel corr >= 0.55, got {corr:.3}");
        let err = (wx - 1028.0).hypot(wy - 1020.0);
        assert!(err <= 4.0, "expected <=4.0w error from Sobel rescue, got {err:.2}w");

        // Also verify Step 5D exits `relocating_hold` on the first frame.
        let _ = tracker.pause(Some(10.5), "map_m_open", 0.0).unwrap();
        let _ = tracker.pause(Some(12.5), "map_m_open", 0.0).unwrap();
        assert!(tracker.long_pause_pending);
        let pose = tracker
            .step_array3(Some(mm_bgr.view()), Some(13.0), None)
            .unwrap();
        assert_eq!(pose.match_method, "hd_sobel");
        assert!(!tracker.long_pause_pending);
        let step_err = (pose.world_x.unwrap() - 1028.0).hypot(pose.world_y.unwrap() - 1020.0);
        assert!(step_err <= 6.0, "expected <=6w error after Step 5D exit, got {step_err:.2}w");
    }

    #[test]
    fn annulus_template_vetoes_contrast_inverted_false_jump_without_sobel_support() {
        use crate::ops::morph::draw_filled_convex_poly_u8;
        use crate::ops::Point2i;

        let tmp = TempDirGuard::new("gh_mt_annulus_sobel_veto");
        // Smooth luminance ramp centered at pixel (530, 512) = world (1060, 1024) (+36w from anchor)
        // with vertical high-frequency ribs in reference vs horizontal ribs in minimap so
        // luminance `match_annulus_template` is strongly correlated while Sobel edges are orthogonal.
        let surf_raster = Array2::from_shape_fn((1024, 1024), |(y, x)| {
            let ramp = 125.0 + 68.0 * ((x as f64 - 530.0) * 0.025).cos() * ((y as f64 - 512.0) * 0.025).cos();
            let v_rib = if (x / 3).is_multiple_of(2) { 18.0 } else { -18.0 };
            (ramp + v_rib).round().clamp(15.0, 240.0) as u8
        });
        let mut terrain = BTreeMap::new();
        terrain.insert(
            36,
            Arc::new(TerrainRaster {
                gray: surf_raster,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let mut cfg = MinimapTrackerConfig::production_defaults();
        cfg.sift_min_inliers = 999; // Force SIFT miss cleanly.
        cfg.sobel_min_corr = 0.99; // Force Step 6 Sobel miss cleanly.
        cfg.enable_interframe_sobel = false;
        cfg.enable_auto_layer = false;
        cfg.enable_relocating_guard = false;
        cfg.template_min_corr = 0.45;
        cfg.open_world_span_world = 360.0;

        let mut tracker = HybridMinimapTracker::new(cache, cfg).unwrap();
        tracker
            .set_map_m_anchor(36, 1024.0, 1024.0, false, None, "G", Some(10.0))
            .unwrap();

        let patch_mm = Array2::from_shape_fn((180, 180), |(y, x)| {
            let sx = 530.0 - 90.0 + x as f64;
            let sy = 512.0 - 90.0 + y as f64;
            let ramp = 125.0 + 68.0 * ((sx - 530.0) * 0.025).cos() * ((sy - 512.0) * 0.025).cos();
            let h_rib = if (y / 3).is_multiple_of(2) { 18.0 } else { -18.0 };
            (ramp + h_rib).round().clamp(15.0, 240.0) as u8
        });
        let mm_sz = 218usize;
        let mm_gray = resize_u8(patch_mm.view(), mm_sz, mm_sz, Interpolation::Linear).unwrap();
        let mut mm_bgr = make_circular_minimap_from_gray(mm_gray.view());
        let su = mm_sz as f64 / 212.0;
        let mut arrow_mask = Array2::<u8>::zeros((mm_sz, mm_sz));
        let nose = Point2i {
            x: (mm_sz as f64 * 0.5).round() as i32,
            y: (mm_sz as f64 * 0.5 - 13.0 * su).round() as i32,
        };
        let w_left = Point2i {
            x: (mm_sz as f64 * 0.5 - 8.5 * su).round() as i32,
            y: (mm_sz as f64 * 0.5 + 9.0 * su).round() as i32,
        };
        let notch = Point2i {
            x: (mm_sz as f64 * 0.5).round() as i32,
            y: (mm_sz as f64 * 0.5 + 4.0 * su).round() as i32,
        };
        let w_right = Point2i {
            x: (mm_sz as f64 * 0.5 + 8.5 * su).round() as i32,
            y: (mm_sz as f64 * 0.5 + 9.0 * su).round() as i32,
        };
        draw_filled_convex_poly_u8(&mut arrow_mask, &[nose, w_left, notch], 255);
        draw_filled_convex_poly_u8(&mut arrow_mask, &[nose, notch, w_right], 255);
        for y in 0..mm_sz {
            for x in 0..mm_sz {
                if arrow_mask[[y, x]] > 0 {
                    mm_bgr[[y, x, 0]] = 255;
                    mm_bgr[[y, x, 1]] = 240;
                    mm_bgr[[y, x, 2]] = 0;
                }
            }
        }

        // Confirm legacy_annulus_or_orb_match on its own WOULD propose the >15w jump to ~1060.
        let (lx_opt, ly_opt, lcorr, lmeth, _) = tracker.legacy_annulus_or_orb_match(
            bgr_to_gray(mm_bgr.view()).unwrap().view(),
            36,
            1024.0,
            1024.0,
        );
        assert_eq!(lmeth, "annulus_template");
        assert!(lcorr >= 0.45, "expected annulus_template corr >= 0.45, got {lcorr:.3}");
        assert!(
            (lx_opt.unwrap() - 1024.0).hypot(ly_opt.unwrap() - 1024.0) > 15.0,
            "expected >15w candidate jump from annulus_template"
        );

        // Step 6B must veto that jump because Sobel support at the jumped coordinate is < 0.30.
        let pose = tracker
            .step_array3(Some(mm_bgr.view()), Some(11.0), None)
            .unwrap();
        assert_ne!(pose.match_method, "annulus_template");
        let dist = (pose.world_x.unwrap() - 1024.0).hypot(pose.world_y.unwrap() - 1024.0);
        assert!(dist < 15.0, "expected position to remain near anchor (<15w), drifted {dist:.2}w");
    }

    #[test]
    fn camera_rotated_since_keyframe_gates_cone_stationary_override() {
        let mut gate = MinimapGate::default();
        assert!(gate.camera_rotated_since_keyframe(180.0, 4.0));

        let img = Array3::from_shape_fn((96, 96, 3), |(y, x, c)| {
            let dx = x as f64 - 47.5;
            let dy = y as f64 - 47.5;
            let r = dx.hypot(dy);
            if r < 38.0 {
                (60 + ((x * 5 + y * 3 + c * 40) % 120)) as u8
            } else if r < 42.5 {
                210
            } else {
                10
            }
        });
        assert!(gate.check_array3(Some(img.view()), false).valid);
        gate.commit_keyframe_array3(img.view(), Some(180.0));
        assert!(!gate.camera_rotated_since_keyframe(182.0, 4.0));
        assert!(!gate.camera_rotated_since_keyframe(176.5, 4.0));
        assert!(gate.camera_rotated_since_keyframe(184.0, 4.0));
        assert!(gate.camera_rotated_since_keyframe(175.5, 4.0));

        gate.commit_keyframe_array3(img.view(), Some(2.0));
        assert!(!gate.camera_rotated_since_keyframe(359.0, 4.0));
        assert!(gate.camera_rotated_since_keyframe(357.0, 4.0));

        gate.reset_keyframe();
        assert!(gate.camera_rotated_since_keyframe(182.0, 4.0));
    }

    #[test]
    fn step5b_layer_probe_accelerates_underground_motion_fallback() {
        // Normal underground tracking via SIFT or hd_sobel (`motion_fallback_frames == 0`)
        // keeps the existing every-6-ticks probe cadence.
        assert!(!HybridMinimapTracker::should_probe_candidate_layers_step5b(
            true, 0, false, 0, 2, true, 0, 409,
        ));
        assert!(!HybridMinimapTracker::should_probe_candidate_layers_step5b(
            true, 0, false, 0, 2, true, 0, 410,
        ));
        assert!(HybridMinimapTracker::should_probe_candidate_layers_step5b(
            true, 0, false, 0, 2, true, 0, 408,
        ));

        // When both underground SIFT and Sobel fail (`motion_fallback_frames >= 2`),
        // Step 5B accelerates to every 2 ticks while keeping odd ticks disabled.
        assert!(!HybridMinimapTracker::should_probe_candidate_layers_step5b(
            true, 0, false, 0, 2, true, 2, 409,
        ));
        assert!(HybridMinimapTracker::should_probe_candidate_layers_step5b(
            true, 0, false, 0, 2, true, 2, 410,
        ));

        // Surface cadence stays unchanged even when `motion_fallback_frames >= 2`.
        assert!(!HybridMinimapTracker::should_probe_candidate_layers_step5b(
            true, 0, false, 0, 2, false, 2, 410,
        ));
        assert!(HybridMinimapTracker::should_probe_candidate_layers_step5b(
            true, 0, false, 0, 2, false, 2, 408,
        ));
    }

    #[test]
    fn sobel96_stationary_holds_during_360_spin_and_bg_shift_and_breaks_on_walk() {
        let sz = 218usize;
        let c = (sz - 1) as f64 * 0.5;
        let r_max = sz as f64 * 0.5;
        let paint_mm = |shift_x: f64, shift_y: f64, bg_bias: f64, cone_deg: f64| -> Array2<u8> {
            Array2::from_shape_fn((sz, sz), |(y, x)| {
                let dx = x as f64 - c;
                let dy = y as f64 - c;
                let r_norm = dx.hypot(dy) / r_max;
                if r_norm > 0.90 {
                    return 30;
                }
                let tx = dx - shift_x;
                let ty = dy - shift_y;
                // Distinct crisp curved ridge + islands so Sobel edges are well-defined.
                let ridge = (((tx + 22.0).hypot(ty - 14.0) - 42.0).abs() <= 4.0)
                    || (((tx - 34.0).hypot(ty + 26.0) - 24.0).abs() <= 3.5)
                    || (tx.abs() <= 3.5 && (-70.0..=55.0).contains(&ty));
                let mut val = if ridge { 185.0 } else { 88.0 };
                // Simulate semi-transparent 3D background drift during camera spin.
                val = 0.72 * val + 0.28 * (bg_bias + 0.25 * tx - 0.18 * ty).clamp(0.0, 255.0);
                // Overlay translucent camera view cone.
                let ang = dx.atan2(-dy).to_degrees();
                let d_ang = shortest_angle_delta(ang, cone_deg).abs();
                if r_norm >= 0.16 && d_ang <= 46.0 {
                    let a_rad = (0.42 - 0.45 * r_norm).clamp(0.0, 0.38);
                    let taper = if d_ang <= 38.0 {
                        1.0
                    } else {
                        (46.0 - d_ang) / 8.0
                    };
                    let a = (a_rad * taper).clamp(0.0, 0.42);
                    val = (1.0 - a) * val + 255.0 * a;
                }
                val.round().clamp(0.0, 255.0) as u8
            })
        };

        let mut gate = MinimapGate::default();
        let kf_mm = paint_mm(0.0, 0.0, 60.0, 10.0);
        gate.commit_keyframe_gray(kf_mm.view(), Some(10.0));
        gate.commit_keyframe_sobel96_from_gray(kf_mm.view());

        // Camera rotated 175 deg + 3D background brightened across whole disk, terrain stationary.
        let spin_mm = paint_mm(0.0, 0.0, 185.0, 185.0);
        let s96_spin = MinimapGate::compute_sobel96(spin_mm.view()).unwrap();
        assert!(
            gate.is_terrain_stationary_sobel96(&s96_spin, Some(185.0)),
            "sobel96 stationary check must survive 360 camera spin and translucent bg shift"
        );

        // Actual movement of ~3px (~5w) must break stationary immediately.
        let walk_mm = paint_mm(-3.0, -2.0, 60.0, 185.0);
        let s96_walk = MinimapGate::compute_sobel96(walk_mm.view()).unwrap();
        assert!(
            !gate.is_terrain_stationary_sobel96(&s96_walk, Some(185.0)),
            "sobel96 stationary check must reject real walking displacement"
        );

        // Flat featureless water/void must return false even with identical frames.
        let flat = Array2::from_elem((sz, sz), 110u8);
        let s96_flat = MinimapGate::compute_sobel96(flat.view()).unwrap();
        gate.commit_keyframe_sobel96(s96_flat.clone());
        assert!(!gate.is_terrain_stationary_sobel96(&s96_flat, Some(185.0)));
    }

    #[test]
    fn sobel_boundary_rays_prefers_modest_gain_and_dampens_cone_contradicting_wrong_span() {
        use crate::ops::morph::draw_filled_convex_poly_u8;
        use crate::ops::Point2i;

        let tmp = TempDirGuard::new("gh_mt_cone_contradict_span");
        let mut surf_raster = Array2::from_elem((1024, 1024), 52u8);
        // Build Map-36-style sparse terrain around pixel (512, 512) = world (1024, 1024):
        // - Outside 335 deg cone: scale-ambiguous concentric south-east arcs at r = 27px (54w)
        //   and r = 54px (108w) so a wrong 180w probe aligns with the shrunk outer arc when
        //   FullSector50 masks the 335 deg cone.
        // - Inside 335 deg cone ONLY at r = 56..68px (112..136w): a crisp north-west cliff wall,
        //   completely absent at r = 28..34px (56..68w). BoundaryRaysOnly exposes that
        //   contradiction on 180w and keeps 360w accurate.
        for y in 420..604usize {
            for x in 420..604usize {
                let dx = x as f64 - 512.0;
                let dy = y as f64 - 512.0;
                let r = dx.hypot(dy);
                let ang = dx.atan2(-dy).to_degrees().rem_euclid(360.0);
                let se_arc_inner =
                    (r - 27.0).abs() <= 2.2 && (115.0..=210.0).contains(&ang);
                let se_arc_outer =
                    (r - 54.0).abs() <= 4.0 && (115.0..=210.0).contains(&ang);
                let nw_cliff = shortest_angle_delta(ang, 335.0).abs() <= 26.0
                    && (56.0..=68.0).contains(&r);
                let center_bridge = dx.abs() <= 3.5 && (-18.0..=30.0).contains(&dy);
                if se_arc_inner || se_arc_outer || nw_cliff || center_bridge {
                    surf_raster[[y, x]] = 188;
                }
            }
        }
        let mut terrain = BTreeMap::new();
        terrain.insert(
            36,
            Arc::new(TerrainRaster {
                gray: surf_raster.clone(),
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let mut cfg = MinimapTrackerConfig::production_defaults();
        cfg.sift_min_inliers = 999; // Force SIFT miss cleanly.
        cfg.enable_interframe_sobel = false;
        cfg.enable_auto_layer = false;
        cfg.city_span_world = 180.0;
        cfg.open_world_span_world = 360.0;

        let mut tracker = HybridMinimapTracker::new(cache, cfg).unwrap();
        tracker
            .set_map_m_anchor(36, 1024.0, 1024.0, false, None, "G", Some(10.0))
            .unwrap();
        tracker.span_confirmed = false;

        // Capture a 360w contrast-inverted minimap shifted +4w E, -4w N = pixel (514, 510).
        let (cx_px, cy_px) = (514usize, 510usize);
        let patch_inv = Array2::from_shape_fn((180, 180), |(y, x)| {
            255u8.saturating_sub(surf_raster[[cy_px - 90 + y, cx_px - 90 + x]])
        });
        let mm_sz = 218usize;
        let mm_gray = resize_u8(patch_inv.view(), mm_sz, mm_sz, Interpolation::Linear).unwrap();
        let mut mm_bgr = make_circular_minimap_from_gray(mm_gray.view());
        // Add 335 deg translucent cone and center cyan player arrow.
        let mc = (mm_sz - 1) as f64 * 0.5;
        let r_max = mm_sz as f64 * 0.5;
        for y in 0..mm_sz {
            let dy = y as f64 - mc;
            for x in 0..mm_sz {
                let dx = x as f64 - mc;
                let r_norm = dx.hypot(dy) / r_max;
                if !(0.16..=0.88).contains(&r_norm) {
                    continue;
                }
                let d_ang = shortest_angle_delta(dx.atan2(-dy).to_degrees(), 335.0).abs();
                if d_ang <= 45.0 {
                    let a_rad = (0.40 - 0.45 * r_norm).clamp(0.0, 0.36);
                    let taper = if d_ang <= 38.0 {
                        1.0
                    } else {
                        (45.0 - d_ang) / 7.0
                    };
                    let a = (a_rad * taper).clamp(0.0, 0.42);
                    for ch in 0..3 {
                        let v = mm_bgr[[y, x, ch]] as f64;
                        mm_bgr[[y, x, ch]] =
                            ((1.0 - a) * v + 255.0 * a).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        let su = mm_sz as f64 / 212.0;
        let mut arrow_mask = Array2::<u8>::zeros((mm_sz, mm_sz));
        let nose = Point2i {
            x: (mm_sz as f64 * 0.5).round() as i32,
            y: (mm_sz as f64 * 0.5 - 13.0 * su).round() as i32,
        };
        let w_left = Point2i {
            x: (mm_sz as f64 * 0.5 - 8.5 * su).round() as i32,
            y: (mm_sz as f64 * 0.5 + 9.0 * su).round() as i32,
        };
        let notch = Point2i {
            x: (mm_sz as f64 * 0.5).round() as i32,
            y: (mm_sz as f64 * 0.5 + 4.0 * su).round() as i32,
        };
        let w_right = Point2i {
            x: (mm_sz as f64 * 0.5 + 8.5 * su).round() as i32,
            y: (mm_sz as f64 * 0.5 + 9.0 * su).round() as i32,
        };
        draw_filled_convex_poly_u8(&mut arrow_mask, &[nose, w_left, notch], 255);
        draw_filled_convex_poly_u8(&mut arrow_mask, &[nose, notch, w_right], 255);
        for y in 0..mm_sz {
            for x in 0..mm_sz {
                if arrow_mask[[y, x]] > 0 {
                    mm_bgr[[y, x, 0]] = 255;
                    mm_bgr[[y, x, 1]] = 240;
                    mm_bgr[[y, x, 2]] = 0;
                }
            }
        }

        let mm_g = bgr_to_gray(mm_bgr.view()).unwrap();
        let c_idx = tracker
            .get_or_build_ref_cell(36, 1024.0, 1024.0, false, None, -1)
            .unwrap();
        let (_, _, sc_180) = tracker
            .match_sobel_fast_clean(
                mm_g.view(),
                Some(mm_bgr.view()),
                false,
                c_idx,
                1024.0,
                1024.0,
                180.0,
                42.0,
                0.0,
                Some(335.0),
            )
            .unwrap();
        let (wx_360, wy_360, sc_360) = tracker
            .match_sobel_fast_clean(
                mm_g.view(),
                Some(mm_bgr.view()),
                false,
                c_idx,
                1024.0,
                1024.0,
                360.0,
                42.0,
                0.0,
                Some(335.0),
            )
            .unwrap();
        assert!(
            sc_360 > sc_180,
            "expected true 360w match ({sc_360:.3}) to beat cone-contradicting 180w ({sc_180:.3})"
        );
        let err = (wx_360 - 1028.0).hypot(wy_360 - 1020.0);
        assert!(err <= 4.0, "expected <=4.0w error at true 360w, got {err:.2}w");
    }

    #[test]
    fn cyan_arrow_rescue_preserves_stationary_keyframes_across_low_border_coherence() {
        use crate::ops::morph::draw_filled_convex_poly_u8;
        use crate::ops::Point2i;

        let mut surf_raster = Array2::from_elem((1024, 1024), 130u8);
        for y in 420..604usize {
            for x in 420..604usize {
                let dx = x as f64 - 512.0;
                let dy = y as f64 - 512.0;
                let r = dx.hypot(dy);
                let cliff = ((dx + 18.0).hypot(dy - 12.0) - 34.0).abs() <= 3.5
                    || ((dx - 26.0).hypot(dy + 20.0) - 22.0).abs() <= 3.0
                    || (dx.abs() <= 3.5 && (-48.0..=48.0).contains(&dy));
                if cliff {
                    surf_raster[[y, x]] = 215;
                } else if r < 58.0 && ((x + y) % 19 < 5) {
                    surf_raster[[y, x]] = 50;
                }
            }
        }

        let mm_sz = 218usize;
        let mc = (mm_sz - 1) as f64 * 0.5;
        let r_max = mm_sz as f64 * 0.5;
        let su = mm_sz as f64 / 212.0;
        let build_mm = |cx_px: usize, cy_px: usize, cone_deg: f64, low_coherence_rim: bool| -> Array3<u8> {
            let patch_inv = Array2::from_shape_fn((180, 180), |(y, x)| {
                255u8.saturating_sub(surf_raster[[cy_px - 90 + y, cx_px - 90 + x]])
            });
            let mm_gray = resize_u8(patch_inv.view(), mm_sz, mm_sz, Interpolation::Linear).unwrap();
            let mut mm_bgr = make_circular_minimap_from_gray(mm_gray.view());
            for y in 0..mm_sz {
                let dy = y as f64 - mc;
                for x in 0..mm_sz {
                    let dx = x as f64 - mc;
                    let r_norm = dx.hypot(dy) / r_max;
                    if low_coherence_rim && r_norm > 0.855 {
                        // Neutral mid-gray bleed matching outer terrain luminance collapses
                        // radial circular_border_coherence below gate threshold (< 0.22).
                        mm_bgr[[y, x, 0]] = 125;
                        mm_bgr[[y, x, 1]] = 125;
                        mm_bgr[[y, x, 2]] = 125;
                        continue;
                    }
                    if !(0.16..=0.85).contains(&r_norm) {
                        continue;
                    }
                    let d_ang = shortest_angle_delta(dx.atan2(-dy).to_degrees(), cone_deg).abs();
                    if d_ang <= 45.0 {
                        let a_rad = (0.40 - 0.44 * r_norm).clamp(0.0, 0.36);
                        let taper = if d_ang <= 38.0 { 1.0 } else { (45.0 - d_ang) / 7.0 };
                        let a = (a_rad * taper).clamp(0.0, 0.42);
                        for ch in 0..3 {
                            let v = mm_bgr[[y, x, ch]] as f64;
                            mm_bgr[[y, x, ch]] =
                                ((1.0 - a) * v + 255.0 * a).round().clamp(0.0, 255.0) as u8;
                        }
                    }
                }
            }
            let mut arrow_mask = Array2::<u8>::zeros((mm_sz, mm_sz));
            let nose = Point2i {
                x: (mm_sz as f64 * 0.5).round() as i32,
                y: (mm_sz as f64 * 0.5 - 13.0 * su).round() as i32,
            };
            let w_left = Point2i {
                x: (mm_sz as f64 * 0.5 - 8.5 * su).round() as i32,
                y: (mm_sz as f64 * 0.5 + 9.0 * su).round() as i32,
            };
            let notch = Point2i {
                x: (mm_sz as f64 * 0.5).round() as i32,
                y: (mm_sz as f64 * 0.5 + 4.0 * su).round() as i32,
            };
            let w_right = Point2i {
                x: (mm_sz as f64 * 0.5 + 8.5 * su).round() as i32,
                y: (mm_sz as f64 * 0.5 + 9.0 * su).round() as i32,
            };
            draw_filled_convex_poly_u8(&mut arrow_mask, &[nose, w_left, notch], 255);
            draw_filled_convex_poly_u8(&mut arrow_mask, &[nose, notch, w_right], 255);
            for y in 0..mm_sz {
                for x in 0..mm_sz {
                    if arrow_mask[[y, x]] > 0 {
                        mm_bgr[[y, x, 0]] = 255;
                        mm_bgr[[y, x, 1]] = 240;
                        mm_bgr[[y, x, 2]] = 0;
                    }
                }
            }
            mm_bgr
        };

        let mm_valid = build_mm(512, 512, 0.0, false);
        let mm_low_coh = build_mm(512, 512, 140.0, true);
        let mm_walk_low_coh = build_mm(516, 516, 140.0, true);

        // Part A: MinimapGate preserves stationary keyframes when update_keyframe == false
        // across no_circular_minimap_border, while update_keyframe == true and flashes still reset.
        let mut gate = MinimapGate::new(12.0, 1.5, 0.22, true);
        gate.commit_keyframe_array3(mm_valid.view(), Some(0.0));
        let g_valid = bgr_to_gray(mm_valid.view()).unwrap();
        gate.commit_keyframe_sobel96_from_gray(g_valid.view());

        let (stateless_ok, stateless_coh) = gate.check_border_stateless(mm_low_coh.view());
        assert!(
            !stateless_ok && stateless_coh < 0.22,
            "synthetic low-coherence frame must fall below 0.22 border coherence (got {stateless_coh:.3})"
        );
        let rescue_arr = extract_player_arrow_360(mm_low_coh.view());
        assert!(
            rescue_arr.heading_deg.is_some() && rescue_arr.confidence >= 0.55,
            "synthetic arrow must qualify for cyan-arrow rescue (conf={:.3})",
            rescue_arr.confidence
        );

        let r_peek = gate.check_array3(Some(mm_low_coh.view()), false);
        assert!(!r_peek.valid);
        assert_eq!(r_peek.reason.as_deref(), Some("no_circular_minimap_border"));
        assert!(
            gate.keyframe_sobel96.is_some(),
            "update_keyframe == false must preserve keyframe_sobel96 for cyan-arrow rescue"
        );
        let g_low = bgr_to_gray(mm_low_coh.view()).unwrap();
        let s96_low = MinimapGate::compute_sobel96(g_low.view()).unwrap();
        assert!(
            gate.is_terrain_stationary_sobel96(&s96_low, Some(140.0)),
            "preserved keyframe_sobel96 must confirm stationary terrain on rotated low-coherence frame"
        );

        let r_kf = gate.check_array3(Some(mm_low_coh.view()), true);
        assert!(!r_kf.valid);
        assert_eq!(r_kf.reason.as_deref(), Some("no_circular_minimap_border"));
        assert!(
            gate.keyframe_sobel96.is_none(),
            "update_keyframe == true must reset keyframes on no_circular_minimap_border"
        );

        gate.commit_keyframe_sobel96_from_gray(g_valid.view());
        let blank = Array3::<u8>::zeros((mm_sz, mm_sz, 3));
        let r_blank = gate.check_array3(Some(blank.view()), false);
        assert_eq!(r_blank.reason.as_deref(), Some("blank_or_flash_frame"));
        assert!(gate.keyframe_sobel96.is_none());

        // Part B: Full tracker step_core keeps stationary_skip (0.0w drift) on low-coherence
        // spin frame via cyan-arrow rescue, and breaks stationary when terrain actually shifts.
        let tmp = TempDirGuard::new("gh_mt_cyan_rescue_sobel96");
        let mut terrain = BTreeMap::new();
        terrain.insert(
            36,
            Arc::new(TerrainRaster {
                gray: surf_raster,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let mut cfg = MinimapTrackerConfig::production_defaults();
        cfg.sift_min_inliers = 999;
        cfg.enable_auto_layer = false;
        cfg.city_span_world = 360.0;
        cfg.open_world_span_world = 360.0;

        let mut tracker = HybridMinimapTracker::new(cache, cfg).unwrap();
        tracker
            .set_map_m_anchor(36, 1024.0, 1024.0, false, None, "G", Some(10.0))
            .unwrap();

        let pose1 = tracker
            .step_array3(Some(mm_valid.view()), Some(11.0), None)
            .unwrap();
        assert_eq!(pose1.state, TrackerState::Tracking);
        let pose1_settled = tracker
            .step_array3(Some(mm_valid.view()), Some(11.1), None)
            .unwrap();
        assert_eq!(pose1_settled.match_method, "stationary_skip");
        let (x_settled, y_settled) = (
            pose1_settled.world_x.unwrap(),
            pose1_settled.world_y.unwrap(),
        );

        assert!(!tracker.gate.check_border_stateless(mm_low_coh.view()).0);
        let pose2 = tracker
            .step_array3(Some(mm_low_coh.view()), Some(11.2), None)
            .unwrap();
        assert_eq!(
            pose2.match_method, "stationary_skip",
            "rotated stationary minimap rescued from no_circular_minimap_border must stay stationary_skip"
        );
        assert_eq!(pose2.world_x, Some(x_settled));
        assert_eq!(pose2.world_y, Some(y_settled));

        let pose3 = tracker
            .step_array3(Some(mm_walk_low_coh.view()), Some(11.3), None)
            .unwrap();
        assert_ne!(
            pose3.match_method, "stationary_skip",
            "real 4px terrain displacement under low border coherence must break stationary_skip"
        );
    }

    #[test]
    fn verify_active_floor_composite_keeps_chasm_active_floor_and_rejects_opaque_decoy_floor() {
        // Reproduces diag_20261210_142433 (Map 36 Floor 221 chasm vs opaque Floor 223 B3):
        // Part A: Player glides over a transparent chasm (center alpha == 0) between two cliffs
        //         of active Floor 221 while solid-opaque Floor 223 (B3) overlaps with dark void.
        //         Tracker must stay on Floor 221 and NEVER switch to non-matching Floor 223 or G.
        // Part B: Player actually leaves the underground floor onto bright surface terrain ->
        //         tracker must cleanly drop back to Surface G.
        let tmp = TempDirGuard::new("gh_mt_map36_chasm_floor");
        let mut surf_raster = Array2::<u8>::from_elem((1024, 1024), 52);
        // Surface around (1024, 1024) is mostly dark void (Map 36 sky void); add textured surface
        // patch at (400, 400) for Part B cave-exit verification.
        let surf_textured = build_textured_gray(256, 256, 0.21, 0.17, 0.4);
        for y in 0..256 {
            for x in 0..256 {
                surf_raster[[72 + y, 72 + x]] = surf_textured[[y, x]];
            }
        }
        let mut terrain = BTreeMap::new();
        terrain.insert(
            36,
            Arc::new(TerrainRaster {
                gray: surf_raster,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );

        let mm_json = r#"{
            "version": "4.0.0",
            "maps": {
                "36": {
                    "id": 36,
                    "name": "Ancient Sacred Mountain",
                    "point_groups": [{
                        "id": 164,
                        "map_id": 36,
                        "name": "",
                        "floors": [
                            {
                                "id": 221,
                                "floor_name": "Dragons Residence",
                                "floor_short": "B1",
                                "index": 0,
                                "overlay": {"url": "https://x/221.png", "l_x": 0.0, "l_y": 0.0, "r_x": 2048.0, "r_y": 2048.0}
                            },
                            {
                                "id": 223,
                                "floor_name": "Heart",
                                "floor_short": "B3",
                                "index": 1,
                                "overlay": {"url": "https://x/223.png", "l_x": 0.0, "l_y": 0.0, "r_x": 2048.0, "r_y": 2048.0}
                            }
                        ]
                    }]
                }
            }
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(mm_json).unwrap());

        // Floor 221: textured cliffs on left & right of x=1024 with a 44w-wide transparent chasm
        // centered at x=1024 (alpha=0 at center, ~60% opaque in the 180w minimap annulus).
        // Around (400, 400) for Part B, also transparent at center with opaque edge far out.
        let pat_221 = build_textured_gray(512, 512, 0.27, 0.31, 0.9);
        let png_221 = make_rgba_png_from_fn(512, 512, |x, y| {
            let wx = (x as f64) * 4.0;
            let in_chasm = (wx - 1024.0).abs() <= 22.0;
            let in_part_b_outside = (wx - 400.0).abs() <= 35.0;
            if in_chasm || in_part_b_outside {
                [0, 0, 0, 0]
            } else {
                let v = pat_221[[y as usize, x as usize]];
                [v, v, v, 255]
            }
        });
        // Decoy Floor 223 (B3): solid opaque dark disk everywhere with weak unrelated ripples.
        let png_223 = make_rgba_png_from_fn(512, 512, |x, y| {
            let v = (42 + ((x * 3 + y * 7) % 10)) as u8;
            [v, v, v, 255]
        });

        let mut overlays = HashMap::new();
        overlays.insert((36, 164, 221), png_221);
        overlays.insert((36, 164, 223), png_223);

        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::production_defaults())
            .unwrap()
            .with_multimap_db(db)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays }));
        tracker.span_confirmed = true;
        tracker.confirmed_span_world = 180.0;

        // Live minimap over the Floor 221 chasm at (1024, 1024): exact Floor 221 composite.
        let (comp_221, _, _) =
            tracker.extract_ug_composite_patch(36, 221, 1024.0, 1024.0, 90.0, 1.0);
        let mm_chasm = comp_221.unwrap();

        tracker
            .fsm
            .set_anchor(36, 1024.0, 1024.0, 1.0, true, Some(221), "B1")
            .unwrap();
        for k in 0..5 {
            let switched = tracker.verify_active_floor_composite(
                mm_chasm.view(),
                36,
                1024.0,
                1024.0,
                None,
                1.2 + k as f64 * 0.2,
                false,
            );
            assert!(
                !switched,
                "tick {k}: gliding over Floor 221 chasm must NOT switch to {:?} (ug={})",
                tracker.fsm.floor_id,
                tracker.fsm.is_underground
            );
        }
        assert!(tracker.fsm.is_underground);
        assert_eq!(tracker.fsm.floor_id, Some(221));

        // Part B: Leaving underground onto textured surface at (400, 400) where live minimap shows
        // real surface terrain (not Floor 221 or B3) -> must drop cleanly to Surface G.
        let (surf_patch, _) = tracker
            .tile_cache
            .extract_local_patch(36, 400.0, 400.0, 90.0, 1.0);
        let mm_surface = surf_patch.unwrap();
        tracker
            .fsm
            .set_anchor(36, 400.0, 400.0, 5.0, true, Some(221), "B1")
            .unwrap();
        let mut dropped = false;
        for k in 0..5 {
            if tracker.verify_active_floor_composite(
                mm_surface.view(),
                36,
                400.0,
                400.0,
                None,
                5.2 + k as f64 * 0.2,
                false,
            ) {
                dropped = true;
                break;
            }
        }
        assert!(dropped, "leaving underground onto surface terrain must drop floor to G");
        assert!(!tracker.fsm.is_underground);
        assert_eq!(tracker.fsm.floor_id, None);
    }

    #[test]
    fn stationary_skip_reprobes_unverified_anchor_hold_and_recovers_floor_and_position() {
        // Reproduces diag_20261210_142557:
        // Tracker sits on a stale wrong pose on Surface G (98w off from true position on Floor 221)
        // in anchor_hold (unverified pose), then the player stands completely still.
        // Stationary fast-path must periodically re-probe while holding an unverified pose and
        // recover Floor 221 + true position via probe_candidate_layers instead of staying frozen.
        let tmp = TempDirGuard::new("gh_mt_map36_stationary_reprobe");
        let surf_raster = Array2::<u8>::from_elem((1024, 1024), 48);
        let mut terrain = BTreeMap::new();
        terrain.insert(
            36,
            Arc::new(TerrainRaster {
                gray: surf_raster,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let mm_json = r#"{
            "version": "4.0.0",
            "maps": {
                "36": {
                    "id": 36,
                    "name": "Ancient Sacred Mountain",
                    "point_groups": [{
                        "id": 164,
                        "map_id": 36,
                        "name": "",
                        "floors": [{
                            "id": 221,
                            "floor_name": "Dragons Residence",
                            "floor_short": "B1",
                            "index": 0,
                            "overlay": {"url": "https://x/221.png", "l_x": 600.0, "l_y": 600.0, "r_x": 1400.0, "r_y": 1400.0}
                        }]
                    }]
                }
            }
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(mm_json).unwrap());

        // Rich multi-scale SIFT-friendly texture on Floor 221 (800x800, 1 px/world unit).
        let mut pat_221 = build_textured_gray(800, 800, 0.13, 0.17, 0.3);
        for by in (20..780).step_by(28) {
            for bx in (20..780).step_by(28) {
                let h = ((bx * 73 + by * 151) ^ (bx * by)) % 97;
                let rad = 3 + (h % 5);
                let val = if h % 2 == 0 { 230u8 } else { 28u8 };
                for dy in 0..rad {
                    for dx in 0..rad {
                        pat_221[[by + dy, bx + dx]] = val;
                    }
                }
            }
        }
        let png_221 = make_rgba_png_from_fn(800, 800, |x, y| {
            let v = pat_221[[y as usize, x as usize]];
            [v, v, v, 255]
        });
        let mut overlays = HashMap::new();
        overlays.insert((36, 164, 221), png_221);

        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::production_defaults())
            .unwrap()
            .with_multimap_db(db)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays }));

        // True player pose: (1068, 992) on Floor 221 at span=180w (98w east of wrong anchor (970, 1000)).
        let (true_x, true_y) = (1068.0, 992.0);
        let (wrong_x, wrong_y) = (970.0, 1000.0);
        let (mm_true_patch, _, _) =
            tracker.extract_ug_composite_patch(36, 221, true_x, true_y, 90.0, 1.0);
        let mm_still = make_circular_minimap_from_gray(
            resize_u8(mm_true_patch.unwrap().view(), 218, 218, Interpolation::Linear)
                .unwrap()
                .view(),
        );

        // Start anchored at wrong position on Surface G (after grace expires).
        tracker
            .set_manual_anchor(36, wrong_x, wrong_y, false, None, "G", false, Some(1.0))
            .unwrap();

        let mut last_pose = None;
        for step_i in 0..18 {
            let ts = 5.0 + step_i as f64 * 0.5;
            let pose = tracker
                .step_array3(Some(mm_still.view()), Some(ts), None)
                .unwrap();
            last_pose = Some(pose);
            if tracker.fsm.is_underground && tracker.fsm.floor_id == Some(221) {
                break;
            }
        }
        let p = last_pose.unwrap();
        assert!(
            p.is_underground && p.floor_id == Some(221),
            "stationary unverified anchor_hold must re-probe and recover Floor 221 (got ug={} fid={:?} method={} pos=({:?},{:?}))",
            p.is_underground,
            p.floor_id,
            p.match_method,
            p.world_x,
            p.world_y
        );
        let err = (p.world_x.unwrap() - true_x).hypot(p.world_y.unwrap() - true_y);
        assert!(
            err < 12.0,
            "recovered Floor 221 pose must match true position within 12w, got err={err:.2}w"
        );
    }

    #[test]
    fn sustained_anchor_hold_drops_latched_underground_and_times_out_on_changing_unmatchable_frames() {
        // Part A: Leaving underground onto open-world (360w) surface while stuck in anchor_hold at
        //         stale city span (180w) must unlock span_confirmed and drop floor back to G.
        let tmp = TempDirGuard::new("gh_mt_sustained_hold_recover");
        let surf_raster = build_textured_gray(1024, 1024, 0.19, 0.23, 0.7);
        let mut terrain = BTreeMap::new();
        terrain.insert(
            36,
            Arc::new(TerrainRaster {
                gray: surf_raster.clone(),
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let mm_json = r#"{
            "version": "4.0.0",
            "maps": {
                "36": {
                    "id": 36,
                    "name": "Ancient Sacred Mountain",
                    "point_groups": [{
                        "id": 164,
                        "map_id": 36,
                        "name": "",
                        "floors": [{
                            "id": 223,
                            "floor_name": "Heart",
                            "floor_short": "B3",
                            "index": 0,
                            "overlay": {"url": "https://x/223.png", "l_x": 600.0, "l_y": 600.0, "r_x": 1400.0, "r_y": 1400.0}
                        }]
                    }]
                }
            }
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(mm_json).unwrap());
        let png_223 = make_rgba_png_from_fn(400, 400, |x, y| {
            let v = (40 + ((x * 5 + y * 3) % 8)) as u8;
            [v, v, v, 255]
        });
        let mut overlays = HashMap::new();
        overlays.insert((36, 164, 223), png_223);

        let mut cfg = MinimapTrackerConfig::production_defaults();
        cfg.sift_min_inliers = 999; // force Sobel + composite path (simulates sparse sky islands)
        cfg.lost_timeout_seconds = 6.0;
        let mut tracker = HybridMinimapTracker::new(Arc::clone(&cache), cfg.clone())
            .unwrap()
            .with_multimap_db(Arc::clone(&db))
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays: overlays.clone() }));

        // Anchor underground on B3 with stale city span (180w), then feed open-world (360w) surface frames.
        tracker
            .set_manual_anchor(36, 1024.0, 1024.0, true, Some(223), "B3", false, Some(1.0))
            .unwrap();
        tracker.span_confirmed = true;
        tracker.confirmed_span_world = 180.0;
        tracker.zoom_regime = ZoomRegime::City;

        let mut dropped_to_surface = false;
        for step_i in 0..16 {
            let ts = 5.0 + step_i as f64 * 0.25;
            let wx = 1024.0 + step_i as f64 * 2.0;
            let (sp, _) = tracker
                .tile_cache
                .extract_local_patch(36, wx, 1024.0, 180.0, 0.5);
            let mm = make_circular_minimap_from_gray(
                resize_u8(sp.unwrap().view(), 218, 218, Interpolation::Linear)
                    .unwrap()
                    .view(),
            );
            let pose = tracker
                .step_array3(Some(mm.view()), Some(ts), None)
                .unwrap();
            if !pose.is_underground {
                dropped_to_surface = true;
                break;
            }
        }
        assert!(
            dropped_to_surface,
            "leaving underground onto open-world (360w) surface while latched on B3 at city span must drop to G"
        );

        // Part B: Continuously changing unmatchable frames must NOT stay in Tracking anchor_hold
        //         indefinitely past lost_timeout_seconds; short holds (< lost_timeout_seconds) still hold.
        let mut tracker_b = HybridMinimapTracker::new(cache, cfg)
            .unwrap()
            .with_multimap_db(db)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays }));
        tracker_b
            .set_manual_anchor(36, 1024.0, 1024.0, true, Some(223), "B3", false, Some(1.0))
            .unwrap();

        // Feed distinct changing noise frames that never match any terrain (and defeat phaseCorrelate).
        let mut held_short = false;
        let mut became_lost = false;
        for step_i in 0..45 {
            let ts = 5.0 + step_i as f64 * 0.25; // spans 0..11s > lost_timeout_seconds (6.0s)
            let phase_shift = step_i as f64 * 1.73;
            let unmatchable = build_textured_gray(218, 218, 0.41 + 0.03 * (step_i % 5) as f64, 0.37, phase_shift);
            let mm = make_circular_minimap_from_gray(unmatchable.view());
            let pose = tracker_b
                .step_array3(Some(mm.view()), Some(ts), None)
                .unwrap();
            if step_i == 6 {
                // At 1.5s (< 6.0s timeout), short hold must remain Tracking.
                held_short = pose.state == TrackerState::Tracking;
            }
            if pose.state == TrackerState::Lost {
                became_lost = true;
                break;
            }
        }
        assert!(held_short, "short low-texture anchor_hold (< lost_timeout_seconds) must still hold Tracking");
        assert!(
            became_lost,
            "sustained anchor_hold past lost_timeout_seconds on changing unmatchable frames must transition to Lost (got state={:?} ug={})",
            tracker_b.fsm.state,
            tracker_b.fsm.is_underground
        );
        assert!(
            !tracker_b.fsm.is_underground && tracker_b.fsm.floor_id.is_none(),
            "expiring to Lost from stale anchor_hold must clear latched underground floor"
        );
    }

    #[test]
    fn probe_candidate_layers_recovers_chasm_underground_floor_from_wrong_opaque_floor() {
        // Reproduces recovery from diag_20261210_142433 frame_08..17 when already mis-latched on
        // opaque decoy B3 (223) while gliding over Floor 221's transparent chasm (center alpha == 0).
        let tmp = TempDirGuard::new("gh_mt_map36_recover_chasm");
        let surf_raster = Array2::<u8>::from_elem((1024, 1024), 48);
        let mut terrain = BTreeMap::new();
        terrain.insert(
            36,
            Arc::new(TerrainRaster {
                gray: surf_raster,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = Arc::new(
            LruTerrainTileCache::from_config(TileCacheConfig {
                max_tiles: 16,
                tile_size: 256,
                npz_path: None,
                use_default_npz: false,
                disk_cache_dir: Some(tmp.0.join("tiles")),
                terrain_data: terrain,
                tile_provider: None,
                async_fetch: false,
            })
            .unwrap(),
        );
        let mm_json = r#"{
            "version": "4.0.0",
            "maps": {
                "36": {
                    "id": 36,
                    "name": "Ancient Sacred Mountain",
                    "point_groups": [{
                        "id": 164,
                        "map_id": 36,
                        "name": "",
                        "floors": [
                            {
                                "id": 221,
                                "floor_name": "Dragons Residence",
                                "floor_short": "B1",
                                "index": 0,
                                "overlay": {"url": "https://x/221.png", "l_x": 600.0, "l_y": 600.0, "r_x": 1400.0, "r_y": 1400.0}
                            },
                            {
                                "id": 223,
                                "floor_name": "Heart",
                                "floor_short": "B3",
                                "index": 1,
                                "overlay": {"url": "https://x/223.png", "l_x": 600.0, "l_y": 600.0, "r_x": 1400.0, "r_y": 1400.0}
                            }
                        ]
                    }]
                }
            }
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(mm_json).unwrap());

        let mut pat_221 = build_textured_gray(800, 800, 0.13, 0.17, 0.3);
        for by in (20..780).step_by(24) {
            for bx in (20..780).step_by(24) {
                let h = ((bx * 67 + by * 139) ^ (bx * by)) % 89;
                let rad = 3 + (h % 5);
                let val = if h % 2 == 0 { 228u8 } else { 30u8 };
                for dy in 0..rad {
                    for dx in 0..rad {
                        pat_221[[by + dy, bx + dx]] = val;
                    }
                }
            }
        }
        // Chasm strip around world x=1000 (image x=400, ±18w transparent).
        let png_221 = make_rgba_png_from_fn(800, 800, |x, y| {
            let dx = (x as isize - 400).abs();
            if dx <= 18 {
                [0, 0, 0, 0]
            } else {
                let v = pat_221[[y as usize, x as usize]];
                [v, v, v, 255]
            }
        });
        let png_223 = make_rgba_png_from_fn(800, 800, |x, y| {
            let v = (42 + ((x * 3 + y * 5) % 8)) as u8;
            [v, v, v, 255]
        });

        let mut overlays = HashMap::new();
        overlays.insert((36, 164, 221), png_221);
        overlays.insert((36, 164, 223), png_223);

        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::production_defaults())
            .unwrap()
            .with_multimap_db(db)
            .with_ug_provider(Arc::new(MockUgFloorProvider { overlays }));

        // Start mis-latched on B3 (223) near (1025, 1000) while gliding over Floor 221's chasm at (1000, 1000).
        tracker
            .set_manual_anchor(36, 1025.0, 1000.0, true, Some(223), "B3", false, Some(1.0))
            .unwrap();
        let (comp_221, _, _) =
            tracker.extract_ug_composite_patch(36, 221, 1000.0, 1000.0, 90.0, 1.0);
        let mm_chasm = make_circular_minimap_from_gray(
            resize_u8(comp_221.unwrap().view(), 218, 218, Interpolation::Linear)
                .unwrap()
                .view(),
        );

        let mut recovered = false;
        for step_i in 0..12 {
            let ts = 5.0 + step_i as f64 * 0.5;
            let pose = tracker
                .step_array3(Some(mm_chasm.view()), Some(ts), None)
                .unwrap();
            if pose.is_underground && pose.floor_id == Some(221) {
                recovered = true;
                break;
            }
        }
        assert!(
            recovered,
            "tracker mis-latched on B3 over Floor 221 chasm must recover Floor 221 via probe_candidate_layers (got ug={} fid={:?})",
            tracker.fsm.is_underground,
            tracker.fsm.floor_id
        );
    }
}
