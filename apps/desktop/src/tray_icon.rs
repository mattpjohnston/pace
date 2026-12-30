use crate::ui_prefs::TrayFocus;
use pace_core::{DashboardSnapshot, PaceStatus, ProviderState, QuotaWindow, Ratio, WindowKind};
use tauri::image::Image;

pub(super) const TRAY_ICON_SIZE: u32 = 44;

const CANVAS_U16: u16 = 44;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum PillSeverity {
    Normal = 0,
    BurningHot = 1,
    Exhausted = 2,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PillMeter {
    pub(super) remaining: Option<f32>,
    pub(super) severity: PillSeverity,
}

impl PillMeter {
    pub(super) const EMPTY: Self = Self {
        remaining: None,
        severity: PillSeverity::Normal,
    };
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TrayMeterState {
    pub(super) top: PillMeter,
    pub(super) bottom: PillMeter,
    pub(super) degraded_count: u16,
}

impl TrayMeterState {
    pub(super) const IDLE: Self = Self {
        top: PillMeter::EMPTY,
        bottom: PillMeter::EMPTY,
        degraded_count: 0,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TrayIconColorMode {
    /// Monochrome alpha mask tinted automatically by macOS `AppKit`.
    Template,
    /// Explicit RGBA colors with subtle contrast halo for Windows and Linux panels.
    Monochrome { dark_bar: bool },
}

fn ratio_remaining_f32(used: Ratio) -> f32 {
    let rem_per_10k = 1_000_000_u32.saturating_sub(used.to_ppm()) / 100;
    let bounded = u16::try_from(rem_per_10k.min(10_000)).unwrap_or(0);
    f32::from(bounded) / 10_000.0
}

const fn window_severity(pace: &PaceStatus) -> PillSeverity {
    match pace {
        PaceStatus::Exhausted => PillSeverity::Exhausted,
        PaceStatus::BurningHot { .. } => PillSeverity::BurningHot,
        PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst | PaceStatus::Unknown => {
            PillSeverity::Normal
        }
    }
}

fn tighter_meter(current: Option<PillMeter>, candidate: PillMeter) -> PillMeter {
    let Some(prev) = current else {
        return candidate;
    };
    let cand_rem = candidate.remaining.unwrap_or(1.0);
    let prev_rem = prev.remaining.unwrap_or(1.0);
    if candidate.severity > prev.severity
        || (candidate.severity == prev.severity && cand_rem < prev_rem)
    {
        candidate
    } else {
        prev
    }
}

fn window_meter(win: &QuotaWindow) -> PillMeter {
    PillMeter {
        remaining: Some(ratio_remaining_f32(win.used)),
        severity: window_severity(&win.pace),
    }
}

fn bucket_windows(windows: &[QuotaWindow]) -> (Option<PillMeter>, Option<PillMeter>) {
    let mut short: Option<PillMeter> = None;
    let mut long: Option<PillMeter> = None;
    for win in windows {
        let candidate = window_meter(win);
        match win.kind {
            WindowKind::Rolling5h | WindowKind::DailyApi => {
                short = Some(tighter_meter(short, candidate));
            }
            WindowKind::Weekly7d | WindowKind::Monthly | WindowKind::Balance => {
                long = Some(tighter_meter(long, candidate));
            }
        }
    }
    (short, long)
}

fn extract_overall_meter_state(
    snapshot: &DashboardSnapshot,
    degraded_count: u16,
) -> TrayMeterState {
    let mut short: Option<PillMeter> = None;
    let mut long: Option<PillMeter> = None;
    let skip_inactive = snapshot
        .providers
        .iter()
        .any(|p| p.account_active != Some(false));

    for provider in &snapshot.providers {
        if skip_inactive && provider.account_active == Some(false) {
            continue;
        }
        let ProviderState::Active { windows, .. } = &provider.state else {
            continue;
        };
        let (p_short, p_long) = bucket_windows(windows);
        if let Some(s) = p_short {
            short = Some(tighter_meter(short, s));
        }
        if let Some(l) = p_long {
            long = Some(tighter_meter(long, l));
        }
    }

    TrayMeterState {
        top: short.unwrap_or(PillMeter::EMPTY),
        bottom: long.unwrap_or(PillMeter::EMPTY),
        degraded_count,
    }
}

fn extract_pinned_meter_state(
    snapshot: &DashboardSnapshot,
    pinned_id: pace_core::ProviderId,
    ref_now: u64,
) -> TrayMeterState {
    let mut found = false;
    let mut short: Option<PillMeter> = None;
    let mut long: Option<PillMeter> = None;
    let mut pinned_degraded: u16 = 0;
    let skip_inactive = snapshot
        .providers
        .iter()
        .any(|p| p.id == pinned_id && p.account_active != Some(false));

    for provider in snapshot.providers.iter().filter(|p| p.id == pinned_id) {
        found = true;
        match &provider.state {
            ProviderState::Active { windows, .. } => {
                if !(skip_inactive && provider.account_active == Some(false)) {
                    let (p_short, p_long) = bucket_windows(windows);
                    if let Some(s) = p_short {
                        short = Some(tighter_meter(short, s));
                    }
                    if let Some(l) = p_long {
                        long = Some(tighter_meter(long, l));
                    }
                }
                if pace_core::provider_freshness_tag(
                    provider,
                    snapshot.captured_at_unix_secs,
                    ref_now,
                )
                .is_some()
                {
                    pinned_degraded = pinned_degraded.saturating_add(1);
                }
            }
            ProviderState::Degraded { .. } => {
                pinned_degraded = pinned_degraded.saturating_add(1);
            }
            ProviderState::Unconfigured { .. } => {
                if pace_core::provider_freshness_tag(
                    provider,
                    snapshot.captured_at_unix_secs,
                    ref_now,
                )
                .is_some()
                {
                    pinned_degraded = pinned_degraded.saturating_add(1);
                }
            }
        }
    }

    if !found {
        return TrayMeterState::IDLE;
    }
    let (top, bottom) = match (short, long) {
        (Some(s), Some(l)) => (s, l),
        (Some(only), None) | (None, Some(only)) => (only, PillMeter::EMPTY),
        (None, None) => (PillMeter::EMPTY, PillMeter::EMPTY),
    };
    TrayMeterState {
        top,
        bottom,
        degraded_count: pinned_degraded,
    }
}

#[must_use]
pub(super) fn extract_tray_meter_state(
    snapshot: &DashboardSnapshot,
    focus: TrayFocus,
) -> TrayMeterState {
    let ref_now = pace_core::snapshot_ref_now(snapshot);
    let fresh = pace_core::summarize_snapshot_freshness(snapshot);
    let extra_attn = if fresh.attention_count > 0 {
        u16::from(fresh.attention_count)
    } else {
        u16::from(fresh.bottleneck_tag.is_some())
    };
    let degraded_count = u16::from(snapshot.degraded_count).saturating_add(extra_attn);

    if let Some(pinned_id) = focus.pinned_provider() {
        return extract_pinned_meter_state(snapshot, pinned_id, ref_now);
    }

    if focus == TrayFocus::Overall {
        return extract_overall_meter_state(snapshot, degraded_count);
    }

    let Some(bottleneck) = snapshot.bottleneck.as_ref() else {
        return TrayMeterState {
            top: PillMeter::EMPTY,
            bottom: PillMeter::EMPTY,
            degraded_count,
        };
    };

    let bottleneck_idx = pace_core::find_bottleneck_provider_idx(&snapshot.providers, bottleneck);

    let mut short: Option<PillMeter> = None;
    let mut long: Option<PillMeter> = None;
    let mut other: Option<PillMeter> = None;
    let skip_inactive = snapshot
        .providers
        .iter()
        .any(|p| p.account_active != Some(false));

    for (idx, provider) in snapshot.providers.iter().enumerate() {
        let ProviderState::Active { windows, .. } = &provider.state else {
            continue;
        };
        if bottleneck_idx == Some(idx) {
            let (b_short, b_long) = bucket_windows(windows);
            short = b_short;
            long = b_long;
        } else if !(skip_inactive && provider.account_active == Some(false)) {
            for win in windows {
                other = Some(tighter_meter(other, window_meter(win)));
            }
        }
    }

    let (top, bottom) = match (short, long) {
        (Some(s), Some(l)) => (s, l),
        (Some(only), None) | (None, Some(only)) => (only, other.unwrap_or(PillMeter::EMPTY)),
        (None, None) => (
            PillMeter {
                remaining: Some(f32::from(100_u8.saturating_sub(bottleneck.used_percent)) / 100.0),
                severity: window_severity(&bottleneck.pace),
            },
            other.unwrap_or(PillMeter::EMPTY),
        ),
    };

    TrayMeterState {
        top,
        bottom,
        degraded_count,
    }
}

#[derive(Clone, Copy)]
struct PillSpec {
    cx: f32,
    cy: f32,
    half_w: f32,
    half_h: f32,
}

const TOP_PILL: PillSpec = PillSpec {
    cx: 22.0,
    cy: 16.5,
    half_w: 16.5,
    half_h: 4.4,
};

const BOTTOM_PILL: PillSpec = PillSpec {
    cx: 22.0,
    cy: 29.0,
    half_w: 16.5,
    half_h: 2.5,
};

/// Shortened bottom track used only when live meters coexist with a degraded provider,
/// leaving flush space on the right (`x ∈ [33.5, 38.5]`) for the inline anomaly dot.
const BOTTOM_PILL_WITH_PIP: PillSpec = PillSpec {
    cx: 18.5,
    cy: 29.0,
    half_w: 13.0,
    half_h: 2.5,
};

const DEGRADED_PIP_CENTER: (f32, f32) = (36.0, 29.0);
const DEGRADED_PIP_RADIUS: f32 = 2.5;

fn sd_rounded_box(px: f32, py: f32, pill: PillSpec, radius: f32) -> f32 {
    let qx = (px - pill.cx).abs() - (pill.half_w - radius);
    let qy = (py - pill.cy).abs() - (pill.half_h - radius);
    let out_dist = qx.max(0.0).hypot(qy.max(0.0));
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - radius
}

fn sd_segment(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let pax = px - a.0;
    let pay = py - a.1;
    let bax = b.0 - a.0;
    let bay = b.1 - a.1;
    let denom = bax.mul_add(bax, bay * bay);
    let h = if denom > 0.0 {
        (pax.mul_add(bax, pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    bax.mul_add(-h, pax).hypot(bay.mul_add(-h, pay))
}

fn smooth_coverage(dist: f32) -> f32 {
    // 1.1px transition band gives crisp Retina anti-aliasing without fuzzy edges.
    (0.55 - dist).clamp(0.0, 1.0)
}

fn clamp_channel_u8(v: f32) -> u8 {
    let rounded = v.clamp(0.0, 255.0).round();
    if !rounded.is_finite() || rounded <= 0.0 {
        return 0;
    }
    let mut out = 0_u8;
    for step in [128_u8, 64, 32, 16, 8, 4, 2, 1] {
        if f32::from(out.saturating_add(step)) <= rounded {
            out = out.saturating_add(step);
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PixelLayer {
    TopTrack,
    BottomTrack,
    TopFill,
    BottomFill,
    DegradedPip,
    Slash,
}

#[derive(Clone, Copy)]
struct PixelSample {
    fg_alpha: f32,
    halo_alpha: f32,
    layer: PixelLayer,
}

struct PillSample {
    alpha: f32,
    halo_cov: f32,
    is_fill: bool,
}

fn empty_track_tinted(meter: PillMeter) -> bool {
    match meter.severity {
        PillSeverity::Exhausted => true,
        PillSeverity::BurningHot => meter.remaining.is_some_and(|r| r.clamp(0.0, 1.0) <= 0.01),
        PillSeverity::Normal => false,
    }
}

/// Borderless dual-track meter: flush translucent track with proportional solid fill (hairline when idle).
fn sample_pill(
    px: f32,
    py: f32,
    pill: PillSpec,
    meter: PillMeter,
    highlight_empty_severity: bool,
) -> PillSample {
    let outer_dist = sd_rounded_box(px, py, pill, pill.half_h);
    let outer_cov = smooth_coverage(outer_dist);
    // Restrict the contrast halo strictly to the exterior contour so translucent tracks
    // and hollow idle interiors preserve their exact opacity and tint on Windows/Linux.
    let halo_cov = (smooth_coverage(outer_dist - 1.15) - outer_cov).max(0.0);
    if outer_cov <= 0.0 {
        return PillSample {
            alpha: 0.0,
            halo_cov,
            is_fill: false,
        };
    }

    let Some(rem) = meter.remaining else {
        // Idle / unconfigured meter renders a refined hairline capsule.
        let stroke = 1.4;
        let inner_h = (pill.half_h - stroke).max(0.4);
        let inner_dist = sd_rounded_box(
            px,
            py,
            PillSpec {
                cx: pill.cx,
                cy: pill.cy,
                half_w: pill.half_w - stroke,
                half_h: inner_h,
            },
            inner_h,
        );
        let ring = (outer_cov * (1.0 - smooth_coverage(inner_dist))).clamp(0.0, 1.0);
        return PillSample {
            alpha: ring * 0.55,
            halo_cov: halo_cov * 0.6,
            is_fill: false,
        };
    };

    let clamped = rem.clamp(0.0, 1.0);
    let track_opacity = if highlight_empty_severity && empty_track_tinted(meter) {
        0.55
    } else {
        0.30
    };
    let track_bg = outer_cov * track_opacity;
    if clamped <= 0.01 {
        return PillSample {
            alpha: track_bg,
            halo_cov,
            is_fill: false,
        };
    }
    if clamped >= 0.95 {
        return PillSample {
            alpha: outer_cov,
            halo_cov,
            is_fill: true,
        };
    }

    let total_w = pill.half_w * 2.0;
    let fill_w = (total_w * clamped).max(2.0);
    let fill_radius = pill.half_h.min(fill_w * 0.5);
    let fill_left = pill.cx - pill.half_w;
    let fill_pill = PillSpec {
        cx: fill_w.mul_add(0.5, fill_left),
        cy: pill.cy,
        half_w: fill_w * 0.5,
        half_h: pill.half_h,
    };
    let bar_cov = outer_cov * smooth_coverage(sd_rounded_box(px, py, fill_pill, fill_radius));
    PillSample {
        alpha: track_bg.max(bar_cov),
        halo_cov,
        is_fill: bar_cov > 0.1,
    }
}

/// Diagonal slash is strictly reserved for offline/degraded states where no live meter bars exist,
/// matching Apple SF Symbol `.slash` semantics instead of obstructing active quota bars.
const fn shows_offline_slash(state: TrayMeterState) -> bool {
    state.degraded_count > 0 && state.top.remaining.is_none() && state.bottom.remaining.is_none()
}

/// Inline bottom-right anomaly dot surfaces degraded providers alongside unobstructed live meters.
const fn shows_degraded_pip(state: TrayMeterState) -> bool {
    state.degraded_count > 0 && (state.top.remaining.is_some() || state.bottom.remaining.is_some())
}

fn sample_icon_pixel(
    px: f32,
    py: f32,
    state: TrayMeterState,
    highlight_exhausted_track: bool,
) -> PixelSample {
    let has_pip = shows_degraded_pip(state);
    let bottom_spec = if has_pip {
        BOTTOM_PILL_WITH_PIP
    } else {
        BOTTOM_PILL
    };
    let top = sample_pill(px, py, TOP_PILL, state.top, highlight_exhausted_track);
    let bot = sample_pill(px, py, bottom_spec, state.bottom, highlight_exhausted_track);
    let top_wins = top.alpha >= bot.alpha;
    let mut sample = PixelSample {
        fg_alpha: top.alpha.max(bot.alpha),
        halo_alpha: top.halo_cov.max(bot.halo_cov),
        layer: if top_wins {
            if top.is_fill {
                PixelLayer::TopFill
            } else {
                PixelLayer::TopTrack
            }
        } else if bot.is_fill {
            PixelLayer::BottomFill
        } else {
            PixelLayer::BottomTrack
        },
    };

    if has_pip {
        let pip_dist =
            (px - DEGRADED_PIP_CENTER.0).hypot(py - DEGRADED_PIP_CENTER.1) - DEGRADED_PIP_RADIUS;
        let pip_cov = smooth_coverage(pip_dist);
        let pip_halo = (smooth_coverage(pip_dist - 1.15) - pip_cov).max(0.0);
        sample.halo_alpha = sample.halo_alpha.max(pip_halo);
        if pip_cov > sample.fg_alpha {
            sample.fg_alpha = pip_cov;
            sample.layer = PixelLayer::DegradedPip;
        }
    }

    if shows_offline_slash(state) {
        let seg = sd_segment(px, py, (13.5, 32.5), (30.5, 11.5));
        let ko = smooth_coverage(seg - 2.8);
        let slash = smooth_coverage(seg - 1.45);
        let cut = sample.fg_alpha * (1.0 - ko);
        let slash_halo = (smooth_coverage(seg - 2.6) - slash).max(0.0);
        sample.halo_alpha = sample.halo_alpha.max(slash_halo);
        if slash > 0.0 && slash >= cut {
            sample.fg_alpha = cut.max(slash);
            sample.layer = PixelLayer::Slash;
        } else {
            sample.fg_alpha = cut;
        }
    }

    sample.fg_alpha = sample.fg_alpha.clamp(0.0, 1.0);
    sample
}

/// Calibrated light/dark accent colors matching `apps/gui/src/index.css` `--warn-fill` and `--crit-fill`
/// (calibrated for >= 3:1 graphical contrast across light/dark Baro/Pace surfaces).
const fn severity_rgb(
    severity: PillSeverity,
    base_rgb: (u8, u8, u8),
    dark_bar: bool,
) -> (u8, u8, u8) {
    match severity {
        PillSeverity::Exhausted => {
            if dark_bar {
                (209, 56, 52)
            } else {
                (244, 114, 108)
            }
        }
        PillSeverity::BurningHot => {
            if dark_bar {
                (158, 92, 4)
            } else {
                (229, 162, 60)
            }
        }
        PillSeverity::Normal => base_rgb,
    }
}

fn track_rgb(meter: PillMeter, base_rgb: (u8, u8, u8), dark_bar: bool) -> (u8, u8, u8) {
    if empty_track_tinted(meter) {
        severity_rgb(meter.severity, base_rgb, dark_bar)
    } else {
        base_rgb
    }
}

fn monochrome_pixel(sample: PixelSample, state: TrayMeterState, dark_bar: bool) -> [u8; 4] {
    let base_rgb = if dark_bar {
        (29, 29, 31)
    } else {
        (245, 245, 247)
    };
    let fg_rgb = match sample.layer {
        PixelLayer::Slash | PixelLayer::DegradedPip => {
            severity_rgb(PillSeverity::Exhausted, base_rgb, dark_bar)
        }
        PixelLayer::TopFill => severity_rgb(state.top.severity, base_rgb, dark_bar),
        PixelLayer::BottomFill => severity_rgb(state.bottom.severity, base_rgb, dark_bar),
        PixelLayer::TopTrack => track_rgb(state.top, base_rgb, dark_bar),
        PixelLayer::BottomTrack => track_rgb(state.bottom, base_rgb, dark_bar),
    };
    let halo_rgb = if dark_bar {
        (255_u8, 255_u8, 255_u8)
    } else {
        (15_u8, 23_u8, 42_u8)
    };
    let fg_a = sample.fg_alpha.clamp(0.0, 1.0);
    let bg_a = (sample.halo_alpha.clamp(0.0, 1.0) * 0.68) * (1.0 - fg_a);
    let out_a = (fg_a + bg_a).clamp(0.0, 1.0);
    if out_a <= 0.001 {
        return [0, 0, 0, 0];
    }
    let mix = |fg: u8, bg: u8| -> u8 {
        let blended = f32::from(fg).mul_add(fg_a, f32::from(bg) * bg_a) / out_a;
        clamp_channel_u8(blended)
    };
    [
        mix(fg_rgb.0, halo_rgb.0),
        mix(fg_rgb.1, halo_rgb.1),
        mix(fg_rgb.2, halo_rgb.2),
        clamp_channel_u8(out_a * 255.0),
    ]
}

#[must_use]
pub(super) fn render_dual_pill_rgba(
    state: TrayMeterState,
    mode: TrayIconColorMode,
) -> (Vec<u8>, u32, u32) {
    let cap = usize::from(CANVAS_U16) * usize::from(CANVAS_U16) * 4;
    let mut rgba = Vec::with_capacity(cap);
    let highlight_exhausted_track = !matches!(mode, TrayIconColorMode::Template);

    for py in 0..CANVAS_U16 {
        let fy = f32::from(py) + 0.5;
        for px in 0..CANVAS_U16 {
            let fx = f32::from(px) + 0.5;
            let sample = sample_icon_pixel(fx, fy, state, highlight_exhausted_track);
            let px_rgba = match mode {
                TrayIconColorMode::Template => [0, 0, 0, clamp_channel_u8(sample.fg_alpha * 255.0)],
                TrayIconColorMode::Monochrome { dark_bar } => {
                    monochrome_pixel(sample, state, dark_bar)
                }
            };
            rgba.extend_from_slice(&px_rgba);
        }
    }

    (rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE)
}

#[must_use]
pub(super) fn build_tray_image(state: TrayMeterState, mode: TrayIconColorMode) -> Image<'static> {
    let (rgba, width, height) = render_dual_pill_rgba(state, mode);
    Image::new_owned(rgba, width, height)
}

#[cfg(test)]
mod tests {
    use super::{
        PillMeter, PillSeverity, TRAY_ICON_SIZE, TrayIconColorMode, TrayMeterState,
        extract_tray_meter_state, render_dual_pill_rgba,
    };
    use crate::ui_prefs::TrayFocus;
    use pace_core::{
        NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio, SourceHealth,
        WindowDuration, WindowKind, build_dashboard, make_quota_window,
    };

    fn label(s: &str) -> NonEmptyLabel {
        NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback())
    }

    fn pct_ratio(used_pct: f64) -> Ratio {
        Ratio::clamped(used_pct / 100.0).unwrap_or(Ratio::ZERO)
    }

    fn pixel_rgba(rgba: &[u8], x: u32, y: u32) -> [u8; 4] {
        let idx = usize::try_from((y * TRAY_ICON_SIZE + x) * 4).unwrap_or(0);
        [
            rgba.get(idx).copied().unwrap_or(0),
            rgba.get(idx + 1).copied().unwrap_or(0),
            rgba.get(idx + 2).copied().unwrap_or(0),
            rgba.get(idx + 3).copied().unwrap_or(0),
        ]
    }

    fn pixel_alpha(rgba: &[u8], x: u32, y: u32) -> u8 {
        pixel_rgba(rgba, x, y)[3]
    }

    #[test]
    fn extract_tray_meter_state_maps_bottleneck_short_and_long_windows() {
        let idle = build_dashboard(1_765_000_000, Vec::new());
        assert_eq!(
            extract_tray_meter_state(&idle, TrayFocus::Auto),
            TrayMeterState::IDLE
        );

        let claude = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("Claude Pro"),
                windows: vec![
                    make_quota_window(
                        WindowKind::Rolling5h,
                        None,
                        pct_ratio(0.0),
                        Some(pct_ratio(40.0)),
                        WindowDuration::ROLLING_5H,
                        Some(1_765_000_000),
                        None,
                        None,
                    ),
                    make_quota_window(
                        WindowKind::Weekly7d,
                        None,
                        pct_ratio(65.0),
                        Some(pct_ratio(50.0)),
                        WindowDuration::WEEKLY_7D,
                        Some(1_765_000_000),
                        None,
                        None,
                    ),
                ],
                sparkline: vec![65],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let dual = build_dashboard(1_765_000_000, vec![claude]);
        let dual_state = extract_tray_meter_state(&dual, TrayFocus::Auto);
        assert!(dual_state.top.remaining.is_some_and(|v| v > 0.99));
        assert_eq!(dual_state.top.severity, PillSeverity::Normal);
        assert!(
            dual_state
                .bottom
                .remaining
                .is_some_and(|v| (v - 0.35).abs() < 0.02)
        );
        assert_eq!(dual_state.bottom.severity, PillSeverity::BurningHot);
        assert_eq!(dual_state.degraded_count, 0);
    }

    fn single_window_provider(
        id: ProviderId,
        display_name: &str,
        short_code: &str,
        kind: WindowKind,
        used_pct: f64,
        elapsed_pct: f64,
    ) -> ProviderSnapshot {
        let duration = match kind {
            WindowKind::Rolling5h => WindowDuration::ROLLING_5H,
            WindowKind::Weekly7d => WindowDuration::WEEKLY_7D,
            WindowKind::Monthly | WindowKind::Balance => WindowDuration::MONTHLY_30D,
            WindowKind::DailyApi => WindowDuration::DAILY_24H,
        };
        ProviderSnapshot {
            id,
            display_name: label(display_name),
            short_code: label(short_code),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label(display_name),
                windows: vec![make_quota_window(
                    kind,
                    None,
                    pct_ratio(used_pct),
                    Some(pct_ratio(elapsed_pct)),
                    duration,
                    Some(1_765_000_000),
                    None,
                    None,
                )],
                sparkline: vec![u8::from(used_pct >= 50.0) * 100],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }
    }

    #[test]
    fn extract_tray_meter_state_keeps_per_pill_severity_isolated_across_providers() {
        let grok_exhausted = single_window_provider(
            ProviderId::GrokUltra,
            "Grok Ultra",
            "Grok",
            WindowKind::Weekly7d,
            100.0,
            40.0,
        );
        let codex_healthy = single_window_provider(
            ProviderId::ChatGptPlus,
            "ChatGPT Plus",
            "Codex",
            WindowKind::Rolling5h,
            25.0,
            50.0,
        );
        let cross_provider = build_dashboard(1_765_000_000, vec![grok_exhausted, codex_healthy]);
        let state = extract_tray_meter_state(&cross_provider, TrayFocus::Auto);
        assert!(state.top.remaining.is_some_and(|v| v <= 0.01));
        assert_eq!(state.top.severity, PillSeverity::Exhausted);
        assert!(
            state
                .bottom
                .remaining
                .is_some_and(|v| (v - 0.75).abs() < 0.02)
        );
        assert_eq!(state.bottom.severity, PillSeverity::Normal);

        // Pinned single-window provider stays isolated without borrowing unrelated providers' pills.
        let pinned_grok =
            extract_tray_meter_state(&cross_provider, TrayFocus::Provider(ProviderId::GrokUltra));
        assert!(pinned_grok.top.remaining.is_some_and(|v| v <= 0.01));
        assert_eq!(pinned_grok.top.severity, PillSeverity::Exhausted);
        assert_eq!(pinned_grok.bottom, PillMeter::EMPTY);
        assert_eq!(pinned_grok.degraded_count, 0);

        let copilot_active = single_window_provider(
            ProviderId::GitHubCopilot,
            "GitHub Copilot",
            "Copilot",
            WindowKind::Monthly,
            30.0,
            60.0,
        );
        let copilot_dash = build_dashboard(1_765_000_000, vec![copilot_active]);
        let pinned_copilot = extract_tray_meter_state(
            &copilot_dash,
            TrayFocus::Provider(ProviderId::GitHubCopilot),
        );
        assert!(
            pinned_copilot
                .top
                .remaining
                .is_some_and(|v| (v - 0.70).abs() < 0.02)
        );
        assert_eq!(pinned_copilot.top.severity, PillSeverity::Normal);
        assert_eq!(pinned_copilot.bottom, PillMeter::EMPTY);

        // Overall aggregates tightest short and tightest long window across all active providers.
        let overall = extract_tray_meter_state(&cross_provider, TrayFocus::Overall);
        assert!(
            overall
                .top
                .remaining
                .is_some_and(|v| (v - 0.75).abs() < 0.02)
        );
        assert_eq!(overall.top.severity, PillSeverity::Normal);
        assert!(overall.bottom.remaining.is_some_and(|v| v <= 0.01));
        assert_eq!(overall.bottom.severity, PillSeverity::Exhausted);

        // Pinned degraded provider lights the alert badge directly.
        let degraded_codex = ProviderSnapshot {
            id: ProviderId::ChatGptPlus,
            display_name: label("ChatGPT Plus"),
            short_code: label("Codex"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::ParseError,
            detected_path: None,
            state: ProviderState::Degraded {
                reason: label("timeout"),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let deg_dash = build_dashboard(1_765_000_000, vec![degraded_codex]);
        let pinned_deg =
            extract_tray_meter_state(&deg_dash, TrayFocus::Provider(ProviderId::ChatGptPlus));
        assert_eq!(pinned_deg.top, PillMeter::EMPTY);
        assert_eq!(pinned_deg.bottom, PillMeter::EMPTY);
        assert_eq!(pinned_deg.degraded_count, 1);

        // Healthy fallback bottom pill stays monochrome ink, exhausted top track tints calibrated
        // 55% crimson (with zero interior halo bleed), and no diagonal slash cuts across live meters.
        let (mono, _, _) =
            render_dual_pill_rgba(state, TrayIconColorMode::Monochrome { dark_bar: true });
        assert_eq!(pixel_rgba(&mono, 9, 29), [29, 29, 31, 255]);
        assert_eq!(pixel_rgba(&mono, 22, 16), [209, 56, 52, 140]);
        // Normal unfilled bottom track keeps exact 30% alpha without halo washout.
        assert_eq!(pixel_rgba(&mono, 35, 29), [29, 29, 31, 77]);
        assert_eq!(pixel_alpha(&mono, 22, 23), 0);

        // Idle capsule interior stays completely transparent on Windows/Linux Monochrome mode.
        let (idle_mono, _, _) = render_dual_pill_rgba(
            TrayMeterState::IDLE,
            TrayIconColorMode::Monochrome { dark_bar: true },
        );
        assert_eq!(pixel_alpha(&idle_mono, 22, 16), 0);

        // Offline / pinned degraded state (no active meters) renders the calibrated crimson slash.
        let (offline_mono, _, _) =
            render_dual_pill_rgba(pinned_deg, TrayIconColorMode::Monochrome { dark_bar: true });
        assert_eq!(pixel_rgba(&offline_mono, 22, 22), [209, 56, 52, 255]);
    }

    #[test]
    fn render_dual_pill_rgba_scales_low_quotas_proportionally_and_keeps_live_bars_unobstructed() {
        let mixed_live = TrayMeterState {
            top: PillMeter {
                remaining: Some(0.81),
                severity: PillSeverity::Normal,
            },
            bottom: PillMeter {
                remaining: Some(0.0),
                severity: PillSeverity::Exhausted,
            },
            degraded_count: 0,
        };
        let mixed_live_with_degraded = TrayMeterState {
            degraded_count: 1,
            ..mixed_live
        };
        let two_pct = TrayMeterState {
            top: PillMeter {
                remaining: Some(0.02),
                severity: PillSeverity::Normal,
            },
            bottom: PillMeter::EMPTY,
            degraded_count: 0,
        };
        let seventeen_pct = TrayMeterState {
            top: PillMeter {
                remaining: Some(0.17),
                severity: PillSeverity::Normal,
            },
            bottom: PillMeter::EMPTY,
            degraded_count: 0,
        };
        let offline = TrayMeterState {
            top: PillMeter::EMPTY,
            bottom: PillMeter::EMPTY,
            degraded_count: 1,
        };

        let (mixed_rgba, _, _) = render_dual_pill_rgba(mixed_live, TrayIconColorMode::Template);
        let (mixed_deg_rgba, _, _) =
            render_dual_pill_rgba(mixed_live_with_degraded, TrayIconColorMode::Template);
        let (two_rgba, _, _) = render_dual_pill_rgba(two_pct, TrayIconColorMode::Template);
        let (seventeen_rgba, _, _) =
            render_dual_pill_rgba(seventeen_pct, TrayIconColorMode::Template);
        let (offline_rgba, _, _) = render_dual_pill_rgba(offline, TrayIconColorMode::Template);

        // Live meters + degraded provider keep the bars unobstructed (no center slash) and surface
        // a flush inline bottom-right anomaly dot inside the icon silhouette.
        assert_eq!(pixel_alpha(&mixed_deg_rgba, 22, 23), 0);
        assert_eq!(pixel_alpha(&mixed_deg_rgba, 39, 7), 0);
        assert_eq!(pixel_alpha(&mixed_deg_rgba, 20, 16), 255);
        assert_eq!(pixel_alpha(&mixed_deg_rgba, 36, 29), 255);
        assert!(pixel_alpha(&mixed_rgba, 36, 29) < 100);
        let (mixed_deg_mono, _, _) = render_dual_pill_rgba(
            mixed_live_with_degraded,
            TrayIconColorMode::Monochrome { dark_bar: true },
        );
        assert_eq!(pixel_rgba(&mixed_deg_mono, 36, 29), [209, 56, 52, 255]);

        // Template mode always keeps RGB zeroed.
        assert!(
            two_rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0)
        );
        // Zero (bottom), 2%, and 17% remaining produce strictly distinct fills on borderless tracks.
        assert!(pixel_alpha(&mixed_rgba, 6, 29) < 100);
        assert!(pixel_alpha(&two_rgba, 6, 16) > 180);
        assert!(pixel_alpha(&two_rgba, 9, 16) < 100);
        assert!(pixel_alpha(&seventeen_rgba, 9, 16) > 180);

        // Mixed live state (healthy 81% top + exhausted 0% bottom) keeps bars unobstructed —
        // no pace ticks cutting the top bar, no slash across the gap, no external corner dot.
        assert_eq!(pixel_alpha(&mixed_rgba, 22, 23), 0);
        assert_eq!(pixel_alpha(&mixed_rgba, 39, 7), 0);
        assert_eq!(pixel_alpha(&mixed_rgba, 20, 16), 255);

        // BurningHot at 99% used (<= 1% remaining, suppressed fill) retains an amber 55% empty track
        // on Windows/Linux so the warning never vanishes right before exhaustion.
        let burning_99 = TrayMeterState {
            top: PillMeter {
                remaining: Some(0.01),
                severity: PillSeverity::BurningHot,
            },
            bottom: PillMeter::EMPTY,
            degraded_count: 0,
        };
        let (burning_99_mono, _, _) =
            render_dual_pill_rgba(burning_99, TrayIconColorMode::Monochrome { dark_bar: true });
        assert_eq!(pixel_rgba(&burning_99_mono, 22, 16), [158, 92, 4, 140]);

        // Only offline/degraded (no active bars) renders the diagonal slash across the center.
        assert!(pixel_alpha(&offline_rgba, 22, 22) > 200);
    }

    #[test]
    fn render_dual_pill_rgba_dark_taskbar_monochrome_uses_calibrated_light_ink_and_accents() {
        let mode = TrayIconColorMode::Monochrome { dark_bar: false };

        // Healthy bottom fill + exhausted top track + normal unfilled bottom track.
        let exhausted_and_healthy = TrayMeterState {
            top: PillMeter {
                remaining: Some(0.0),
                severity: PillSeverity::Exhausted,
            },
            bottom: PillMeter {
                remaining: Some(0.25),
                severity: PillSeverity::Normal,
            },
            degraded_count: 0,
        };
        let (rgba, _, _) = render_dual_pill_rgba(exhausted_and_healthy, mode);
        assert_eq!(pixel_rgba(&rgba, 9, 29), [245, 245, 247, 255]);
        assert_eq!(pixel_rgba(&rgba, 22, 16), [244, 114, 108, 140]);
        assert_eq!(pixel_rgba(&rgba, 35, 29), [245, 245, 247, 77]);

        // Burning-hot filled bar + empty 99% burning-hot amber track.
        let burning_half = TrayMeterState {
            top: PillMeter {
                remaining: Some(0.5),
                severity: PillSeverity::BurningHot,
            },
            bottom: PillMeter {
                remaining: Some(0.01),
                severity: PillSeverity::BurningHot,
            },
            degraded_count: 0,
        };
        let (burning_rgba, _, _) = render_dual_pill_rgba(burning_half, mode);
        assert_eq!(pixel_rgba(&burning_rgba, 12, 16), [229, 162, 60, 255]);
        assert_eq!(pixel_rgba(&burning_rgba, 22, 29), [229, 162, 60, 140]);

        // Live meter with degraded pip uses calibrated dark-bar crimson.
        let live_degraded = TrayMeterState {
            top: PillMeter {
                remaining: Some(0.8),
                severity: PillSeverity::Normal,
            },
            bottom: PillMeter {
                remaining: Some(0.0),
                severity: PillSeverity::Exhausted,
            },
            degraded_count: 1,
        };
        let (pip_rgba, _, _) = render_dual_pill_rgba(live_degraded, mode);
        assert_eq!(pixel_rgba(&pip_rgba, 36, 29), [244, 114, 108, 255]);

        // Offline/degraded slash uses calibrated dark-bar crimson.
        let offline = TrayMeterState {
            top: PillMeter::EMPTY,
            bottom: PillMeter::EMPTY,
            degraded_count: 1,
        };
        let (slash_rgba, _, _) = render_dual_pill_rgba(offline, mode);
        assert_eq!(pixel_rgba(&slash_rgba, 22, 22), [244, 114, 108, 255]);
    }

    #[test]
    fn extract_tray_meter_state_flags_stale_and_auth_expired_anomalies() {
        let now = 1_765_000_000;
        let auth_failed = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: label("Claude Pro"),
                short_code: label("Claude"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::DetectedNoApi,
                detected_path: Some("/h/.claude".to_owned()),
                state: ProviderState::Unconfigured {
                    hint: label("token expired"),
                },
                last_attempt: Some(pace_core::RefreshAttempt {
                    kind: pace_core::RefreshAttemptKind::AuthExpired,
                    attempted_at_unix_secs: now - 60,
                    detail: Some(label("OAuth token expired")),
                    retry_after_unix_secs: None,
                }),
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        assert_eq!(
            extract_tray_meter_state(&auth_failed, TrayFocus::Auto).degraded_count,
            1
        );
        assert_eq!(
            extract_tray_meter_state(&auth_failed, TrayFocus::Provider(ProviderId::ClaudePro))
                .degraded_count,
            1
        );
    }

    #[test]
    fn extract_tray_meter_state_aggregates_sibling_accounts_for_pinned_and_auto_focus() {
        let now = 1_765_000_000;
        let mut personal = single_window_provider(
            ProviderId::ClaudePro,
            "Claude Pro",
            "Claude",
            WindowKind::Rolling5h,
            20.0,
            50.0,
        );
        personal.account_label = Some(label("Personal"));
        personal.account_active = Some(true);

        let mut work = single_window_provider(
            ProviderId::ClaudePro,
            "Claude Pro",
            "Claude",
            WindowKind::Rolling5h,
            90.0,
            30.0,
        );
        work.account_label = Some(label("Work"));
        work.account_active = Some(false);
        work.source_health = SourceHealth::SnapshotCache;

        let dash = build_dashboard(now, vec![personal, work]);

        // Pinned Claude excludes inactive Work sibling from pill + bottleneck -> picks Personal (80% rem) + 1 stale count.
        let pinned = extract_tray_meter_state(&dash, TrayFocus::Provider(ProviderId::ClaudePro));
        assert!(
            pinned
                .top
                .remaining
                .is_some_and(|v| (v - 0.80).abs() < 0.02)
        );
        assert_eq!(pinned.top.severity, PillSeverity::Normal);
        assert_eq!(pinned.bottom, PillMeter::EMPTY);
        assert_eq!(pinned.degraded_count, 1);

        // Auto picks active Personal bottleneck for top (80% rem) and excludes inactive Work from bottom pill too.
        let auto = extract_tray_meter_state(&dash, TrayFocus::Auto);
        assert!(auto.top.remaining.is_some_and(|v| (v - 0.80).abs() < 0.02));
        assert_eq!(auto.top.severity, PillSeverity::Normal);
        assert_eq!(auto.bottom, PillMeter::EMPTY);
        assert_eq!(auto.degraded_count, 1);
    }
}
