pub mod auth_cmd;
pub mod preflight;
pub mod setup;
mod toon;
pub mod update_cmd;

pub use pace_tui::ColorMode;
pub use preflight::{
    FailOnCondition, PREFLIGHT_TRIPPED_EXIT_CODE, PreflightTripReason, StatusPreflightPolicy,
    evaluate_status_preflight,
};
pub use toon::{encode_toon_scalar, render_spend_toon, render_toon};

use clap::ValueEnum;
use pace_core::{
    BudgetConfig, CreditBalanceEntry, DashboardSnapshot, ObservedWarning, PaceStatus, ProviderId,
    ProviderState, QuotaModel, SourceHealth, SpendSnapshot, WindowKind, format_currency_balance,
    provider_freshness_tag, snapshot_ref_now, summarize_snapshot_freshness,
};
use pace_tui::format::{
    display_width, fit_column, format_usd_budget_limit, format_usd_budget_pair, pool_suffix,
    provider_label, sanitize_terminal_label, spend_model_label,
};
use pace_tui::{
    format_duration_opt, format_token_split, format_tokens_compact, format_tokens_per_min,
    format_usd_compact,
};
use serde::Serialize;

/// Supported breakdown dimensions for `pace spend` text tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SpendGroupBy {
    /// Group by AI provider.
    Provider,
    /// Group by model identifier.
    Model,
    /// Group by local workspace/project basename.
    Project,
}

/// Supported output formats for `pace spend` (`pace usage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SpendOutputFormat {
    /// Human-readable summary and breakdown table.
    Text,
    /// Full structured `SpendSnapshot` JSON.
    Json,
    /// Token-Oriented Object Notation (`TOON`) compact structured spend snapshot.
    Toon,
}

/// Supported output formats for `pace status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Human-readable single-line Layer 0 summary.
    Text,
    /// Full structured `DashboardSnapshot` JSON.
    Json,
    /// Token-Oriented Object Notation (`TOON`) compact structured snapshot.
    Toon,
    /// Waybar custom module JSON (`text`, `tooltip`, `class`, `percentage`).
    Waybar,
    /// tmux status-right formatted string.
    Tmux,
    /// Minimal prompt segment for Starship / shell prompts.
    Starship,
}

#[derive(Debug, Serialize)]
struct WaybarPayload {
    text: String,
    tooltip: String,
    class: &'static str,
    percentage: u8,
}

const fn pace_css_class(
    pace: &PaceStatus,
    degraded_count: u8,
    has_stale_or_failing: bool,
) -> &'static str {
    match pace {
        PaceStatus::BurningHot { .. } => "burning-hot",
        PaceStatus::Exhausted => "exhausted",
        PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst => {
            if degraded_count > 0 {
                "degraded"
            } else if has_stale_or_failing {
                "stale"
            } else {
                "on-pace"
            }
        }
        PaceStatus::Unknown => {
            if degraded_count > 0 {
                "degraded"
            } else if has_stale_or_failing {
                "stale"
            } else {
                "idle"
            }
        }
    }
}

fn format_credit_balance_entry(entry: &CreditBalanceEntry) -> String {
    entry.remaining.map_or_else(
        || {
            entry.note.as_ref().map_or_else(
                || format!("{} connected", entry.currency),
                ToString::to_string,
            )
        },
        |remaining| {
            let amt = format_currency_balance(entry.currency.as_str(), remaining);
            let breakdown = match (entry.cash_balance, entry.voucher_balance) {
                (Some(cash), Some(voucher)) => format!(
                    " (cash {}, voucher {})",
                    format_currency_balance(entry.currency.as_str(), cash),
                    format_currency_balance(entry.currency.as_str(), voucher)
                ),
                _ => String::new(),
            };
            let note = entry
                .note
                .as_ref()
                .map_or_else(String::new, |n| format!(" ({n})"));
            format!("{amt} remaining{breakdown}{note}")
        },
    )
}

fn summarize_active_credit_balances(snapshot: &DashboardSnapshot) -> Option<String> {
    // Layer 0 emits a single limiting balance signal (never an account list or multi-word note).
    let (chosen, val) = pace_core::select_headline_credit_balance(&snapshot.providers)?;
    let label = provider_label(
        snapshot,
        chosen.id,
        chosen.short_code.as_str(),
        chosen.account_label.as_ref(),
    );
    Some(format!("{label} {val}"))
}

fn build_tooltip_lines(snapshot: &DashboardSnapshot) -> String {
    let ref_now = snapshot_ref_now(snapshot);
    let mut lines = Vec::new();
    for p in &snapshot.providers {
        let label = provider_label(
            snapshot,
            p.id,
            p.short_code.as_str(),
            p.account_label.as_ref(),
        );
        match &p.state {
            ProviderState::Active { windows, .. } => {
                let stale_suffix =
                    provider_freshness_tag(p, snapshot.captured_at_unix_secs, ref_now)
                        .map_or_else(String::new, |tag| format!(" [{tag}]"));
                for w in windows {
                    let pool = pool_suffix(w.pool_label.as_ref(), p.short_code.as_str());
                    let reset = format_duration_opt(pace_core::effective_resets_in_secs(
                        w.resets_in_secs,
                        w.resets_at_unix_secs,
                        ref_now,
                    ));
                    let marker = match w.pace {
                        PaceStatus::BurningHot { .. } => " !",
                        PaceStatus::Exhausted => " x",
                        PaceStatus::OnPace { .. }
                        | PaceStatus::EarlyBurst
                        | PaceStatus::Unknown => "",
                    };
                    lines.push(format!(
                        "{label} {}{pool}: {}% (resets {}){}{}",
                        w.kind.duration_label(Some(w.window_secs.as_secs())),
                        w.used.percent_rounded(),
                        reset,
                        marker,
                        stale_suffix
                    ));
                }
                if !p.credit_balances.is_empty() {
                    let formatted: Vec<String> = p
                        .credit_balances
                        .iter()
                        .map(format_credit_balance_entry)
                        .collect();
                    lines.push(format!(
                        "{label} balance: {}{stale_suffix}",
                        formatted.join(", ")
                    ));
                }
            }
            ProviderState::Degraded { reason } => {
                let text = p
                    .last_attempt
                    .as_ref()
                    .filter(|a| a.kind == pace_core::RefreshAttemptKind::DisconnectIncomplete)
                    .map_or_else(
                        || format!("! {label} degraded: {reason}"),
                        |att| {
                            let detail = att
                                .detail
                                .as_ref()
                                .map_or_else(String::new, |d| format!(": {d}"));
                            format!("! {label}: {}{detail}", att.kind.slug())
                        },
                    );
                lines.push(text);
            }
            ProviderState::Unconfigured { .. } => {
                if let Some(att) = p.last_attempt.as_ref().filter(|a| a.is_failure()) {
                    let detail = att
                        .detail
                        .as_ref()
                        .map_or_else(String::new, |d| format!(": {d}"));
                    lines.push(format!("! {label}: {}{detail}", att.kind.slug()));
                }
            }
        }
    }
    if lines.is_empty() {
        "No active AI quota providers configured".to_owned()
    } else {
        lines.join("\n")
    }
}

fn bottleneck_provider(snapshot: &DashboardSnapshot, b: &pace_core::BottleneckSummary) -> String {
    provider_label(
        snapshot,
        b.provider_id,
        b.provider_short.as_str(),
        b.account_label.as_ref(),
    )
}

fn render_text(snapshot: &DashboardSnapshot) -> String {
    let fresh = summarize_snapshot_freshness(snapshot);
    snapshot.bottleneck.as_ref().map_or_else(
        || {
            if snapshot.degraded_count > 0 {
                let extra_label = if fresh.has_non_stale_failure {
                    "attention"
                } else {
                    "stale"
                };
                let extra_note = if fresh.attention_count > 0 {
                    format!(" (+{} {extra_label})", fresh.attention_count)
                } else {
                    String::new()
                };
                format!("pace: ! {} degraded{extra_note}", snapshot.degraded_count)
            } else if fresh.attention_count > 0 {
                let label = if fresh.has_non_stale_failure {
                    "needs attention"
                } else {
                    "stale"
                };
                format!("pace: ! {} {label}", fresh.attention_count)
            } else if let Some(bal_summary) = summarize_active_credit_balances(snapshot) {
                bal_summary
            } else {
                format!(
                    "pace: idle ({}/{} active)",
                    snapshot.active_count, snapshot.total_providers
                )
            }
        },
        |b| {
            let reset = format_duration_opt(pace_core::effective_resets_in_secs(
                b.resets_in_secs,
                b.resets_at_unix_secs,
                snapshot_ref_now(snapshot),
            ));
            let flag = match b.pace {
                PaceStatus::BurningHot { .. } => " [HOT]",
                PaceStatus::Exhausted => " [EXHAUSTED]",
                PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst => "",
                PaceStatus::Unknown => " [?]",
            };
            let tag_note = fresh
                .bottleneck_tag
                .map_or_else(String::new, |tag| format!(" [{}]", tag.to_uppercase()));
            let degraded_note = if snapshot.degraded_count > 0 {
                format!(" (+{} degraded)", snapshot.degraded_count)
            } else {
                String::new()
            };
            let bottleneck_idx = pace_core::find_bottleneck_provider_idx(&snapshot.providers, b);
            let other_has_non_stale = snapshot.providers.iter().enumerate().any(|(idx, p)| {
                !matches!(p.state, ProviderState::Degraded { .. })
                    && Some(idx) != bottleneck_idx
                    && p.last_attempt.as_ref().is_some_and(|a| {
                        a.is_failure() && a.kind != pace_core::RefreshAttemptKind::Stale
                    })
            });
            let other_label = if other_has_non_stale {
                "attention"
            } else {
                "stale"
            };
            let stale_note = if fresh.other_attention_count > 0 {
                format!(" (+{} {other_label})", fresh.other_attention_count)
            } else {
                String::new()
            };
            let provider = bottleneck_provider(snapshot, b);
            let pool = pool_suffix(b.pool_label.as_ref(), b.provider_short.as_str());
            let duration = b.window_kind.duration_label(b.window_secs);
            format!(
                "{provider}{pool} {duration} {}% · resets {}{}{}{}{}",
                b.used_percent, reset, flag, tag_note, degraded_note, stale_note
            )
        },
    )
}

/// Escapes Pango/XML markup metacharacters for Waybar JSON `text` and `tooltip` fields.
/// Waybar parses both fields as Pango markup by default (without `escape: true`).
fn escape_pango_markup(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_waybar(snapshot: &DashboardSnapshot) -> Result<String, serde_json::Error> {
    let fresh = summarize_snapshot_freshness(snapshot);
    let payload = snapshot.bottleneck.as_ref().map_or_else(
        || {
            let (text, class) = if snapshot.degraded_count > 0 {
                let stale_note = if fresh.attention_count > 0 {
                    format!(" +{}~", fresh.attention_count)
                } else {
                    String::new()
                };
                (
                    format!("! {} degraded{stale_note}", snapshot.degraded_count),
                    "degraded",
                )
            } else if fresh.attention_count > 0 {
                let label = if fresh.has_non_stale_failure {
                    "attn"
                } else {
                    "stale"
                };
                (format!("! {} {label}", fresh.attention_count), "stale")
            } else if let Some(bal_summary) = summarize_active_credit_balances(snapshot) {
                (bal_summary, "balance")
            } else {
                ("AI idle".to_owned(), "idle")
            };
            WaybarPayload {
                text: escape_pango_markup(&text),
                tooltip: escape_pango_markup(&build_tooltip_lines(snapshot)),
                class,
                percentage: 0,
            }
        },
        |b| {
            let reset = format_duration_opt(pace_core::effective_resets_in_secs(
                b.resets_in_secs,
                b.resets_at_unix_secs,
                snapshot_ref_now(snapshot),
            ));
            let marker = match b.pace {
                PaceStatus::BurningHot { .. } => " !",
                PaceStatus::Exhausted => " x",
                PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst => "",
                PaceStatus::Unknown => " ?",
            };
            let stale_marker = if fresh.bottleneck_tag.is_some() {
                " ~"
            } else {
                ""
            };
            let degraded = if snapshot.degraded_count > 0 {
                format!(" +{}!", snapshot.degraded_count)
            } else {
                String::new()
            };
            let stale_other = if fresh.other_attention_count > 0 {
                format!(" +{}~", fresh.other_attention_count)
            } else {
                String::new()
            };
            WaybarPayload {
                text: escape_pango_markup(&format!(
                    "{} {}% · {}{}{}{}{}",
                    bottleneck_provider(snapshot, b),
                    b.used_percent,
                    reset,
                    marker,
                    stale_marker,
                    degraded,
                    stale_other
                )),
                tooltip: escape_pango_markup(&build_tooltip_lines(snapshot)),
                class: pace_css_class(
                    &b.pace,
                    snapshot.degraded_count,
                    fresh.attention_count > 0 || fresh.bottleneck_tag.is_some(),
                ),
                percentage: b.used_percent,
            }
        },
    );
    serde_json::to_string(&payload)
}

fn render_tmux(snapshot: &DashboardSnapshot, color_mode: ColorMode) -> String {
    let fresh = summarize_snapshot_freshness(snapshot);
    let (style_tag, body) = snapshot.bottleneck.as_ref().map_or_else(
        || {
            if snapshot.degraded_count > 0 {
                let stale_note = if fresh.attention_count > 0 {
                    format!(" +{}~", fresh.attention_count)
                } else {
                    String::new()
                };
                (
                    "#[fg=colour214,bold]",
                    format!("! {} degraded{stale_note}", snapshot.degraded_count),
                )
            } else if fresh.attention_count > 0 {
                let label = if fresh.has_non_stale_failure {
                    "attn"
                } else {
                    "stale"
                };
                (
                    "#[fg=colour214,bold]",
                    format!("! {} {label}", fresh.attention_count),
                )
            } else if let Some(bal_summary) = summarize_active_credit_balances(snapshot) {
                ("#[fg=colour249]", bal_summary)
            } else {
                ("#[fg=colour244]", "AI idle".to_owned())
            }
        },
        |b| {
            let reset = format_duration_opt(pace_core::effective_resets_in_secs(
                b.resets_in_secs,
                b.resets_at_unix_secs,
                snapshot_ref_now(snapshot),
            ));
            let stale_marker = if fresh.bottleneck_tag.is_some() {
                " ~"
            } else {
                ""
            };
            let degraded = if snapshot.degraded_count > 0 {
                format!(" +{}!", snapshot.degraded_count)
            } else {
                String::new()
            };
            let stale_other = if fresh.other_attention_count > 0 {
                format!(" +{}~", fresh.other_attention_count)
            } else {
                String::new()
            };
            let has_warn = snapshot.degraded_count > 0
                || fresh.attention_count > 0
                || fresh.bottleneck_tag.is_some();
            let normal_style = if has_warn {
                "#[fg=colour214,bold]"
            } else {
                "#[fg=colour249]"
            };
            let provider = bottleneck_provider(snapshot, b);
            match b.pace {
                PaceStatus::BurningHot { .. } => (
                    "#[fg=colour214,bold]",
                    format!(
                        "{} {}% · {} !{stale_marker}{degraded}{stale_other}",
                        provider, b.used_percent, reset
                    ),
                ),
                PaceStatus::Exhausted => (
                    "#[fg=colour196,bold]",
                    format!(
                        "{} {}% · {} x{stale_marker}{degraded}{stale_other}",
                        provider, b.used_percent, reset
                    ),
                ),
                PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst => (
                    normal_style,
                    format!(
                        "{} {}% · {reset}{stale_marker}{degraded}{stale_other}",
                        provider, b.used_percent
                    ),
                ),
                PaceStatus::Unknown => (
                    normal_style,
                    format!(
                        "{} {}% · {reset} ?{stale_marker}{degraded}{stale_other}",
                        provider, b.used_percent
                    ),
                ),
            }
        },
    );

    if color_mode.is_no_color() {
        body
    } else {
        format!("{style_tag}{body}#[default]")
    }
}

fn render_starship(snapshot: &DashboardSnapshot) -> String {
    let fresh = summarize_snapshot_freshness(snapshot);
    snapshot.bottleneck.as_ref().map_or_else(
        || {
            if snapshot.degraded_count > 0 {
                let stale_note = if fresh.attention_count > 0 {
                    format!("+{}~", fresh.attention_count)
                } else {
                    String::new()
                };
                format!("ai:!{}{stale_note}", snapshot.degraded_count)
            } else if fresh.attention_count > 0 {
                format!("ai:~{}", fresh.attention_count)
            } else if let Some(bal_summary) = summarize_active_credit_balances(snapshot) {
                bal_summary
            } else {
                "ai:idle".to_owned()
            }
        },
        |b| {
            let reset = format_duration_opt(pace_core::effective_resets_in_secs(
                b.resets_in_secs,
                b.resets_at_unix_secs,
                snapshot_ref_now(snapshot),
            ));
            let badge = match b.pace {
                PaceStatus::BurningHot { .. } => "!",
                PaceStatus::Exhausted => " x",
                PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst => "",
                PaceStatus::Unknown => "?",
            };
            let stale_marker = if fresh.bottleneck_tag.is_some() {
                "~"
            } else {
                ""
            };
            let degraded = if snapshot.degraded_count > 0 {
                format!("+{}!", snapshot.degraded_count)
            } else {
                String::new()
            };
            let stale_other = if fresh.other_attention_count > 0 {
                format!("+{}~", fresh.other_attention_count)
            } else {
                String::new()
            };
            format!(
                "{} {}% {reset}{badge}{stale_marker}{degraded}{stale_other}",
                bottleneck_provider(snapshot, b),
                b.used_percent
            )
        },
    )
}

/// Renders a [`DashboardSnapshot`] for Layer 0 ambient surfaces (`waybar`, `tmux`, `starship`, `text`, `json`, `toon`).
///
/// Honors `NO_COLOR` automatically via [`ColorMode::from_env`], matching
/// [`pace_tui::run_tui_with_spend`]. Call [`render_status_with_color`] to pass an explicit
/// [`ColorMode`].
///
/// # Errors
///
/// Returns [`serde_json::Error`] if JSON serialization fails.
pub fn render_status(
    snapshot: &DashboardSnapshot,
    format: OutputFormat,
) -> Result<String, serde_json::Error> {
    render_status_with_color(snapshot, format, ColorMode::from_env())
}

/// Renders a [`DashboardSnapshot`] for Layer 0 ambient surfaces honoring [`ColorMode`].
///
/// When `color_mode` is [`ColorMode::NoColor`], `tmux` omits `#[fg=...]` / `#[default]` color
/// directives while retaining all text and warning markers. Structured formats (`json`, `toon`,
/// `waybar`) and plain-text formats (`text`, `starship`) remain unchanged and color-free.
///
/// # Errors
///
/// Returns [`serde_json::Error`] if JSON serialization fails.
pub fn render_status_with_color(
    snapshot: &DashboardSnapshot,
    format: OutputFormat,
    color_mode: ColorMode,
) -> Result<String, serde_json::Error> {
    match format {
        OutputFormat::Json => serde_json::to_string_pretty(snapshot),
        OutputFormat::Toon => Ok(toon::render_toon(snapshot)),
        OutputFormat::Text => Ok(render_text(snapshot)),
        OutputFormat::Waybar => render_waybar(snapshot),
        OutputFormat::Tmux => Ok(render_tmux(snapshot, color_mode)),
        OutputFormat::Starship => Ok(render_starship(snapshot)),
    }
}

pub(crate) const fn quota_model_slug(model: QuotaModel) -> &'static str {
    match model {
        QuotaModel::SubscriptionWindow => "subscription_window",
        QuotaModel::CreditBalance => "credit_balance",
        QuotaModel::LocalSessionOnly => "local_session_only",
    }
}

fn format_inspect_timing(
    warning: &ObservedWarning,
    evaluated_at: u64,
    basis: &str,
    now_unix_secs: u64,
) -> String {
    let reset = format_duration_opt(pace_core::effective_resets_in_secs(
        warning.window.resets_in_secs,
        warning.window.resets_at_unix_secs,
        evaluated_at,
    ));
    let reset_anchor = warning.window.resets_at_unix_secs.or_else(|| {
        warning
            .window
            .resets_in_secs
            .map(|r| evaluated_at.saturating_add(r))
    });
    let verdict = match warning.window.pace {
        PaceStatus::OnPace { headroom } => pace_core::format_on_pace_verdict(headroom),
        PaceStatus::EarlyBurst => "early burst".to_owned(),
        PaceStatus::BurningHot {
            projected_exhaustion_secs: Some(eta),
            ..
        } => format!("out in ~{}", format_duration_opt(Some(eta))),
        PaceStatus::BurningHot {
            projected_exhaustion_secs: None,
            ..
        } => "burst at reset".to_owned(),
        PaceStatus::Exhausted => "exhausted".to_owned(),
        PaceStatus::Unknown => {
            if warning.window.used.to_ppm() == 0 {
                "idle".to_owned()
            } else if reset_anchor.is_some() {
                "pace unknown".to_owned()
            } else {
                "reset unknown".to_owned()
            }
        }
    };
    match reset_anchor {
        Some(reset_at) if now_unix_secs >= reset_at => {
            let elapsed_since_reset = now_unix_secs.saturating_sub(reset_at);
            format!(
                "reset {} ago ({basis}: resets {reset} · {verdict})",
                format_duration_opt(Some(elapsed_since_reset))
            )
        }
        Some(reset_at) if now_unix_secs > evaluated_at => {
            let remaining = reset_at.saturating_sub(now_unix_secs);
            format!(
                "resets {} ({basis}: {verdict})",
                format_duration_opt(Some(remaining))
            )
        }
        _ => format!("resets {reset} · {verdict}"),
    }
}

fn append_inspect_optional_lines(
    lines: &mut Vec<String>,
    warning: &ObservedWarning,
    evaluated_at: u64,
) {
    if let Some(safe) = pace_core::format_sustainable_burn_rate(&warning.window, evaluated_at) {
        lines.push(format!("  Safe pace: {safe}"));
    }
    if let Some(att) = &warning.last_attempt
        && att.is_failure()
    {
        let detail = att
            .detail
            .as_ref()
            .map_or_else(String::new, |d| format!(" — {d}"));
        lines.push(format!("  Attempt:  {}{detail}", att.kind.slug()));
    }
    if let Some(attr) = &warning.top_attribution {
        let cache = attr.cache_hit_ratio.map_or_else(String::new, |r| {
            format!(" · {}% cache", r.percent_rounded())
        });
        lines.push(format!(
            "  Activity: {} · {}{cache}",
            attr.top_project, attr.top_model
        ));
    }
    if !warning.degraded_providers.is_empty() {
        lines.push(format!(
            "  Degraded: {}",
            warning
                .degraded_providers
                .iter()
                .map(pace_core::NonEmptyLabel::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
}

/// Renders a secret-free retained or current [`ObservedWarning`] for `pace inspect`.
///
/// # Errors
///
/// Returns [`serde_json::Error`] if JSON serialization fails.
pub fn render_inspect(
    warning: &ObservedWarning,
    now_unix_secs: u64,
    json: bool,
) -> Result<String, serde_json::Error> {
    if json {
        return serde_json::to_string_pretty(warning);
    }
    let account = warning
        .account_label
        .as_ref()
        .map_or("unknown", pace_core::NonEmptyLabel::as_str);
    let pool = warning
        .window
        .pool_label
        .as_ref()
        .map_or_else(String::new, |p| format!("·{p}"));
    let observed_at = warning
        .window
        .observed_at_unix_secs
        .unwrap_or(warning.captured_at_unix_secs);
    let evaluated_at = warning
        .evaluated_at_unix_secs
        .unwrap_or(warning.captured_at_unix_secs);
    let has_distinct_eval = warning
        .evaluated_at_unix_secs
        .is_some_and(|ts| ts != warning.captured_at_unix_secs);
    let window_timing = format_inspect_timing(
        warning,
        evaluated_at,
        if has_distinct_eval {
            "at evaluation"
        } else {
            "at capture"
        },
        now_unix_secs,
    );
    let age_secs = now_unix_secs.saturating_sub(observed_at);
    let stale_note = if warning.source_health == SourceHealth::SnapshotCache
        || age_secs >= pace_core::STALE_OBSERVATION_SECS
    {
        " [stale]"
    } else {
        ""
    };
    let eval_note = if has_distinct_eval {
        format!(", evaluated {evaluated_at}")
    } else {
        String::new()
    };
    let provider = if warning
        .plan_label
        .as_str()
        .eq_ignore_ascii_case(warning.display_name.as_str())
    {
        String::new()
    } else {
        format!(" ({})", warning.display_name)
    };
    let budget_note = warning
        .window
        .cost_usd
        .zip(warning.window.budget_usd)
        .map_or_else(String::new, |(s, b)| {
            format!(" · {}", format_usd_budget_pair(s, b))
        });
    let mut lines = vec![
        format!(
            "{} — {}{provider}",
            warning.observation_id, warning.plan_label
        ),
        format!("  Account:  {account}"),
        format!(
            "  Window:   {}{} · {}% used{budget_note} · {window_timing}",
            warning
                .window
                .kind
                .duration_label(Some(warning.window.window_secs.as_secs())),
            pool,
            warning.window.used.percent_rounded()
        ),
        format!(
            "  Source:   {}{stale_note} (observed {observed_at}, {} ago{eval_note})",
            warning.source_health.kebab_slug(),
            format_duration_opt(Some(age_secs))
        ),
    ];
    append_inspect_optional_lines(&mut lines, warning, evaluated_at);
    Ok(lines.join("\n"))
}

fn format_doctor_active_detail(
    plan_label: &str,
    windows: &[pace_core::QuotaWindow],
    credit_balances: &[CreditBalanceEntry],
    captured_at: u64,
    ref_now: u64,
    reset_tokens: Option<&pace_core::ResetTokensSummary>,
) -> String {
    let obs_ts = pace_core::windows_and_balances_min_observed_ts(windows, credit_balances)
        .unwrap_or(captured_at);
    let age_secs = ref_now.saturating_sub(obs_ts);
    let age_note = if age_secs >= 15 {
        format!(", observed {} ago", format_duration_opt(Some(age_secs)))
    } else {
        String::new()
    };
    let reset_note = reset_tokens
        .filter(|rt| rt.is_active_at(ref_now))
        .map_or_else(String::new, |rt| {
            let noun = if rt.available_count == 1 {
                "reset"
            } else {
                "resets"
            };
            let state = if rt.usable_now { "available" } else { "banked" };
            format!(", {} {noun} {state}", rt.available_count)
        });
    let noun = if windows.len() == 1 {
        "window"
    } else {
        "windows"
    };
    let bal_note = if credit_balances.is_empty() {
        String::new()
    } else {
        let joined: Vec<String> = credit_balances
            .iter()
            .map(format_credit_balance_entry)
            .collect();
        format!(", {}", joined.join(", "))
    };
    if windows.is_empty() && !credit_balances.is_empty() {
        return format!("{plan_label} ({}{age_note}{reset_note})", &bal_note[2..]);
    }
    format!(
        "{plan_label} ({} {noun}{bal_note}{age_note}{reset_note})",
        windows.len()
    )
}

/// Renders diagnostic status for every Tier-1 provider (`pace doctor`).
#[must_use]
pub fn render_doctor(snapshot: &DashboardSnapshot) -> String {
    let mut lines = vec![format!(
        "pace doctor — schema v{} ({}/{} active, {} degraded)",
        snapshot.schema_version,
        snapshot.active_count,
        snapshot.total_providers,
        snapshot.degraded_count
    )];
    let ref_now = snapshot
        .evaluated_at_unix_secs
        .unwrap_or(snapshot.captured_at_unix_secs);

    let slugs: Vec<_> = snapshot
        .providers
        .iter()
        .map(|p| provider_label(snapshot, p.id, p.id.cli_slug(), p.account_label.as_ref()))
        .collect();
    let slug_width = slugs
        .iter()
        .map(|slug| display_width(slug))
        .max()
        .unwrap_or_default()
        .max(14);
    for (p, slug) in snapshot.providers.iter().zip(slugs) {
        let health = p.source_health.kebab_slug();
        let path = p.detected_path.as_deref().unwrap_or("-");
        let disconnect_detail = p
            .last_attempt
            .as_ref()
            .filter(|a| a.kind == pace_core::RefreshAttemptKind::DisconnectIncomplete)
            .map(|att| {
                att.detail
                    .as_ref()
                    .map_or_else(|| att.kind.slug().to_owned(), ToString::to_string)
            });
        let detail = match &p.state {
            ProviderState::Active {
                plan_label,
                windows,
                ..
            } => format_doctor_active_detail(
                plan_label.as_str(),
                windows,
                &p.credit_balances,
                snapshot.captured_at_unix_secs,
                ref_now,
                p.reset_tokens.as_ref(),
            ),
            ProviderState::Unconfigured { hint } => {
                disconnect_detail.unwrap_or_else(|| hint.to_string())
            }
            ProviderState::Degraded { reason } => {
                disconnect_detail.unwrap_or_else(|| reason.to_string())
            }
        };
        let attempt_note = p
            .last_attempt
            .as_ref()
            .filter(|att| att.is_failure())
            .map_or_else(String::new, |att| {
                let msg = att
                    .detail
                    .as_ref()
                    .filter(|d| d.as_str() != detail)
                    .map_or_else(String::new, |d| format!(" ({d})"));
                format!(" attempt={}{msg}", att.kind.slug())
            });
        let model_note = p.quota_model.map_or_else(String::new, |model| {
            format!(" model={}", quota_model_slug(model))
        });
        let slug = fit_column(&slug, slug_width);
        lines.push(format!(
            "  {slug} [{health:<17}] path={path} — {detail}{model_note}{attempt_note}"
        ));
    }

    lines.join("\n")
}

fn format_provider_slugs_help(
    ids: impl IntoIterator<Item = ProviderId>,
    include_custom: bool,
) -> String {
    let mut parts: Vec<String> = ids
        .into_iter()
        .map(|id| {
            let desc = id.descriptor();
            let extras: Vec<&str> = desc
                .aliases
                .iter()
                .copied()
                .filter(|alias| *alias != desc.cli_slug)
                .collect();
            if extras.is_empty() {
                desc.cli_slug.into_owned()
            } else {
                format!("{} ({})", desc.cli_slug, extras.join(", "))
            }
        })
        .collect();
    if include_custom {
        parts.push("custom:<slug>".to_owned());
    }
    parts.join(", ")
}

/// Lists all valid provider CLI slugs, neutral aliases, and `custom:<slug>` syntax.
#[must_use]
pub fn valid_provider_slugs_help() -> String {
    format_provider_slugs_help(ProviderId::BUILTIN, true)
}

/// Lists provider slugs that currently support local spend budgets (`budget set`).
#[must_use]
pub fn supported_budget_provider_slugs_help() -> String {
    format_provider_slugs_help(
        ProviderId::BUILTIN
            .into_iter()
            .filter(|id| id.capabilities().supports_local_budget),
        false,
    )
}

/// Renders configured local spend budgets as JSON or a trimmed human table.
///
/// # Errors
///
/// Returns [`serde_json::Error`] if JSON serialization fails.
pub fn render_budget_list(config: &BudgetConfig, json: bool) -> Result<String, serde_json::Error> {
    if json {
        return serde_json::to_string_pretty(config);
    }
    if config.rules.is_empty() {
        return Ok(
            "No local spend budgets configured. Set one with `pace budget set <provider> <amount>/<day|month>`."
                .to_owned(),
        );
    }
    let rows: Vec<(&str, &str, &str, String)> = config
        .rules
        .iter()
        .map(|r| {
            (
                r.provider_id.cli_slug(),
                r.account_label
                    .as_ref()
                    .map_or("(all)", pace_core::NonEmptyLabel::as_str),
                r.period.slug(),
                format_usd_budget_limit(r.limit_usd),
            )
        })
        .collect();
    let p_w = rows
        .iter()
        .map(|(p, _, _, _)| display_width(p))
        .max()
        .unwrap_or(0)
        .max("PROVIDER".len());
    let a_w = rows
        .iter()
        .map(|(_, a, _, _)| display_width(a))
        .max()
        .unwrap_or(0)
        .max("ACCOUNT".len());
    let per_w = rows
        .iter()
        .map(|(_, _, per, _)| display_width(per))
        .max()
        .unwrap_or(0)
        .max("PERIOD".len());
    let mut lines = vec![format!(
        "{}  {}  {}  LIMIT",
        fit_column("PROVIDER", p_w),
        fit_column("ACCOUNT", a_w),
        fit_column("PERIOD", per_w),
    )];
    for (prov, acct, period, limit) in rows {
        lines.push(format!(
            "{}  {}  {}  {limit}",
            fit_column(prov, p_w),
            fit_column(acct, a_w),
            fit_column(period, per_w),
        ));
    }
    Ok(lines.join("\n"))
}

/// Renders configured custom plugins from `providers.toml` as JSON or a human table.
///
/// # Errors
///
/// Returns [`serde_json::Error`] if JSON serialization fails.
pub fn render_providers_list(
    report: &pace_providers::CustomProvidersListReport,
    json: bool,
) -> Result<String, serde_json::Error> {
    if json {
        return serde_json::to_string_pretty(report);
    }
    if report.providers.is_empty() {
        return Ok(format!(
            "No custom providers configured in {}.",
            report.config_path
        ));
    }
    let sanitized_rows: Vec<_> = report
        .providers
        .iter()
        .map(|r| {
            (
                r,
                sanitize_terminal_label(&r.id),
                sanitize_terminal_label(&r.display_name),
                sanitize_terminal_label(&r.command_program),
            )
        })
        .collect();
    let id_w = sanitized_rows
        .iter()
        .map(|(_, id, _, _)| display_width(id))
        .max()
        .unwrap_or(0)
        .max("ID".len());
    let name_w = sanitized_rows
        .iter()
        .map(|(_, _, name, _)| display_width(name))
        .max()
        .unwrap_or(0)
        .max("DISPLAY NAME".len());
    let prog_w = sanitized_rows
        .iter()
        .map(|(_, _, _, prog)| display_width(prog))
        .max()
        .unwrap_or(0)
        .max("COMMAND".len());
    let mut lines = vec![format!(
        "{}  {}  ENABLED  {}  TIMEOUT  STATUS",
        fit_column("ID", id_w),
        fit_column("DISPLAY NAME", name_w),
        fit_column("COMMAND", prog_w),
    )];
    for (row, id, name, prog) in sanitized_rows {
        let enabled = if row.enabled { "yes" } else { "no" };
        lines.push(format!(
            "{}  {}  {enabled:<7}  {}  {:>5}ms  {}",
            fit_column(&id, id_w),
            fit_column(&name, name_w),
            fit_column(&prog, prog_w),
            row.timeout_ms,
            row.status,
        ));
    }
    Ok(lines.join("\n"))
}

pub(crate) const fn source_health_slug(health: SourceHealth) -> &'static str {
    match health {
        SourceHealth::LiveLocal => "live_local",
        SourceHealth::LiveApi => "live_api",
        SourceHealth::WebSession => "web_session",
        SourceHealth::BrowserExtension => "browser_extension",
        SourceHealth::SnapshotCache => "snapshot_cache",
        SourceHealth::DetectedNoApi => "detected_no_api",
        SourceHealth::Missing => "missing",
        SourceHealth::ParseError => "parse_error",
    }
}

pub(crate) const fn window_kind_slug(kind: WindowKind) -> &'static str {
    match kind {
        WindowKind::Rolling5h => "rolling_5h",
        WindowKind::Weekly7d => "weekly_7d",
        WindowKind::Monthly => "monthly",
        WindowKind::DailyApi => "daily_api",
        WindowKind::Balance => "balance",
    }
}

pub(crate) const fn pace_slug(pace: PaceStatus) -> &'static str {
    match pace {
        PaceStatus::OnPace { .. } => "on_pace",
        PaceStatus::EarlyBurst => "early_burst",
        PaceStatus::BurningHot { .. } => "burning_hot",
        PaceStatus::Exhausted => "exhausted",
        PaceStatus::Unknown => "unknown",
    }
}

fn format_test_window_line(win: &pace_core::QuotaWindow) -> String {
    let fallback = window_kind_slug(win.kind);
    let label = win
        .pool_label
        .as_ref()
        .map_or(fallback, pace_core::NonEmptyLabel::as_str);
    let pct = win.used.percent_rounded();
    let pace = pace_slug(win.pace);
    format!("  - {label}: {pct}% ({pace})")
}

/// Renders a single custom provider test probe result as JSON or concise text.
///
/// # Errors
///
/// Returns [`serde_json::Error`] if JSON serialization fails.
pub fn render_provider_test_result(
    snapshot: &pace_core::ProviderSnapshot,
    json: bool,
) -> Result<String, serde_json::Error> {
    if json {
        return serde_json::to_string_pretty(snapshot);
    }
    let health = source_health_slug(snapshot.source_health);
    let mut lines = vec![format!(
        "{} ({}) [{health}]",
        snapshot.id.wire_id(),
        snapshot.display_name
    )];
    match &snapshot.state {
        ProviderState::Active {
            plan_label,
            windows,
            ..
        } => {
            lines.push(format!("  status: active ({plan_label})"));
            for win in windows {
                lines.push(format_test_window_line(win));
            }
        }
        ProviderState::Unconfigured { hint } => {
            lines.push(format!("  status: detected_no_api ({hint})"));
        }
        ProviderState::Degraded { reason } => {
            lines.push(format!("  status: degraded ({reason})"));
        }
    }
    Ok(lines.join("\n"))
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "small terminal proportion bar width (<= 32) scaled by clamped unit fraction"
)]
fn spend_bar(fraction: f64, width: usize) -> String {
    let clamped = fraction.clamp(0.0, 1.0);
    let filled = (clamped * width as f64).round().min(width as f64) as usize;
    let filled = if clamped > 0.0 && filled == 0 {
        1
    } else {
        filled
    };
    format!(
        "{}{}",
        "█".repeat(filled),
        "░".repeat(width.saturating_sub(filled))
    )
}

#[allow(
    clippy::cast_precision_loss,
    reason = "proportional terminal scaling uses relative token counts"
)]
const fn tokens_f64(tokens: u64) -> f64 {
    tokens as f64
}

fn format_est_usd_cli(cost_usd: f64, total_tokens: u64, has_unpriced: bool) -> String {
    if !has_unpriced {
        return format!("est. {}", format_usd_compact(cost_usd));
    }
    if cost_usd <= 0.0 && total_tokens > 0 {
        return "unpriced".to_owned();
    }
    if cost_usd > 0.0 {
        return format!("est. {}+", format_usd_compact(cost_usd));
    }
    format!("est. {}", format_usd_compact(0.0))
}

fn daily_spark_line(snapshot: &SpendSnapshot) -> String {
    const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let vals: Vec<f64> = snapshot
        .daily
        .iter()
        .map(|d| tokens_f64(d.total_tokens))
        .collect();
    let max_val = vals.iter().copied().fold(0.0_f64, f64::max);
    let bars: String = vals
        .iter()
        .map(|&v| {
            if max_val <= 0.0 || v <= 0.0 {
                '·'
            } else {
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "clamped normalized index in 0..=7 for 8-level Unicode block"
                )]
                let idx = ((v / max_val).clamp(0.0, 1.0) * 7.0).round() as usize;
                BLOCKS[idx.min(7)]
            }
        })
        .collect();
    let first = snapshot.daily.first().map_or("", |d| d.date.as_str());
    let last = snapshot.daily.last().map_or("", |d| d.date.as_str());
    let peak = snapshot
        .daily
        .iter()
        .max_by(|a, b| {
            a.total_tokens
                .cmp(&b.total_tokens)
                .then_with(|| a.cost_usd.total_cmp(&b.cost_usd))
        })
        .filter(|d| d.total_tokens > 0 || d.cost_usd > 0.0)
        .map_or_else(String::new, |d| {
            let est = format_est_usd_cli(d.cost_usd, d.total_tokens, d.has_unpriced);
            format!(
                "  (peak {} tok / {est} on {})",
                format_tokens_compact(d.total_tokens),
                d.date
            )
        });
    format!("  daily  {bars}   {first} .. {last}{peak}")
}

fn push_spend_table(lines: &mut Vec<String>, snapshot: &SpendSnapshot, by: SpendGroupBy) {
    match by {
        SpendGroupBy::Provider => {
            lines.push("By provider:".to_owned());
            let max_v = snapshot
                .by_provider
                .iter()
                .map(|p| tokens_f64(p.period_tokens))
                .fold(0.0_f64, f64::max);
            for p in &snapshot.by_provider {
                let ratio = if max_v > 0.0 {
                    tokens_f64(p.period_tokens) / max_v
                } else {
                    0.0
                };
                let est = format_est_usd_cli(p.period_cost_usd, p.period_tokens, p.has_unpriced);
                let cache = p
                    .cache_hit_ratio
                    .map_or_else(String::new, |r| format!("  {}% cache", r.percent_rounded()));
                let partial = if p.has_partial_coverage {
                    "  [partial]"
                } else {
                    ""
                };
                lines.push(format!(
                    "  {:<14} {}  {:>7} tok  {:>13}{cache}{partial}",
                    p.display_name.as_str(),
                    spend_bar(ratio, 18),
                    format_tokens_compact(p.period_tokens),
                    est,
                ));
            }
        }
        SpendGroupBy::Model => {
            lines.push("By model:".to_owned());
            let max_v = snapshot
                .by_model
                .iter()
                .map(|m| tokens_f64(m.total_tokens))
                .fold(0.0_f64, f64::max);
            for m in &snapshot.by_model {
                let ratio = if max_v > 0.0 {
                    tokens_f64(m.total_tokens) / max_v
                } else {
                    0.0
                };
                let est =
                    format_est_usd_cli(m.cost_usd, m.total_tokens, m.has_unpriced || !m.priced);
                let marker = if est == "unpriced" {
                    ""
                } else if !m.priced {
                    "  [unpriced]"
                } else if m.has_unpriced {
                    "  [partial]"
                } else {
                    ""
                };
                let labeled = spend_model_label(m.model.as_str(), m.provider_id, 32);
                lines.push(format!(
                    "  {} {}  {:>7} tok  {:>13}{marker}",
                    fit_column(&labeled, 32),
                    spend_bar(ratio, 14),
                    format_tokens_compact(m.total_tokens),
                    est,
                ));
            }
        }
        SpendGroupBy::Project => {
            lines.push("By project:".to_owned());
            let max_v = snapshot
                .by_project
                .iter()
                .map(|p| tokens_f64(p.total_tokens))
                .fold(0.0_f64, f64::max);
            for p in &snapshot.by_project {
                let ratio = if max_v > 0.0 {
                    tokens_f64(p.total_tokens) / max_v
                } else {
                    0.0
                };
                let est = format_est_usd_cli(p.cost_usd, p.total_tokens, p.has_unpriced);
                let project = sanitize_terminal_label(p.project.as_str());
                lines.push(format!(
                    "  {} {}  {:>7} tok  {:>13}",
                    fit_column(&project, 24),
                    spend_bar(ratio, 16),
                    format_tokens_compact(p.total_tokens),
                    est,
                ));
            }
        }
    }
}

fn render_spend_text(snapshot: &SpendSnapshot, by: SpendGroupBy) -> String {
    let partial_tag = if snapshot.has_partial_coverage {
        " [partial coverage]"
    } else {
        ""
    };
    let mut lines = vec![format!(
        "pace spend — last {}d (tokens + API-equivalent estimate){partial_tag}",
        snapshot.window_days
    )];

    if snapshot.today.total_tokens == 0
        && snapshot.today.cost_usd <= 0.0
        && snapshot.last_7d.total_tokens == 0
        && snapshot.last_7d.cost_usd <= 0.0
        && snapshot.period.total_tokens == 0
        && snapshot.period.cost_usd <= 0.0
        && snapshot.by_provider.is_empty()
    {
        lines.push("  No local token usage logs found in this window.".to_owned());
        lines.push(format!("  {}", snapshot.pricing_note));
        return lines.join("\n");
    }

    let today_has_unpriced = snapshot
        .daily
        .iter()
        .find(|d| d.date == snapshot.today_date)
        .is_some_and(|d| d.has_unpriced);
    let period_has_unpriced = snapshot.daily.iter().any(|d| d.has_unpriced)
        || snapshot.by_provider.iter().any(|p| p.has_unpriced);
    let week_has_unpriced = snapshot.daily.iter().rev().take(7).any(|d| d.has_unpriced)
        || (snapshot.window_days < 7 && snapshot.has_unpriced_models);
    let mut kpis = vec![format!(
        "Today  {} tok ({})",
        format_tokens_compact(snapshot.today.total_tokens),
        format_est_usd_cli(
            snapshot.today.cost_usd,
            snapshot.today.total_tokens,
            today_has_unpriced,
        ),
    )];
    if snapshot.window_days != 7 {
        kpis.push(format!(
            "7d  {} ({})",
            format_tokens_compact(snapshot.last_7d.total_tokens),
            format_est_usd_cli(
                snapshot.last_7d.cost_usd,
                snapshot.last_7d.total_tokens,
                week_has_unpriced,
            ),
        ));
    }
    if snapshot.window_days != 1 {
        kpis.push(format!(
            "{}d  {} ({})",
            snapshot.window_days,
            format_tokens_compact(snapshot.period.total_tokens),
            format_est_usd_cli(
                snapshot.period.cost_usd,
                snapshot.period.total_tokens,
                period_has_unpriced,
            ),
        ));
    }
    if let Some(ratio) = snapshot.period.cache_hit_ratio {
        kpis.push(format!("Cache hit  {}%", ratio.percent_rounded()));
    }
    if let Some(rate) = snapshot.recent_tokens_per_min.filter(|&r| r > 0) {
        kpis.push(format_tokens_per_min(rate));
    }
    lines.push(format!("  {}", kpis.join("   ")));

    if !snapshot.period.tokens.is_empty() {
        lines.push(format!(
            "  tokens {}",
            format_token_split(snapshot.period.tokens)
        ));
    }
    lines.push(daily_spark_line(snapshot));
    lines.push(String::new());
    if snapshot.by_provider.is_empty() {
        lines.push(format!(
            "  No local token usage logs found in the last {}d window.",
            snapshot.window_days
        ));
    } else {
        push_spend_table(&mut lines, snapshot, by);
    }
    lines.push(String::new());
    lines.push(format!("  Note: {}", snapshot.pricing_note));

    lines.join("\n")
}

/// Renders local-first daily token usage and API-equivalent spend (`pace spend`).
///
/// # Errors
///
/// Returns [`serde_json::Error`] if JSON serialization fails.
pub fn render_spend(
    snapshot: &SpendSnapshot,
    by: SpendGroupBy,
    format: SpendOutputFormat,
) -> Result<String, serde_json::Error> {
    match format {
        SpendOutputFormat::Json => serde_json::to_string_pretty(snapshot),
        SpendOutputFormat::Toon => Ok(toon::render_spend_toon(snapshot)),
        SpendOutputFormat::Text => Ok(render_spend_text(snapshot, by)),
    }
}

#[cfg(test)]
mod tests {
    use super::render_inspect;
    use pace_core::{
        NonEmptyLabel, ObservedWarning, ProviderId, Ratio, SourceHealth, WindowDuration,
        WindowKind, pacing::make_quota_window,
    };

    #[test]
    fn render_inspect_scopes_historical_countdowns_and_keeps_json_immutable()
    -> Result<(), Box<dyn std::error::Error>> {
        let captured_at = 1_765_000_000;
        let window = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.99)?,
            Some(Ratio::from_parts(17_400, 18_000)?),
            WindowDuration::ROLLING_5H,
            Some(captured_at),
            None,
            None,
        )
        .with_resets_at(Some(captured_at + 600));
        let warning = ObservedWarning {
            observation_id: NonEmptyLabel::new("obs-0123456789ab")?,
            captured_at_unix_secs: captured_at,
            evaluated_at_unix_secs: None,
            provider_id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            plan_label: NonEmptyLabel::new("Claude Pro")?,
            account_label: Some(NonEmptyLabel::new("Personal")?),
            source_health: SourceHealth::LiveLocal,
            window,
            top_attribution: None,
            degraded_providers: Vec::new(),
            last_attempt: None,
        };

        let mid = render_inspect(&warning, captured_at + 300, false)?;
        assert!(mid.contains("resets 5m (at capture: out in ~"));

        let after_reset = render_inspect(&warning, captured_at + 900, false)?;
        assert!(after_reset.contains("reset 5m ago (at capture: resets 10m · out in ~"));
        assert!(!after_reset.contains("· resets 10m ·"));

        let json_raw = render_inspect(&warning, captured_at + 900, true)?;
        let parsed: ObservedWarning = serde_json::from_str(&json_raw)?;
        // Ratio::from_parts(17_400, 18_000) truncates to 966_666 ppm, yielding 601s remaining.
        assert_eq!(parsed.window.resets_in_secs, Some(601));
        assert_eq!(parsed.window.resets_at_unix_secs, Some(captured_at + 600));

        // Promoted cached warning tracks evaluation time separately from original capture time.
        let promoted = ObservedWarning {
            evaluated_at_unix_secs: Some(captured_at + 300),
            window: make_quota_window(
                WindowKind::Rolling5h,
                None,
                Ratio::new(0.99)?,
                Some(Ratio::from_parts(17_700, 18_000)?),
                WindowDuration::ROLLING_5H,
                Some(captured_at),
                None,
                None,
            )
            .with_resets_at(Some(captured_at + 600)),
            ..warning
        };
        let at_eval = render_inspect(&promoted, captured_at + 300, false)?;
        assert!(at_eval.contains("evaluated 1765000300"));
        assert!(at_eval.contains("resets 5m · out in ~"));

        let after_eval = render_inspect(&promoted, captured_at + 420, false)?;
        assert!(after_eval.contains("resets 3m (at evaluation: out in ~"));

        let after_eval_reset = render_inspect(&promoted, captured_at + 900, false)?;
        assert!(after_eval_reset.contains("reset 5m ago (at evaluation: resets 5m · out in ~"));

        let promoted_json: ObservedWarning =
            serde_json::from_str(&render_inspect(&promoted, captured_at + 900, true)?)?;
        assert_eq!(promoted_json.captured_at_unix_secs, captured_at);
        assert_eq!(
            promoted_json.evaluated_at_unix_secs,
            Some(captured_at + 300)
        );
        Ok(())
    }

    #[test]
    fn render_uses_duration_label_for_nonstandard_window() -> Result<(), Box<dyn std::error::Error>>
    {
        let captured_at = 1_765_000_000;
        let one_hour_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.70)?,
            Some(Ratio::new(0.50)?),
            WindowDuration::new(3_600)?,
            Some(captured_at),
            None,
            None,
        )
        .with_resets_at(Some(captured_at + 1_800));
        let one_hour_warning = ObservedWarning {
            observation_id: NonEmptyLabel::new("obs-0123456789cd")?,
            captured_at_unix_secs: captured_at,
            evaluated_at_unix_secs: None,
            provider_id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            plan_label: NonEmptyLabel::new("Claude Pro")?,
            account_label: Some(NonEmptyLabel::new("Personal")?),
            source_health: SourceHealth::LiveLocal,
            window: one_hour_win.clone(),
            top_attribution: None,
            degraded_providers: Vec::new(),
            last_attempt: None,
        };
        let inspect_1h = render_inspect(&one_hour_warning, captured_at, false)?;
        assert!(
            inspect_1h.contains("Window:   1h · 70% used"),
            "expected 1h label in inspect:\n{inspect_1h}"
        );
        let dash_1h = pace_core::build_dashboard(
            captured_at,
            vec![pace_core::ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: NonEmptyLabel::new("Claude Pro")?,
                short_code: NonEmptyLabel::new("Claude")?,
                account_label: Some(NonEmptyLabel::new("Personal")?),
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: pace_core::ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Claude Pro")?,
                    windows: vec![one_hour_win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let status_text = super::render_status(&dash_1h, super::OutputFormat::Text)?;
        assert!(status_text.contains("Claude 1h 70%"), "{status_text}");
        let status_waybar = super::render_status(&dash_1h, super::OutputFormat::Waybar)?;
        assert!(status_waybar.contains("Claude 1h: 70%"), "{status_waybar}");
        Ok(())
    }

    fn test_attempt(
        kind: pace_core::RefreshAttemptKind,
        at: u64,
        detail: &str,
    ) -> Result<pace_core::RefreshAttempt, Box<dyn std::error::Error>> {
        Ok(pace_core::RefreshAttempt {
            kind,
            attempted_at_unix_secs: at,
            detail: Some(NonEmptyLabel::new(detail)?),
            retry_after_unix_secs: None,
        })
    }

    fn test_snap(
        id: ProviderId,
        name: &str,
        short: &str,
        health: SourceHealth,
        path: Option<&str>,
        state: pace_core::ProviderState,
        att: pace_core::RefreshAttempt,
    ) -> Result<pace_core::ProviderSnapshot, Box<dyn std::error::Error>> {
        Ok(pace_core::ProviderSnapshot {
            id,
            display_name: NonEmptyLabel::new(name)?,
            short_code: NonEmptyLabel::new(short)?,
            account_label: None,
            account_active: None,
            source_health: health,
            detected_path: path.map(str::to_owned),
            state,
            last_attempt: Some(att),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        })
    }

    #[test]
    fn render_doctor_and_inspect_surface_last_attempt_and_age()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_003_600;
        let obs_ts = now - 7_200;
        let win = make_quota_window(
            WindowKind::Weekly7d,
            None,
            Ratio::new(0.12)?,
            Some(Ratio::new(0.84)?),
            WindowDuration::WEEKLY_7D,
            Some(obs_ts),
            None,
            None,
        )
        .with_resets_at(Some(now + 90_000));
        let attn = test_attempt(
            pace_core::RefreshAttemptKind::NeedsAttention,
            now - 300,
            "Session expired — click Reconnect",
        )?;
        let auth = test_attempt(
            pace_core::RefreshAttemptKind::AuthExpired,
            now - 60,
            "Claude OAuth token expired",
        )?;
        let err = test_attempt(
            pace_core::RefreshAttemptKind::TransientError,
            now - 30,
            "CLI timed out",
        )?;
        let mut dash = pace_core::build_dashboard(
            now,
            vec![
                test_snap(
                    ProviderId::ClaudePro,
                    "Claude Pro",
                    "Claude",
                    SourceHealth::WebSession,
                    Some("/h/.claude"),
                    pace_core::ProviderState::Active {
                        plan_label: NonEmptyLabel::new("Claude Pro")?,
                        windows: vec![win],
                        sparkline: Vec::new(),
                        allowance_history: Vec::new(),
                        top_attribution: None,
                    },
                    attn,
                )?,
                test_snap(
                    ProviderId::ChatGptPlus,
                    "ChatGPT Plus",
                    "Codex",
                    SourceHealth::DetectedNoApi,
                    Some("/h/.codex"),
                    pace_core::ProviderState::Unconfigured {
                        hint: NonEmptyLabel::new("Run codex login")?,
                    },
                    auth,
                )?,
                test_snap(
                    ProviderId::GrokUltra,
                    "Grok Ultra",
                    "Grok",
                    SourceHealth::ParseError,
                    None,
                    pace_core::ProviderState::Degraded {
                        reason: NonEmptyLabel::new("CLI timed out")?,
                    },
                    err,
                )?,
            ],
        );
        dash.evaluated_at_unix_secs = Some(now);
        let doctor = super::render_doctor(&dash);
        assert!(doctor.contains("observed 2h 00m ago"), "{doctor}");
        assert!(
            doctor.contains("attempt=needs-attention (Session expired — click Reconnect)"),
            "{doctor}"
        );
        assert!(
            doctor.contains("attempt=auth-expired (Claude OAuth token expired)"),
            "{doctor}"
        );
        assert!(doctor.contains("attempt=transient-error"), "{doctor}");
        assert_eq!(doctor.matches("CLI timed out").count(), 1, "{doctor}");

        let waybar = super::render_status(&dash, super::OutputFormat::Waybar)?;
        assert!(waybar.contains("[needs-attention]"), "{waybar}");
        Ok(())
    }

    #[test]
    fn render_inspect_surfaces_last_attempt() -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_003_600;
        let obs_ts = now - 7_200;
        let win = make_quota_window(
            WindowKind::Weekly7d,
            None,
            Ratio::new(0.12)?,
            Some(Ratio::new(0.84)?),
            WindowDuration::WEEKLY_7D,
            Some(obs_ts),
            None,
            None,
        )
        .with_resets_at(Some(now + 90_000));
        let attn = pace_core::RefreshAttempt {
            kind: pace_core::RefreshAttemptKind::NeedsAttention,
            attempted_at_unix_secs: now - 300,
            detail: Some(NonEmptyLabel::new("Session expired — click Reconnect")?),
            retry_after_unix_secs: None,
        };
        let warning = ObservedWarning {
            observation_id: NonEmptyLabel::new("obs-0123456789ef")?,
            captured_at_unix_secs: now,
            evaluated_at_unix_secs: None,
            provider_id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            plan_label: NonEmptyLabel::new("Claude Pro")?,
            account_label: None,
            source_health: SourceHealth::WebSession,
            window: win,
            top_attribution: None,
            degraded_providers: Vec::new(),
            last_attempt: Some(attn),
        };
        let inspect = render_inspect(&warning, now, false)?;
        assert!(
            inspect
                .lines()
                .next()
                .is_some_and(|s| s.ends_with(" — Claude Pro")),
            "{inspect}"
        );
        let mut other_plan = warning;
        other_plan.plan_label = NonEmptyLabel::new("Claude Max")?;
        let other = render_inspect(&other_plan, now, false)?;
        assert!(other.contains(" — Claude Max (Claude Pro)\n"), "{other}");
        assert!(
            inspect.contains("Attempt:  needs-attention — Session expired — click Reconnect"),
            "{inspect}"
        );
        assert!(inspect.contains("on pace (+72%)"), "{inspect}");
        assert!(inspect.contains("Safe pace: 78%/d"), "{inspect}");

        // Unknown, Balance, and Exhausted omit Safe pace.
        let mut unknown = other_plan.clone();
        unknown.window.elapsed = None;
        unknown.window.resets_in_secs = None;
        unknown.window.resets_at_unix_secs = None;
        unknown.window.pace = pace_core::PaceStatus::Unknown;
        assert!(!render_inspect(&unknown, now, false)?.contains("Safe pace:"));

        let mut balance = unknown;
        balance.window.kind = pace_core::WindowKind::Balance;
        assert!(!render_inspect(&balance, now, false)?.contains("Safe pace:"));

        let mut exhausted = other_plan;
        exhausted.window.used = Ratio::ONE;
        exhausted.window.pace = pace_core::PaceStatus::Exhausted;
        assert!(!render_inspect(&exhausted, now, false)?.contains("Safe pace:"));
        Ok(())
    }

    #[test]
    fn layer0_surfaces_flag_stale_web_needs_attention_and_auth_expired()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{OutputFormat, render_status};
        use pace_core::{ProviderSnapshot, ProviderState, build_dashboard};

        let now = 1_765_003_600;
        let stale_win = make_quota_window(
            WindowKind::Weekly7d,
            None,
            Ratio::new(0.12)?,
            Some(Ratio::new(0.84)?),
            WindowDuration::WEEKLY_7D,
            Some(now - 7_200),
            None,
            None,
        )
        .with_resets_at(Some(now + 90_000));
        let mut stale_dash = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: NonEmptyLabel::new("Claude Pro")?,
                short_code: NonEmptyLabel::new("Claude")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::WebSession,
                detected_path: Some("/h/.claude".to_owned()),
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Claude Pro")?,
                    windows: vec![stale_win.clone()],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        stale_dash.evaluated_at_unix_secs = Some(now);
        let waybar_stale = render_status(&stale_dash, OutputFormat::Waybar)?;
        assert!(
            waybar_stale.contains(r#""class":"stale""#),
            "{waybar_stale}"
        );
        assert!(waybar_stale.contains("[stale]"), "{waybar_stale}");
        assert!(render_status(&stale_dash, OutputFormat::Text)?.contains("[STALE]"));
        let tmux_stale = crate::render_status_with_color(
            &stale_dash,
            OutputFormat::Tmux,
            crate::ColorMode::Color,
        )?;
        assert!(tmux_stale.contains("colour214") && tmux_stale.contains(" ~"));
        assert!(render_status(&stale_dash, OutputFormat::Starship)?.contains('~'));

        let attn_dash = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: NonEmptyLabel::new("Claude Pro")?,
                short_code: NonEmptyLabel::new("Claude")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::WebSession,
                detected_path: Some("/h/.claude".to_owned()),
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Claude Pro")?,
                    windows: vec![stale_win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: Some(pace_core::RefreshAttempt {
                    kind: pace_core::RefreshAttemptKind::NeedsAttention,
                    attempted_at_unix_secs: now - 60,
                    detail: Some(NonEmptyLabel::new("Session expired")?),
                    retry_after_unix_secs: None,
                }),
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let waybar_attn = render_status(&attn_dash, OutputFormat::Waybar)?;
        assert!(
            !waybar_attn.contains(r#""class":"on-pace""#),
            "{waybar_attn}"
        );
        assert!(waybar_attn.contains(r#""class":"stale""#), "{waybar_attn}");
        Ok(())
    }

    #[test]
    fn layer0_surfaces_flag_unconfigured_auth_expired() -> Result<(), Box<dyn std::error::Error>> {
        use crate::{OutputFormat, render_status};
        use pace_core::{ProviderSnapshot, ProviderState, build_dashboard};

        let now = 1_765_003_600;
        let auth_dash = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: NonEmptyLabel::new("Claude Pro")?,
                short_code: NonEmptyLabel::new("Claude")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::DetectedNoApi,
                detected_path: Some("/h/.claude".to_owned()),
                state: ProviderState::Unconfigured {
                    hint: NonEmptyLabel::new("token expired")?,
                },
                last_attempt: Some(pace_core::RefreshAttempt {
                    kind: pace_core::RefreshAttemptKind::AuthExpired,
                    attempted_at_unix_secs: now - 60,
                    detail: Some(NonEmptyLabel::new("OAuth token expired")?),
                    retry_after_unix_secs: None,
                }),
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let waybar_auth = render_status(&auth_dash, OutputFormat::Waybar)?;
        assert!(!waybar_auth.contains("AI idle"), "{waybar_auth}");
        assert!(waybar_auth.contains(r#""class":"stale""#), "{waybar_auth}");
        assert!(
            waybar_auth.contains("! Claude: auth-expired"),
            "{waybar_auth}"
        );
        Ok(())
    }

    #[test]
    fn render_text_distinguishes_attention_from_stale() -> Result<(), Box<dyn std::error::Error>> {
        use crate::{OutputFormat, render_status};
        use pace_core::{ProviderSnapshot, ProviderState, build_dashboard};

        let now = 1_765_003_600;
        let codex_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.25)?,
            Some(Ratio::new(0.40)?),
            WindowDuration::ROLLING_5H,
            Some(now - 30),
            None,
            None,
        )
        .with_resets_at(Some(now + 9_000));
        let auth_claude = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::DetectedNoApi,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Unconfigured {
                hint: NonEmptyLabel::new("token expired")?,
            },
            last_attempt: Some(pace_core::RefreshAttempt {
                kind: pace_core::RefreshAttemptKind::AuthExpired,
                attempted_at_unix_secs: now - 60,
                detail: Some(NonEmptyLabel::new("OAuth token expired")?),
                retry_after_unix_secs: None,
            }),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let active_plus_auth = build_dashboard(
            now,
            vec![
                ProviderSnapshot {
                    id: ProviderId::ChatGptPlus,
                    display_name: NonEmptyLabel::new("ChatGPT Plus")?,
                    short_code: NonEmptyLabel::new("Codex")?,
                    account_label: None,
                    account_active: None,
                    source_health: SourceHealth::LiveLocal,
                    detected_path: Some("/h/.codex".to_owned()),
                    state: ProviderState::Active {
                        plan_label: NonEmptyLabel::new("ChatGPT Plus")?,
                        windows: vec![codex_win],
                        sparkline: Vec::new(),
                        allowance_history: Vec::new(),
                        top_attribution: None,
                    },
                    last_attempt: None,
                    reset_tokens: None,
                    quota_model: None,
                    credit_balances: Vec::new(),
                },
                auth_claude.clone(),
            ],
        );
        let active_text = render_status(&active_plus_auth, OutputFormat::Text)?;
        assert!(active_text.contains("(+1 attention)"), "{active_text}");
        assert!(!active_text.contains("(+1 stale)"), "{active_text}");

        let degraded_plus_auth = build_dashboard(
            now,
            vec![
                ProviderSnapshot {
                    id: ProviderId::GrokUltra,
                    display_name: NonEmptyLabel::new("Grok Ultra")?,
                    short_code: NonEmptyLabel::new("Grok")?,
                    account_label: None,
                    account_active: None,
                    source_health: SourceHealth::LiveLocal,
                    detected_path: Some("/h/.grok".to_owned()),
                    state: ProviderState::Degraded {
                        reason: NonEmptyLabel::new("probe failed")?,
                    },
                    last_attempt: None,
                    reset_tokens: None,
                    quota_model: None,
                    credit_balances: Vec::new(),
                },
                auth_claude,
            ],
        );
        let degraded_text = render_status(&degraded_plus_auth, OutputFormat::Text)?;
        assert!(degraded_text.contains("(+1 attention)"), "{degraded_text}");
        assert!(!degraded_text.contains("(+1 stale)"), "{degraded_text}");
        Ok(())
    }

    #[test]
    fn waybar_tooltip_prioritizes_disconnect_incomplete_over_degraded_reason()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{OutputFormat, render_status};
        use pace_core::{ProviderSnapshot, ProviderState, build_dashboard};

        let now = 1_765_003_600;
        let degraded_disconnect = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: NonEmptyLabel::new("Claude Pro")?,
                short_code: NonEmptyLabel::new("Claude")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::WebSession,
                detected_path: Some("/h/.claude".to_owned()),
                state: ProviderState::Degraded {
                    reason: NonEmptyLabel::new("Web telemetry is stale (>24h) — sign in again")?,
                },
                last_attempt: Some(pace_core::RefreshAttempt {
                    kind: pace_core::RefreshAttemptKind::DisconnectIncomplete,
                    attempted_at_unix_secs: now - 60,
                    detail: Some(NonEmptyLabel::new(
                        "Session cleanup incomplete — click Disconnect to retry",
                    )?),
                    retry_after_unix_secs: None,
                }),
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let waybar_disconnect = render_status(&degraded_disconnect, OutputFormat::Waybar)?;
        assert!(
            waybar_disconnect.contains(
                "! Claude: disconnect-incomplete: Session cleanup incomplete — click Disconnect to retry"
            ),
            "{waybar_disconnect}"
        );
        assert!(
            !waybar_disconnect.contains("sign in again"),
            "{waybar_disconnect}"
        );

        let doctor_disconnect = crate::render_doctor(&degraded_disconnect);
        assert!(
            doctor_disconnect.contains("Session cleanup incomplete — click Disconnect to retry"),
            "{doctor_disconnect}"
        );
        assert!(
            doctor_disconnect.contains("attempt=disconnect-incomplete"),
            "{doctor_disconnect}"
        );
        assert!(
            !doctor_disconnect.contains("sign in again"),
            "{doctor_disconnect}"
        );

        let unconfigured_disconnect = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: NonEmptyLabel::new("Claude Pro")?,
                short_code: NonEmptyLabel::new("Claude")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::DetectedNoApi,
                detected_path: Some("/h/.claude".to_owned()),
                state: ProviderState::Unconfigured {
                    hint: NonEmptyLabel::new(
                        "Claude Code detected (~/.claude); sign in via `claude` CLI or Settings",
                    )?,
                },
                last_attempt: Some(pace_core::RefreshAttempt {
                    kind: pace_core::RefreshAttemptKind::DisconnectIncomplete,
                    attempted_at_unix_secs: now - 60,
                    detail: Some(NonEmptyLabel::new(
                        "Session cleanup incomplete — click Disconnect to retry",
                    )?),
                    retry_after_unix_secs: None,
                }),
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let doctor_unconf = crate::render_doctor(&unconfigured_disconnect);
        assert!(
            doctor_unconf.contains("Session cleanup incomplete — click Disconnect to retry"),
            "{doctor_unconf}"
        );
        assert!(
            doctor_unconf.contains("attempt=disconnect-incomplete"),
            "{doctor_unconf}"
        );
        assert!(!doctor_unconf.contains("sign in via"), "{doctor_unconf}");
        Ok(())
    }

    #[test]
    fn render_spend_surfaces_partial_coverage_and_estimated_daily_qualifiers()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{SpendGroupBy, SpendOutputFormat, render_spend};
        let entries = vec![pace_core::SpendRollupEntry {
            date: "2025-12-05".to_owned(),
            provider: ProviderId::OpenCodeGo,
            model: NonEmptyLabel::new("gpt-5")?,
            project: NonEmptyLabel::new("(unattributed)")?,
            tokens: pace_core::TokenCounts {
                input: 1_000_000,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: Some(1_250_000),
            reported_cost_exact: None,
            estimated_date: true,
        }];
        let snap = pace_core::build_spend_snapshot_with_coverage(
            1_765_000_000,
            0,
            30,
            &entries,
            &[ProviderId::OpenCodeGo],
        );
        let text = render_spend(&snap, SpendGroupBy::Provider, SpendOutputFormat::Text)?;
        assert!(text.contains("[partial coverage]"), "{text}");
        assert!(text.contains("incomplete provider coverage"), "{text}");
        assert!(text.contains("step-weighted"), "{text}");
        assert!(text.contains("[partial]"), "{text}");
        assert!(!text.contains("Cache saved"), "{text}");

        // `--days 7` must not duplicate the `7d` horizon.
        let week_snap =
            pace_core::build_spend_snapshot_with_coverage(1_765_000_000, 0, 7, &entries, &[]);
        let week_text = render_spend(&week_snap, SpendGroupBy::Provider, SpendOutputFormat::Text)?;
        assert_eq!(week_text.matches("7d  ").count(), 1, "{week_text}");

        // `--days 3` with fully priced recent usage and an unpriced model 5d ago must qualify
        // `7d` with `+` while keeping `Today` and `3d` free of spurious `+`.
        let short_entries = vec![
            pace_core::SpendRollupEntry {
                date: "2025-12-06".to_owned(),
                provider: ProviderId::ChatGptPlus,
                model: NonEmptyLabel::new("gpt-5")?,
                project: NonEmptyLabel::new("pace")?,
                tokens: pace_core::TokenCounts {
                    input: 1_000_000,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                },
                cache_write_1h_tokens: 0,
                reported_cost_microusd: None,
                reported_cost_exact: None,
                estimated_date: false,
            },
            pace_core::SpendRollupEntry {
                date: "2025-12-01".to_owned(),
                provider: ProviderId::OpenCodeGo,
                model: NonEmptyLabel::new("local-custom-7b")?,
                project: NonEmptyLabel::new("sandbox")?,
                tokens: pace_core::TokenCounts {
                    input: 500_000,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                },
                cache_write_1h_tokens: 0,
                reported_cost_microusd: None,
                reported_cost_exact: None,
                estimated_date: false,
            },
        ];
        let short_snap =
            pace_core::build_spend_snapshot_with_coverage(1_765_000_000, 0, 3, &short_entries, &[]);
        let short_text =
            render_spend(&short_snap, SpendGroupBy::Provider, SpendOutputFormat::Text)?;
        assert!(
            short_text.contains("7d  1.5M (est. $1.25+)"),
            "{short_text}"
        );
        assert!(short_text.contains("3d  1.0M (est. $1.25)"), "{short_text}");
        assert!(
            !short_text.contains("3d  1.0M (est. $1.25+)"),
            "{short_text}"
        );
        Ok(())
    }

    #[test]
    fn render_doctor_and_status_json_handle_reset_tokens_and_expiry()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{OutputFormat, render_doctor, render_status};
        use pace_core::{ProviderSnapshot, ProviderState, build_dashboard};

        let now = 1_765_000_000_u64;
        let claude = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/home/demo/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Pro")?,
                windows: vec![pace_core::pacing::make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    Ratio::new(0.2)?,
                    Some(Ratio::new(0.5)?),
                    WindowDuration::ROLLING_5H,
                    Some(now),
                    None,
                    None,
                )],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: Some(pace_core::ResetTokensSummary {
                available_count: 1,
                usable_now: true,
                requires_limit: false,
                earliest_expires_at_unix_secs: Some(now + 3_600),
                scope_label: Some(NonEmptyLabel::new("5h & 7d")?),
                redeem_hint: Some(NonEmptyLabel::new("Redeem in Claude Settings")?),
            }),
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let codex = ProviderSnapshot {
            id: ProviderId::ChatGptPlus,
            display_name: NonEmptyLabel::new("ChatGPT Plus")?,
            short_code: NonEmptyLabel::new("Codex")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/home/demo/.codex".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("ChatGPT Pro")?,
                windows: vec![pace_core::pacing::make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    Ratio::new(0.3)?,
                    Some(Ratio::new(0.5)?),
                    WindowDuration::ROLLING_5H,
                    Some(now),
                    None,
                    None,
                )],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: Some(pace_core::ResetTokensSummary {
                available_count: 2,
                usable_now: false,
                requires_limit: true,
                earliest_expires_at_unix_secs: Some(now - 5),
                scope_label: None,
                redeem_hint: None,
            }),
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let snap = build_dashboard(now, vec![claude, codex]);
        let doctor = render_doctor(&snap);
        assert!(doctor.contains("1 window, 1 reset available"), "{doctor}");
        assert!(
            doctor.contains("ChatGPT Pro (1 window)"),
            "expired reset tokens must be omitted from doctor: {doctor}"
        );
        assert!(!doctor.contains("2 resets banked"), "{doctor}");

        let json = render_status(&snap, OutputFormat::Json)?;
        assert!(json.contains("\"reset_tokens\""), "{json}");
        assert!(json.contains("\"available_count\": 1"), "{json}");

        let mut none_snap = snap;
        none_snap.providers[0].reset_tokens = None;
        none_snap.providers[1].reset_tokens = None;
        let json_none = render_status(&none_snap, OutputFormat::Json)?;
        assert!(!json_none.contains("reset_tokens"), "{json_none}");
        Ok(())
    }

    #[test]
    fn render_waybar_escapes_pango_markup_in_pool_label_and_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{OutputFormat, render_status};
        use pace_core::{ProviderSnapshot, ProviderState, build_dashboard};

        let now = 1_765_000_000_u64;
        let gemini = ProviderSnapshot {
            id: ProviderId::GoogleUltra,
            display_name: NonEmptyLabel::new("Google Ultra")?,
            short_code: NonEmptyLabel::new("Gemini")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Google AI Ultra")?,
                windows: vec![pace_core::pacing::make_quota_window(
                    WindowKind::Weekly7d,
                    Some(NonEmptyLabel::new("Claude & GPT")?),
                    Ratio::new(0.4)?,
                    Some(Ratio::new(0.5)?),
                    WindowDuration::WEEKLY_7D,
                    Some(now),
                    None,
                    None,
                )],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let degraded = ProviderSnapshot {
            id: ProviderId::GrokUltra,
            display_name: NonEmptyLabel::new("Grok Ultra")?,
            short_code: NonEmptyLabel::new("Grok")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::ParseError,
            detected_path: None,
            state: ProviderState::Degraded {
                reason: NonEmptyLabel::new("status <500> & retry")?,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let snap = build_dashboard(now, vec![gemini, degraded]);
        let waybar = render_status(&snap, OutputFormat::Waybar)?;
        let parsed: serde_json::Value = serde_json::from_str(&waybar)?;
        let tooltip = parsed["tooltip"].as_str().ok_or("missing tooltip")?;
        assert!(tooltip.contains("7d·Claude &amp; GPT: 40%"), "{tooltip}");
        assert!(!tooltip.contains("Claude & GPT"), "{tooltip}");
        assert!(
            tooltip.contains("status &lt;500&gt; &amp; retry"),
            "{tooltip}"
        );
        Ok(())
    }

    fn make_grok_multi_account_fixture(
        now: u64,
    ) -> Result<[pace_core::ProviderSnapshot; 2], Box<dyn std::error::Error>> {
        use pace_core::{ProviderSnapshot, ProviderState, RefreshAttempt};
        let grok_degraded_a = ProviderSnapshot {
            id: ProviderId::GrokUltra,
            display_name: NonEmptyLabel::new("Grok Ultra")?,
            short_code: NonEmptyLabel::new("Grok")?,
            account_label: Some(NonEmptyLabel::new("Alpha")?),
            account_active: Some(true),
            source_health: SourceHealth::ParseError,
            detected_path: None,
            state: ProviderState::Degraded {
                reason: NonEmptyLabel::new("timeout")?,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let grok_unconf_b = ProviderSnapshot {
            id: ProviderId::GrokUltra,
            display_name: NonEmptyLabel::new("Grok Ultra")?,
            short_code: NonEmptyLabel::new("Grok")?,
            account_label: Some(NonEmptyLabel::new("Beta")?),
            account_active: Some(false),
            source_health: SourceHealth::DetectedNoApi,
            detected_path: None,
            state: ProviderState::Unconfigured {
                hint: NonEmptyLabel::new("login required")?,
            },
            last_attempt: Some(RefreshAttempt {
                kind: pace_core::RefreshAttemptKind::NeedsAttention,
                attempted_at_unix_secs: now,
                detail: Some(NonEmptyLabel::new("login required")?),
                retry_after_unix_secs: None,
            }),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        Ok([grok_degraded_a, grok_unconf_b])
    }

    fn make_multi_account_fixture(
        now: u64,
    ) -> Result<Vec<pace_core::ProviderSnapshot>, Box<dyn std::error::Error>> {
        use pace_core::{ProviderSnapshot, ProviderState, RefreshAttempt};
        let personal = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new("Personal")?),
            account_active: Some(true),
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Max")?,
                windows: vec![pace_core::pacing::make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    pace_core::Ratio::new(0.80)?,
                    Some(pace_core::Ratio::new(0.30)?),
                    WindowDuration::ROLLING_5H,
                    Some(now),
                    None,
                    None,
                )],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let work = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new("Work")?),
            account_active: Some(false),
            source_health: SourceHealth::SnapshotCache,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Team")?,
                windows: vec![pace_core::pacing::make_quota_window(
                    WindowKind::Weekly7d,
                    None,
                    pace_core::Ratio::new(0.20)?,
                    Some(pace_core::Ratio::new(0.50)?),
                    WindowDuration::WEEKLY_7D,
                    Some(now),
                    None,
                    None,
                )],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: Some(RefreshAttempt {
                kind: pace_core::RefreshAttemptKind::AuthExpired,
                attempted_at_unix_secs: now,
                detail: Some(NonEmptyLabel::new("token expired")?),
                retry_after_unix_secs: None,
            }),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let [grok_degraded_a, grok_unconf_b] = make_grok_multi_account_fixture(now)?;
        Ok(vec![personal, work, grok_degraded_a, grok_unconf_b])
    }

    #[test]
    fn multi_account_render_text_waybar_tooltip_and_doctor_distinguish_siblings()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{OutputFormat, render_doctor, render_status};
        use pace_core::build_dashboard;
        let now = 1_765_000_000_u64;
        let snap = build_dashboard(now, make_multi_account_fixture(now)?);
        let text = render_status(&snap, OutputFormat::Text)?;
        assert!(text.starts_with("Claude (Personal) 5h 80%"), "{text}");
        for format in [OutputFormat::Tmux, OutputFormat::Starship] {
            let output = render_status(&snap, format)?;
            assert!(output.contains("Claude (Personal) 80%"), "{output}");
        }
        assert!(
            text.contains("(+2 attention)"),
            "expected non-stale sibling failure to count as attention, got: {text}"
        );

        let waybar: serde_json::Value =
            serde_json::from_str(&render_status(&snap, OutputFormat::Waybar)?)?;
        assert!(
            waybar["text"]
                .as_str()
                .is_some_and(|s| s.starts_with("Claude (Personal) 80%")),
            "{waybar}"
        );
        let tooltip = waybar["tooltip"].as_str().ok_or("missing tooltip")?;
        assert!(tooltip.contains("Claude (Personal) 5h: 80%"), "{tooltip}");
        assert!(
            tooltip.contains("Claude (Work) 7d: 20% (resets 3d 12h) [auth-expired]"),
            "{tooltip}"
        );
        assert!(
            tooltip.contains("! Grok (Alpha) degraded: timeout"),
            "{tooltip}"
        );
        assert!(
            tooltip.contains("! Grok (Beta): needs-attention: login required"),
            "{tooltip}"
        );

        let doctor = render_doctor(&snap);
        assert!(doctor.contains("claude-pro (Personal)"), "{doctor}");
        assert!(doctor.contains("claude-pro (Work)"), "{doctor}");
        assert!(doctor.contains("grok-ultra (Alpha)"), "{doctor}");
        assert!(doctor.contains("grok-ultra (Beta)"), "{doctor}");
        assert_eq!(doctor.matches("login required").count(), 1, "{doctor}");
        for line in doctor.lines().skip(1) {
            assert!(
                line.starts_with("  ") && line.find('[') == Some(24),
                "{doctor}"
            );
        }
        Ok(())
    }

    #[test]
    fn account_labels_escape_waybar_markup_and_suppress_repeated_pool_names()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let mut providers = make_multi_account_fixture(now)?;
        providers[0].account_label = Some(NonEmptyLabel::new("R&D <test>")?);
        let pace_core::ProviderState::Active { windows, .. } = &mut providers[0].state else {
            return Err("expected an active provider".into());
        };
        windows[0].pool_label = Some(NonEmptyLabel::new("cLaUde")?);
        let snap = pace_core::build_dashboard(now, providers);
        let text = super::render_status(&snap, super::OutputFormat::Text)?;
        assert!(text.starts_with("Claude (R&D <test>) 5h "), "{text}");
        let waybar: serde_json::Value =
            serde_json::from_str(&super::render_status(&snap, super::OutputFormat::Waybar)?)?;
        for key in ["text", "tooltip"] {
            let value = waybar[key].as_str().ok_or("expected Waybar label")?;
            assert!(
                value.starts_with("Claude (R&amp;D &lt;test&gt;)"),
                "{value}"
            );
            assert!(!value.contains("·cLaUde"), "{value}");
        }
        Ok(())
    }

    fn make_active_dash(
        now: u64,
        used: f64,
        elapsed: Option<f64>,
    ) -> Result<pace_core::DashboardSnapshot, Box<dyn std::error::Error>> {
        let win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(used)?,
            elapsed.map(Ratio::new).transpose()?,
            WindowDuration::ROLLING_5H,
            Some(now),
            None,
            None,
        );
        Ok(pace_core::build_dashboard(
            now,
            vec![pace_core::ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: NonEmptyLabel::new("Claude Pro")?,
                short_code: NonEmptyLabel::new("Claude")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: pace_core::ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Claude Pro")?,
                    windows: vec![win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        ))
    }

    #[test]
    fn render_tmux_no_color_omits_directives_across_all_states()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{ColorMode, OutputFormat, render_status_with_color};
        use pace_core::{ProviderSnapshot, ProviderState, RefreshAttempt, build_dashboard};

        let now = 1_765_000_000_u64;
        let hot = make_active_dash(now, 0.75, Some(0.30))?;
        let exhausted = make_active_dash(now, 1.0, Some(0.50))?;
        assert_eq!(
            crate::render_status(&exhausted, OutputFormat::Starship)?,
            "Claude 100% 2h 30m x"
        );
        let on_pace = make_active_dash(now, 0.25, Some(0.50))?;
        let unknown = make_active_dash(now, 0.25, None)?;
        let idle = build_dashboard(now, Vec::new());
        let degraded = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: NonEmptyLabel::new("Grok Ultra")?,
                short_code: NonEmptyLabel::new("Grok")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::ParseError,
                detected_path: None,
                state: ProviderState::Degraded {
                    reason: NonEmptyLabel::new("timeout")?,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let attention = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: NonEmptyLabel::new("Claude Pro")?,
                short_code: NonEmptyLabel::new("Claude")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::DetectedNoApi,
                detected_path: None,
                state: ProviderState::Unconfigured {
                    hint: NonEmptyLabel::new("sign in")?,
                },
                last_attempt: Some(RefreshAttempt {
                    kind: pace_core::RefreshAttemptKind::AuthExpired,
                    attempted_at_unix_secs: now,
                    detail: None,
                    retry_after_unix_secs: None,
                }),
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );

        let cases = [
            (&hot, "Claude 75% · 3h 30m !"),
            (&exhausted, "Claude 100% · 2h 30m x"),
            (&on_pace, "Claude 25% · 2h 30m"),
            (&unknown, "Claude 25% · — ?"),
            (&idle, "AI idle"),
            (&degraded, "! 1 degraded"),
            (&attention, "! 1 attn"),
        ];

        for (snap, expected_plain) in cases {
            let colored = render_status_with_color(snap, OutputFormat::Tmux, ColorMode::Color)?;
            assert!(colored.contains("#[fg=") && colored.ends_with("#[default]"));
            assert!(colored.contains(expected_plain));

            let plain = render_status_with_color(snap, OutputFormat::Tmux, ColorMode::NoColor)?;
            assert_eq!(plain, expected_plain);
            assert!(!plain.contains("#[") && !plain.contains('\u{1b}'));
        }

        for fmt in [
            OutputFormat::Text,
            OutputFormat::Json,
            OutputFormat::Toon,
            OutputFormat::Waybar,
            OutputFormat::Starship,
        ] {
            let c = render_status_with_color(&hot, fmt, ColorMode::Color)?;
            let nc = render_status_with_color(&hot, fmt, ColorMode::NoColor)?;
            assert_eq!(c, nc, "format {fmt:?} should be invariant under ColorMode");
            assert!(!nc.contains('\u{1b}'));
        }

        Ok(())
    }

    #[test]
    fn render_budget_list_doctor_quota_model_and_inspect_budget_pair()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{
            BudgetConfig, BudgetPeriod, BudgetRule, ProviderSnapshot, ProviderState, QuotaModel,
            Ratio, UsdAmount, WindowDuration, WindowKind, build_dashboard,
            extract_observed_warning, pacing::make_quota_window,
        };

        let mut cfg = BudgetConfig::default();
        assert!(
            super::render_budget_list(&cfg, false)?.contains("No local spend budgets configured")
        );
        cfg.upsert(BudgetRule::new(
            ProviderId::OpenCodeGo,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(10.0)?,
        )?)?;
        cfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            Some(NonEmptyLabel::new("Work")?),
            BudgetPeriod::Monthly,
            UsdAmount::new(2.5)?,
        )?)?;
        cfg.upsert(BudgetRule::new(
            ProviderId::OpenCodeGo,
            Some(NonEmptyLabel::new("default")?),
            BudgetPeriod::Monthly,
            UsdAmount::new(20.0)?,
        )?)?;
        let table = super::render_budget_list(&cfg, false)?;
        assert!(table.contains("opencode-go") && table.contains("(all)") && table.contains("$10"));
        assert!(table.contains("default") && table.contains("$20"));
        assert!(table.contains("claude-pro") && table.contains("Work") && table.contains("$2.50"));
        for line in table.lines() {
            assert_eq!(line, line.trim_end());
        }

        let json_cfg: BudgetConfig = serde_json::from_str(&super::render_budget_list(&cfg, true)?)?;
        assert_eq!(json_cfg, cfg);

        let now = 1_765_000_000_u64;
        for (cost, budget, expected) in [(5.0, 10.0, "$5.00/$10"), (1.25, 2.5, "$1.25/$2.50")] {
            let win = make_quota_window(
                WindowKind::DailyApi,
                Some(NonEmptyLabel::new("Daily budget")?),
                Ratio::new(0.5)?,
                Some(Ratio::new(0.5)?),
                WindowDuration::DAILY_24H,
                Some(now),
                Some(UsdAmount::new(cost)?),
                Some(UsdAmount::new(budget)?),
            );
            let snap = build_dashboard(
                now,
                vec![ProviderSnapshot {
                    id: ProviderId::OpenCodeGo,
                    display_name: NonEmptyLabel::new("OpenCode")?,
                    short_code: NonEmptyLabel::new("OpenCode")?,
                    account_label: None,
                    account_active: None,
                    source_health: SourceHealth::LiveLocal,
                    detected_path: None,
                    state: ProviderState::Active {
                        plan_label: NonEmptyLabel::new("Local budget")?,
                        windows: vec![win],
                        sparkline: Vec::new(),
                        allowance_history: Vec::new(),
                        top_attribution: None,
                    },
                    last_attempt: None,
                    reset_tokens: None,
                    quota_model: Some(QuotaModel::CreditBalance),
                    credit_balances: Vec::new(),
                }],
            );
            let doctor = super::render_doctor(&snap);
            assert!(
                doctor.contains("model=credit_balance"),
                "doctor missing model=credit_balance: {doctor}"
            );
            let warning = extract_observed_warning(&snap).ok_or("expected warning")?;
            let inspect = render_inspect(&warning, now, false)?;
            assert!(
                inspect.contains(expected),
                "inspect missing {expected}: {inspect}"
            );
        }
        Ok(())
    }

    #[test]
    fn layer0_and_doctor_render_connected_credit_balances_without_idle()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{
            CreditBalanceEntry, NonEmptyLabel, ProviderSnapshot, ProviderState, QuotaModel,
            build_dashboard,
        };

        let now = 1_765_000_000_u64;
        let bal_usd = CreditBalanceEntry::new("USD", Some(0.0), None, None, None, Some(now))?;
        let bal_cny = CreditBalanceEntry::new("CNY", Some(50.0), None, None, None, Some(now))?;
        let or_verified = ProviderSnapshot {
            id: ProviderId::OpenRouter,
            display_name: NonEmptyLabel::new("OpenRouter")?,
            short_code: NonEmptyLabel::new("OpenRouter")?,
            account_label: Some(NonEmptyLabel::new("default")?),
            account_active: None,
            source_health: SourceHealth::LiveApi,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("OpenRouter")?,
                windows: Vec::new(),
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(QuotaModel::CreditBalance),
            credit_balances: vec![CreditBalanceEntry::new(
                "USD",
                None,
                None,
                None,
                Some(NonEmptyLabel::new(
                    "Key verified; set a key limit for a quota meter",
                )?),
                Some(now),
            )?],
        };
        let snap = build_dashboard(
            now,
            vec![
                or_verified,
                ProviderSnapshot {
                    id: ProviderId::DeepSeek,
                    display_name: NonEmptyLabel::new("DeepSeek")?,
                    short_code: NonEmptyLabel::new("DeepSeek")?,
                    account_label: Some(NonEmptyLabel::new("default")?),
                    account_active: None,
                    source_health: SourceHealth::LiveApi,
                    detected_path: None,
                    state: ProviderState::Active {
                        plan_label: NonEmptyLabel::new("DeepSeek")?,
                        windows: Vec::new(),
                        sparkline: Vec::new(),
                        allowance_history: Vec::new(),
                        top_attribution: None,
                    },
                    last_attempt: None,
                    reset_tokens: None,
                    quota_model: Some(QuotaModel::CreditBalance),
                    credit_balances: vec![bal_usd, bal_cny],
                },
            ],
        );
        let text = super::render_text(&snap);
        assert_eq!(text, "DeepSeek ¥50.00 CNY");
        assert!(!text.contains("idle"));
        let waybar = super::render_waybar(&snap)?;
        let waybar_json: serde_json::Value = serde_json::from_str(&waybar)?;
        assert_eq!(waybar_json["class"], "balance");
        assert_eq!(waybar_json["text"], "DeepSeek ¥50.00 CNY");
        assert!(
            waybar_json["tooltip"]
                .as_str()
                .is_some_and(|t| t.contains("$0.00 USD remaining")
                    && t.contains("¥50.00 CNY remaining")
                    && t.contains("set a key limit"))
        );
        let starship = super::render_starship(&snap);
        assert_eq!(starship, "DeepSeek ¥50.00 CNY");
        let tmux = super::render_tmux(&snap, super::ColorMode::NoColor);
        assert_eq!(tmux, "DeepSeek ¥50.00 CNY");
        let doctor = super::render_doctor(&snap);
        assert!(doctor.contains("[live-api"));
        assert!(doctor.contains("$0.00 USD remaining") && doctor.contains("¥50.00 CNY remaining"));
        assert_eq!(
            WindowKind::Balance.duration_label(Some(2_592_000)),
            "Balance"
        );
        Ok(())
    }

    #[test]
    fn cli_timestamp_only_balance_window_shows_countdown_and_pace_unknown()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{ProviderSnapshot, ProviderState, QuotaModel, build_dashboard};
        let now = 1_765_000_000_u64;
        // Timestamp-only Balance window derives known countdown and prints "pace unknown".
        let ts_win = pace_core::make_quota_window(
            WindowKind::Balance,
            Some(NonEmptyLabel::new("Key limit")?),
            pace_core::Ratio::clamped(0.25)?,
            None,
            pace_core::WindowDuration::MONTHLY_30D,
            Some(now),
            None,
            None,
        )
        .with_resets_at(Some(now + 7200));
        let ts_snap = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::OpenRouter,
                display_name: NonEmptyLabel::new("OpenRouter")?,
                short_code: NonEmptyLabel::new("OpenRouter")?,
                account_label: Some(NonEmptyLabel::new("default")?),
                account_active: None,
                source_health: SourceHealth::LiveApi,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("OpenRouter")?,
                    windows: vec![ts_win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(QuotaModel::CreditBalance),
                credit_balances: Vec::new(),
            }],
        );
        let ts_text = super::render_text(&ts_snap);
        assert!(ts_text.contains("2h"), "{ts_text}");
        let ts_warn = pace_core::extract_observed_warning_for_bottleneck(
            &ts_snap,
            ts_snap.bottleneck.as_ref().ok_or("missing bottleneck")?,
        )
        .ok_or("missing warning")?;
        let ts_inspect = super::format_inspect_timing(&ts_warn, now, "live", now);
        assert!(
            ts_inspect.contains("2h") && ts_inspect.contains("pace unknown"),
            "{ts_inspect}"
        );
        Ok(())
    }
}
