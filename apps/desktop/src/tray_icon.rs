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
        PaceStatus::OnPace { .. } | PaceStatus::Unknown => PillSeverity::Normal,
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
            WindowKind::Weekly7d | WindowKind::Monthly => {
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

    for provider in &snapshot.providers {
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

#[must_use]
pub(super) fn extract_tray_meter_state(
    snapshot: &DashboardSnapshot,
    focus: TrayFocus,
) -> TrayMeterState {
    let degraded_count = u16::from(snapshot.degraded_count);

    if let Some(pinned_id) = focus.pinned_provider() {
        let Some(provider) = snapshot.providers.iter().find(|p| p.id == pinned_id) else {
            return TrayMeterState::IDLE;
        };
        return match &provider.state {
            ProviderState::Active { windows, .. } => {
                let (short, long) = bucket_windows(windows);
                let (top, bottom) = match (short, long) {
                    (Some(s), Some(l)) => (s, l),
                    (Some(only), None) | (None, Some(only)) => (only, PillMeter::EMPTY),
                    (None, None) => (PillMeter::EMPTY, PillMeter::EMPTY),
                };
                TrayMeterState {
                    top,
                    bottom,
                    degraded_count: 0,
                }
            }
            ProviderState::Degraded { .. } => TrayMeterState {
                top: PillMeter::EMPTY,
                bottom: PillMeter::EMPTY,
                degraded_count: 1,
            },
            ProviderState::Unconfigured { .. } => TrayMeterState::IDLE,
        };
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

    let mut short: Option<PillMeter> = None;
    let mut long: Option<PillMeter> = None;
    let mut other: Option<PillMeter> = None;

    for provider in &snapshot.providers {
        let ProviderState::Active { windows, .. } = &provider.state else {
            continue;
        };
        if provider.id == bottleneck.provider_id {
            let (b_short, b_long) = bucket_windows(windows);
            short = b_short;
            long = b_long;
        } else {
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
    cy: 15.0,
    half_w: 17.5,
    half_h: 5.75,
};

const BOTTOM_PILL: PillSpec = PillSpec {
    cx: 22.0,
    cy: 30.25,
    half_w: 17.5,
    half_h: 4.5,
};

fn sd_rounded_box(px: f32, py: f32, pill: PillSpec, radius: f32) -> f32 {
    let qx = (px - pill.cx).abs() - (pill.half_w - radius);
    let qy = (py - pill.cy).abs() - (pill.half_h - radius);
    let out_dist = qx.max(0.0).hypot(qy.max(0.0));
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - radius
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
enum AlertBadge {
    None,
    HollowRing,
    Solid,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PixelLayer {
    Stroke,
    TopFill,
    BottomFill,
    BadgeSolid,
    BadgeHot,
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

fn sample_pill(px: f32, py: f32, pill: PillSpec, remaining: Option<f32>) -> PillSample {
    let outer_dist = sd_rounded_box(px, py, pill, pill.half_h);
    let halo_cov = smooth_coverage(outer_dist - 1.15);
    let outer_cov = smooth_coverage(outer_dist);
    if outer_cov <= 0.0 {
        return PillSample {
            alpha: 0.0,
            halo_cov,
            is_fill: false,
        };
    }

    let Some(rem) = remaining else {
        // Idle / unconfigured meter renders a crisp hollow pill outline.
        let inner_dist = sd_rounded_box(
            px,
            py,
            PillSpec {
                cx: pill.cx,
                cy: pill.cy,
                half_w: pill.half_w - 2.0,
                half_h: (pill.half_h - 2.0).max(0.5),
            },
            (pill.half_h - 2.0).max(0.5),
        );
        let ring = (outer_cov * (1.0 - smooth_coverage(inner_dist))).clamp(0.0, 1.0);
        return PillSample {
            alpha: ring * 0.72,
            halo_cov: halo_cov * 0.65,
            is_fill: false,
        };
    };

    let clamped = rem.clamp(0.0, 1.0);
    if clamped >= 0.95 {
        return PillSample {
            alpha: outer_cov,
            halo_cov,
            is_fill: true,
        };
    }

    let stroke_w = 1.65;
    let inner_dist = sd_rounded_box(
        px,
        py,
        PillSpec {
            cx: pill.cx,
            cy: pill.cy,
            half_w: pill.half_w - stroke_w,
            half_h: (pill.half_h - stroke_w).max(0.5),
        },
        (pill.half_h - stroke_w).max(0.5),
    );
    let inner_cov = smooth_coverage(inner_dist);
    let ring = (outer_cov * (1.0 - inner_cov)).clamp(0.0, 1.0);
    let track_bg = inner_cov * 0.16;

    if clamped <= 0.01 {
        return PillSample {
            alpha: (ring + track_bg).clamp(0.0, 1.0),
            halo_cov,
            is_fill: false,
        };
    }

    let inset = 3.2;
    let bar_half_h = (pill.half_h - inset).max(1.0);
    let total_fill_w = (pill.half_w - inset) * 2.0;
    // Scale proportionally down to a tiny visible sliver rather than snapping wide percentages flat.
    let fill_w = (total_fill_w * clamped).max(1.2);
    let fill_radius = bar_half_h.min(fill_w * 0.5);
    let fill_left = pill.cx - (pill.half_w - inset);
    let fill_pill = PillSpec {
        cx: fill_w.mul_add(0.5, fill_left),
        cy: pill.cy,
        half_w: fill_w * 0.5,
        half_h: bar_half_h,
    };
    let bar_cov = smooth_coverage(sd_rounded_box(px, py, fill_pill, fill_radius));
    PillSample {
        alpha: (ring + track_bg.max(bar_cov)).clamp(0.0, 1.0),
        halo_cov,
        is_fill: bar_cov > 0.1,
    }
}

const fn alert_badge_kind(state: TrayMeterState) -> AlertBadge {
    if state.degraded_count > 0
        || matches!(state.top.severity, PillSeverity::Exhausted)
        || matches!(state.bottom.severity, PillSeverity::Exhausted)
    {
        AlertBadge::Solid
    } else if matches!(state.top.severity, PillSeverity::BurningHot)
        || matches!(state.bottom.severity, PillSeverity::BurningHot)
    {
        AlertBadge::HollowRing
    } else {
        AlertBadge::None
    }
}

fn sample_icon_pixel(px: f32, py: f32, state: TrayMeterState) -> PixelSample {
    let top = sample_pill(px, py, TOP_PILL, state.top.remaining);
    let bot = sample_pill(px, py, BOTTOM_PILL, state.bottom.remaining);
    let mut base_alpha = top.alpha.max(bot.alpha);
    let mut halo_cov = top.halo_cov.max(bot.halo_cov);
    let base_layer = if top.is_fill && top.alpha >= bot.alpha {
        PixelLayer::TopFill
    } else if bot.is_fill {
        PixelLayer::BottomFill
    } else {
        PixelLayer::Stroke
    };

    let badge = alert_badge_kind(state);
    if badge == AlertBadge::None {
        return PixelSample {
            fg_alpha: base_alpha,
            halo_alpha: halo_cov,
            layer: base_layer,
        };
    }

    let badge_dist = (px - 39.0).hypot(py - 7.0) - 3.3;
    let badge_cov = match badge {
        AlertBadge::None => 0.0,
        AlertBadge::Solid => smooth_coverage(badge_dist),
        AlertBadge::HollowRing => {
            let outer = smooth_coverage(badge_dist - 0.3);
            let inner = smooth_coverage(badge_dist + 1.85);
            (outer * (1.0 - inner)).clamp(0.0, 1.0)
        }
    };
    let cutout_cov = smooth_coverage(badge_dist - 1.5);
    base_alpha *= 1.0 - cutout_cov;
    halo_cov = halo_cov.max(smooth_coverage(badge_dist - 1.15));

    if badge_cov > 0.0 && badge_cov >= base_alpha {
        let badge_layer = if badge == AlertBadge::Solid {
            PixelLayer::BadgeSolid
        } else {
            PixelLayer::BadgeHot
        };
        PixelSample {
            fg_alpha: (base_alpha + badge_cov).clamp(0.0, 1.0),
            halo_alpha: halo_cov,
            layer: badge_layer,
        }
    } else {
        PixelSample {
            fg_alpha: base_alpha,
            halo_alpha: halo_cov,
            layer: base_layer,
        }
    }
}

const fn severity_rgb(severity: PillSeverity, base_rgb: (u8, u8, u8)) -> (u8, u8, u8) {
    match severity {
        PillSeverity::Exhausted => (239, 68, 68),
        PillSeverity::BurningHot => (245, 158, 11),
        PillSeverity::Normal => base_rgb,
    }
}

fn monochrome_pixel(sample: PixelSample, state: TrayMeterState, dark_bar: bool) -> [u8; 4] {
    let base_rgb = if dark_bar {
        (26, 28, 34)
    } else {
        (242, 244, 248)
    };
    let fg_rgb = match sample.layer {
        PixelLayer::BadgeSolid => (239, 68, 68),
        PixelLayer::BadgeHot => (245, 158, 11),
        PixelLayer::TopFill => severity_rgb(state.top.severity, base_rgb),
        PixelLayer::BottomFill => severity_rgb(state.bottom.severity, base_rgb),
        PixelLayer::Stroke => base_rgb,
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

    for py in 0..CANVAS_U16 {
        let fy = f32::from(py) + 0.5;
        for px in 0..CANVAS_U16 {
            let fx = f32::from(px) + 0.5;
            let sample = sample_icon_pixel(fx, fy, state);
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
                top_attribution: None,
            },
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

    #[test]
    fn extract_tray_meter_state_keeps_per_pill_severity_isolated_across_providers() {
        let grok_exhausted = ProviderSnapshot {
            id: ProviderId::GrokUltra,
            display_name: label("Grok Ultra"),
            short_code: label("Grok"),
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("Grok Ultra"),
                windows: vec![make_quota_window(
                    WindowKind::Weekly7d,
                    None,
                    pct_ratio(100.0),
                    Some(pct_ratio(40.0)),
                    WindowDuration::WEEKLY_7D,
                    Some(1_765_000_000),
                    None,
                    None,
                )],
                sparkline: vec![100],
                top_attribution: None,
            },
        };
        let codex_healthy = ProviderSnapshot {
            id: ProviderId::ChatGptPlus,
            display_name: label("ChatGPT Plus"),
            short_code: label("Codex"),
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("ChatGPT Plus"),
                windows: vec![make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    pct_ratio(25.0),
                    Some(pct_ratio(50.0)),
                    WindowDuration::ROLLING_5H,
                    Some(1_765_000_000),
                    None,
                    None,
                )],
                sparkline: vec![25],
                top_attribution: None,
            },
        };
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
        let pinned_grok = extract_tray_meter_state(&cross_provider, TrayFocus::GrokUltra);
        assert!(pinned_grok.top.remaining.is_some_and(|v| v <= 0.01));
        assert_eq!(pinned_grok.top.severity, PillSeverity::Exhausted);
        assert_eq!(pinned_grok.bottom, PillMeter::EMPTY);
        assert_eq!(pinned_grok.degraded_count, 0);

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
            source_health: SourceHealth::ParseError,
            detected_path: None,
            state: ProviderState::Degraded {
                reason: label("timeout"),
            },
        };
        let deg_dash = build_dashboard(1_765_000_000, vec![degraded_codex]);
        let pinned_deg = extract_tray_meter_state(&deg_dash, TrayFocus::ChatGptPlus);
        assert_eq!(pinned_deg.top, PillMeter::EMPTY);
        assert_eq!(pinned_deg.bottom, PillMeter::EMPTY);
        assert_eq!(pinned_deg.degraded_count, 1);

        // Healthy fallback bottom pill must stay monochrome ink, never red from the exhausted top pill.
        let (mono, _, _) =
            render_dual_pill_rgba(state, TrayIconColorMode::Monochrome { dark_bar: true });
        assert_eq!(pixel_rgba(&mono, 14, 30), [26, 28, 34, 255]);
        assert!(pixel_rgba(&mono, 39, 7)[0] > 200);
    }

    #[test]
    fn render_dual_pill_rgba_scales_low_quotas_proportionally_and_marks_burning_hot_mask() {
        let zero_rem = TrayMeterState {
            top: PillMeter {
                remaining: Some(0.0),
                severity: PillSeverity::Exhausted,
            },
            bottom: PillMeter::EMPTY,
            degraded_count: 0,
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
        let hot = TrayMeterState {
            top: PillMeter {
                remaining: Some(0.50),
                severity: PillSeverity::BurningHot,
            },
            bottom: PillMeter::EMPTY,
            degraded_count: 0,
        };
        let cool = TrayMeterState {
            top: PillMeter {
                remaining: Some(0.50),
                severity: PillSeverity::Normal,
            },
            bottom: PillMeter::EMPTY,
            degraded_count: 0,
        };

        let (zero_rgba, _, _) = render_dual_pill_rgba(zero_rem, TrayIconColorMode::Template);
        let (two_rgba, _, _) = render_dual_pill_rgba(two_pct, TrayIconColorMode::Template);
        let (seventeen_rgba, _, _) =
            render_dual_pill_rgba(seventeen_pct, TrayIconColorMode::Template);
        let (hot_rgba, _, _) = render_dual_pill_rgba(hot, TrayIconColorMode::Template);
        let (cool_rgba, _, _) = render_dual_pill_rgba(cool, TrayIconColorMode::Template);

        // Template mode always keeps RGB zeroed.
        assert!(
            two_rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0)
        );
        // Zero, 2%, and 17% remaining produce strictly distinct fills at pixel x=8 and x=12.
        assert!(pixel_alpha(&zero_rgba, 8, 15) < 60);
        assert!(pixel_alpha(&two_rgba, 8, 15) > 180);
        assert!(pixel_alpha(&two_rgba, 11, 15) < 80);
        assert!(pixel_alpha(&seventeen_rgba, 11, 15) > 180);

        // BurningHot renders a hollow ring badge in Template alpha mask vs none on Normal.
        assert_ne!(hot_rgba, cool_rgba);
        assert_eq!(pixel_alpha(&cool_rgba, 39, 7), 0);
        assert_eq!(pixel_alpha(&hot_rgba, 39, 7), 0);
        assert!(pixel_alpha(&hot_rgba, 36, 7) > 150);
    }
}
