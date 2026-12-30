use crate::PaceStatus;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Maximum number of conditional menu-bar layout rules evaluated and persisted.
pub const MAX_MENU_BAR_RULES: usize = 8;

/// Renderable segment token for custom menu-bar layouts.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, TS)]
#[serde(rename_all = "camelCase")]
pub enum MenuBarToken {
    /// Consumed percentage and pace marker (`72% ▲`, `100% ×`, `40% ?`, `34%`).
    Pace,
    /// Compact time remaining until reset (`1h 20m`, `45m`, `<1m`, `2d 3h`).
    ResetCountdown,
    /// Deterministic local reset clock time (`14:30`, or `Mon 14:30` when > 24h away).
    ResetAbsolute,
    /// Compact 8-level Unicode block sparkline (`▁▂▃▄▅▆▇█`, up to 8 most recent samples).
    TokensSparkline,
}

impl MenuBarToken {
    const fn index(self) -> usize {
        match self {
            Self::Pace => 0,
            Self::ResetCountdown => 1,
            Self::ResetAbsolute => 2,
            Self::TokensSparkline => 3,
        }
    }
}

/// Minimum pace severity threshold for [`MenuBarPredicate::WhenPaceAtLeast`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, TS)]
#[serde(rename_all = "snake_case")]
pub enum MenuBarSeverity {
    /// Quota is burning ahead of elapsed time (`PaceStatus::BurningHot` or worse).
    BurningHot,
    /// Quota window is fully consumed (`PaceStatus::Exhausted`).
    Exhausted,
}

/// Condition controlling whether a [`MenuBarLayoutRule`] emits its token.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MenuBarPredicate {
    /// Always emit the token when renderable.
    Always,
    /// Emit when the evaluated pace status is at least `min_severity`.
    WhenPaceAtLeast {
        /// Minimum severity required (`burning_hot` or `exhausted`).
        min_severity: MenuBarSeverity,
    },
    /// Emit when consumed quota percentage is at least `min_used_percent` (`0..=100`).
    WhenUsedAtLeast {
        /// Minimum consumed percentage (`0..=100`).
        min_used_percent: u8,
    },
    /// Emit when the reset countdown is known and at most `max_secs` seconds away.
    WhenResetWithinSecs {
        /// Maximum remaining seconds until reset (inclusive).
        max_secs: u64,
    },
}

/// Ordered conditional menu-bar segment rule.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
pub struct MenuBarLayoutRule {
    /// Segment token to render when `when` matches.
    pub token: MenuBarToken,
    /// Predicate gating whether this token renders.
    pub when: MenuBarPredicate,
}

/// Pure evaluation input for [`render_menu_bar_rules`].
#[derive(Debug, Clone, Copy)]
pub struct MenuBarEvalInput<'a> {
    /// Rounded percentage of quota consumed (`0..=100`).
    pub used_percent: u8,
    /// Evaluated pace status for the focused or bottleneck window.
    pub pace: &'a PaceStatus,
    /// Optional remaining seconds until the window resets.
    pub resets_in_secs: Option<u64>,
    /// Optional explicit UNIX timestamp when the window resets.
    pub resets_at_unix_secs: Option<u64>,
    /// Reference UNIX timestamp for `resets_at_unix_secs` fallback and >24h check.
    pub ref_now_unix_secs: u64,
    /// Explicit UTC offset in seconds supplied by the boundary adapter.
    pub utc_offset_secs: i32,
    /// Ordered oldest-to-newest token or activity samples for sparkline rendering.
    pub sparkline_samples: &'a [u64],
    /// Number of degraded providers to surface in the anomaly suffix.
    pub degraded_count: u8,
    /// Whether the evaluated bottleneck or pinned provider is stale/failing.
    pub bottleneck_stale: bool,
    /// Number of other providers needing attention to surface in the anomaly suffix.
    pub other_attention: u8,
}

/// Default conditional menu-bar rules: show pace at >= 70% used and reset countdown within 1h.
#[must_use]
pub fn default_menu_bar_rules() -> Vec<MenuBarLayoutRule> {
    vec![
        MenuBarLayoutRule {
            token: MenuBarToken::Pace,
            when: MenuBarPredicate::WhenUsedAtLeast {
                min_used_percent: 70,
            },
        },
        MenuBarLayoutRule {
            token: MenuBarToken::ResetCountdown,
            when: MenuBarPredicate::WhenResetWithinSecs { max_secs: 3_600 },
        },
    ]
}

const fn sanitize_rule(rule: MenuBarLayoutRule) -> MenuBarLayoutRule {
    let when = match rule.when {
        MenuBarPredicate::WhenUsedAtLeast { min_used_percent } => {
            MenuBarPredicate::WhenUsedAtLeast {
                min_used_percent: if min_used_percent > 100 {
                    100
                } else {
                    min_used_percent
                },
            }
        }
        other => other,
    };
    MenuBarLayoutRule {
        token: rule.token,
        when,
    }
}

/// Truncates `rules` to [`MAX_MENU_BAR_RULES`] and clamps `min_used_percent` thresholds to `0..=100`.
#[must_use]
pub fn sanitize_menu_bar_rules(rules: Vec<MenuBarLayoutRule>) -> Vec<MenuBarLayoutRule> {
    rules
        .into_iter()
        .take(MAX_MENU_BAR_RULES)
        .map(sanitize_rule)
        .collect()
}

const fn evaluate_predicate(input: &MenuBarEvalInput<'_>, predicate: MenuBarPredicate) -> bool {
    match predicate {
        MenuBarPredicate::Always => true,
        MenuBarPredicate::WhenPaceAtLeast { min_severity } => match input.pace {
            PaceStatus::Exhausted => true,
            PaceStatus::BurningHot { .. } => matches!(min_severity, MenuBarSeverity::BurningHot),
            PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst | PaceStatus::Unknown => false,
        },
        MenuBarPredicate::WhenUsedAtLeast { min_used_percent } => {
            let threshold = if min_used_percent > 100 {
                100
            } else {
                min_used_percent
            };
            input.used_percent >= threshold
        }
        MenuBarPredicate::WhenResetWithinSecs { max_secs } => {
            match crate::effective_resets_in_secs(
                input.resets_in_secs,
                input.resets_at_unix_secs,
                input.ref_now_unix_secs,
            ) {
                Some(secs) => secs <= max_secs,
                None => false,
            }
        }
    }
}

const fn pace_marker_symbol(pace: &PaceStatus) -> &'static str {
    match pace {
        PaceStatus::BurningHot { .. } => " ▲",
        PaceStatus::Exhausted => " ×",
        PaceStatus::Unknown => " ?",
        PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst => "",
    }
}

fn format_reset_countdown(total_secs: u64) -> String {
    if total_secs < 60 {
        return "<1m".to_owned();
    }
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3_600;
    let mins = (total_secs % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins:02}m")
    } else {
        format!("{mins}m")
    }
}

fn format_reset_absolute(input: &MenuBarEvalInput<'_>) -> Option<String> {
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

    let reset_ts = input.resets_at_unix_secs.or_else(|| {
        input
            .resets_in_secs
            .map(|r| input.ref_now_unix_secs.saturating_add(r))
    })?;
    let away_secs = reset_ts.saturating_sub(input.ref_now_unix_secs);
    let shifted = i128::from(reset_ts) + i128::from(input.utc_offset_secs);
    let days = shifted.div_euclid(86_400);
    let sec_of_day = shifted.rem_euclid(86_400);
    let hour = sec_of_day / 3_600;
    let minute = (sec_of_day % 3_600) / 60;

    if away_secs > 86_400 {
        let wd_idx = usize::try_from((days + 4).rem_euclid(7)).unwrap_or(0);
        let wd = WEEKDAYS[wd_idx];
        Some(format!("{wd} {hour:02}:{minute:02}"))
    } else {
        Some(format!("{hour:02}:{minute:02}"))
    }
}

fn format_tokens_sparkline(samples: &[u64]) -> Option<String> {
    const SPARK_CHARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

    if samples.is_empty() {
        return None;
    }
    let start = samples.len().saturating_sub(8);
    let tail = &samples[start..];
    let max_val = tail.iter().copied().max().unwrap_or(0);
    if max_val == 0 {
        return Some(core::iter::repeat_n(SPARK_CHARS[0], tail.len()).collect());
    }
    let max_u128 = u128::from(max_val);
    let half = max_u128 / 2;
    let mut out = String::with_capacity(tail.len() * 3);
    for &sample in tail {
        let scaled = u128::from(sample).saturating_mul(7).saturating_add(half) / max_u128;
        let idx = usize::try_from(scaled.min(7)).unwrap_or(7);
        out.push(SPARK_CHARS[idx]);
    }
    Some(out)
}

fn render_token(input: &MenuBarEvalInput<'_>, token: MenuBarToken) -> Option<String> {
    match token {
        MenuBarToken::Pace => Some(format!(
            "{}%{}",
            input.used_percent,
            pace_marker_symbol(input.pace)
        )),
        MenuBarToken::ResetCountdown => crate::effective_resets_in_secs(
            input.resets_in_secs,
            input.resets_at_unix_secs,
            input.ref_now_unix_secs,
        )
        .map(format_reset_countdown),
        MenuBarToken::ResetAbsolute => format_reset_absolute(input),
        MenuBarToken::TokensSparkline => format_tokens_sparkline(input.sparkline_samples),
    }
}

/// Evaluates `rules` in order against `input` and formats the resulting menu-bar title.
#[must_use]
pub fn render_menu_bar_rules(input: &MenuBarEvalInput<'_>, rules: &[MenuBarLayoutRule]) -> String {
    let mut seen = [false; 4];
    let mut segments: Vec<String> = Vec::new();

    for rule in rules.iter().take(MAX_MENU_BAR_RULES) {
        let slot = rule.token.index();
        if seen[slot] {
            continue;
        }
        if !evaluate_predicate(input, rule.when) {
            continue;
        }
        if let Some(rendered) = render_token(input, rule.token)
            && !rendered.is_empty()
        {
            seen[slot] = true;
            segments.push(rendered);
        }
    }

    let mut out = segments.join(" · ");
    let mut anomalies: Vec<String> = Vec::new();
    if input.bottleneck_stale {
        anomalies.push("~".to_owned());
    }
    if input.degraded_count > 0 {
        anomalies.push(format!("!{}", input.degraded_count));
    }
    if input.other_attention > 0 {
        anomalies.push(format!("~{}", input.other_attention));
    }

    if !anomalies.is_empty() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&anomalies.join(" "));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_MENU_BAR_RULES, MenuBarEvalInput, MenuBarLayoutRule, MenuBarPredicate, MenuBarSeverity,
        MenuBarToken, default_menu_bar_rules, render_menu_bar_rules, sanitize_menu_bar_rules,
    };
    use crate::{PaceStatus, Ratio, days_since_epoch_to_ymd};

    fn burning_hot() -> PaceStatus {
        PaceStatus::BurningHot {
            overrun_ratio: Some(1.5),
            projected_exhaustion_secs: Some(3_600),
        }
    }

    fn on_pace() -> PaceStatus {
        PaceStatus::OnPace {
            headroom: Ratio::new(0.2).unwrap_or(Ratio::ZERO),
        }
    }

    fn base_input(pace: &PaceStatus) -> MenuBarEvalInput<'_> {
        MenuBarEvalInput {
            used_percent: 72,
            pace,
            resets_in_secs: Some(2_700),
            resets_at_unix_secs: None,
            ref_now_unix_secs: 1_765_000_000,
            utc_offset_secs: 0,
            sparkline_samples: &[10, 25, 50, 75, 100],
            degraded_count: 0,
            bottleneck_stale: false,
            other_attention: 0,
        }
    }

    #[test]
    fn renders_all_four_tokens_and_pace_markers() {
        let hot = burning_hot();
        let rules = [
            MenuBarLayoutRule {
                token: MenuBarToken::Pace,
                when: MenuBarPredicate::Always,
            },
            MenuBarLayoutRule {
                token: MenuBarToken::ResetCountdown,
                when: MenuBarPredicate::Always,
            },
            MenuBarLayoutRule {
                token: MenuBarToken::ResetAbsolute,
                when: MenuBarPredicate::Always,
            },
            MenuBarLayoutRule {
                token: MenuBarToken::TokensSparkline,
                when: MenuBarPredicate::Always,
            },
        ];
        // 1_765_000_000 = 2025-12-06 05:46:40 UTC; + 2700s (45m) = 06:31:40 UTC.
        let out = render_menu_bar_rules(&base_input(&hot), &rules);
        assert_eq!(out, "72% ▲ · 45m · 06:31 · ▂▃▅▆█");

        let ok = on_pace();
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    used_percent: 34,
                    ..base_input(&ok)
                },
                &[rules[0]],
            ),
            "34%"
        );

        let exhausted = PaceStatus::Exhausted;
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    used_percent: 100,
                    ..base_input(&exhausted)
                },
                &[rules[0]],
            ),
            "100% ×"
        );

        let unknown = PaceStatus::Unknown;
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    used_percent: 55,
                    resets_in_secs: None,
                    ..base_input(&unknown)
                },
                &rules,
            ),
            "55% ? · ▂▃▅▆█"
        );
    }

    #[test]
    fn evaluates_all_four_predicates_and_boundaries() {
        let hot = burning_hot();
        let ok = on_pace();
        let early = PaceStatus::EarlyBurst;
        let exhausted = PaceStatus::Exhausted;

        // WhenPaceAtLeast: BurningHot matches BurningHot, not Exhausted; Exhausted matches both; OnPace and EarlyBurst match neither.
        let hot_rule = [MenuBarLayoutRule {
            token: MenuBarToken::Pace,
            when: MenuBarPredicate::WhenPaceAtLeast {
                min_severity: MenuBarSeverity::BurningHot,
            },
        }];
        let exh_rule = [MenuBarLayoutRule {
            token: MenuBarToken::Pace,
            when: MenuBarPredicate::WhenPaceAtLeast {
                min_severity: MenuBarSeverity::Exhausted,
            },
        }];
        assert_eq!(render_menu_bar_rules(&base_input(&ok), &hot_rule), "");
        assert_eq!(render_menu_bar_rules(&base_input(&early), &hot_rule), "");
        assert_eq!(
            render_menu_bar_rules(
                &base_input(&early),
                &[MenuBarLayoutRule {
                    token: MenuBarToken::Pace,
                    when: MenuBarPredicate::Always,
                }],
            ),
            "72%"
        );
        assert_eq!(render_menu_bar_rules(&base_input(&hot), &hot_rule), "72% ▲");
        assert_eq!(render_menu_bar_rules(&base_input(&hot), &exh_rule), "");
        assert_eq!(
            render_menu_bar_rules(&base_input(&exhausted), &hot_rule),
            "72% ×"
        );
        assert_eq!(
            render_menu_bar_rules(&base_input(&exhausted), &exh_rule),
            "72% ×"
        );

        // WhenUsedAtLeast: exact boundary inclusive, clamps threshold > 100 to 100.
        let used_72 = [MenuBarLayoutRule {
            token: MenuBarToken::Pace,
            when: MenuBarPredicate::WhenUsedAtLeast {
                min_used_percent: 72,
            },
        }];
        let used_73 = [MenuBarLayoutRule {
            token: MenuBarToken::Pace,
            when: MenuBarPredicate::WhenUsedAtLeast {
                min_used_percent: 73,
            },
        }];
        let used_over_100 = [MenuBarLayoutRule {
            token: MenuBarToken::Pace,
            when: MenuBarPredicate::WhenUsedAtLeast {
                min_used_percent: 250,
            },
        }];
        assert_eq!(render_menu_bar_rules(&base_input(&ok), &used_72), "72%");
        assert_eq!(render_menu_bar_rules(&base_input(&ok), &used_73), "");
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    used_percent: 100,
                    ..base_input(&exhausted)
                },
                &used_over_100,
            ),
            "100% ×"
        );

        // WhenResetWithinSecs: inclusive boundary, None never matches.
        let reset_rule = [MenuBarLayoutRule {
            token: MenuBarToken::ResetCountdown,
            when: MenuBarPredicate::WhenResetWithinSecs { max_secs: 2_700 },
        }];
        assert_eq!(render_menu_bar_rules(&base_input(&ok), &reset_rule), "45m");
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    resets_in_secs: Some(2_701),
                    ..base_input(&ok)
                },
                &reset_rule,
            ),
            ""
        );
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    resets_in_secs: None,
                    ..base_input(&ok)
                },
                &reset_rule,
            ),
            ""
        );
    }

    #[test]
    fn formats_countdown_durations_and_absolute_offsets_and_weekdays() {
        let ok = on_pace();
        let countdown = [MenuBarLayoutRule {
            token: MenuBarToken::ResetCountdown,
            when: MenuBarPredicate::Always,
        }];
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    resets_in_secs: Some(42),
                    ..base_input(&ok)
                },
                &countdown,
            ),
            "<1m"
        );
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    resets_in_secs: Some(4_800),
                    ..base_input(&ok)
                },
                &countdown,
            ),
            "1h 20m"
        );
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    resets_in_secs: Some(183_600),
                    ..base_input(&ok)
                },
                &countdown,
            ),
            "2d 3h"
        );

        // Verify Unix epoch 1970-01-01 is Thursday (weekday 4) and negative offset wraps to Wed 19:00.
        assert_eq!(days_since_epoch_to_ymd(0), "1970-01-01");
        let absolute = [MenuBarLayoutRule {
            token: MenuBarToken::ResetAbsolute,
            when: MenuBarPredicate::Always,
        }];
        // > 86_400s away: ref_now = 0, resets_at = 2 * 86_400 (1970-01-03 00:00 UTC = Sat 00:00).
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    ref_now_unix_secs: 0,
                    resets_in_secs: Some(2 * 86_400),
                    resets_at_unix_secs: Some(2 * 86_400),
                    utc_offset_secs: 0,
                    ..base_input(&ok)
                },
                &absolute,
            ),
            "Sat 00:00"
        );
        // Same timestamp in UTC-5 (-18_000s) is Fri 19:00.
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    ref_now_unix_secs: 0,
                    resets_in_secs: Some(2 * 86_400),
                    resets_at_unix_secs: Some(2 * 86_400),
                    utc_offset_secs: -18_000,
                    ..base_input(&ok)
                },
                &absolute,
            ),
            "Fri 19:00"
        );
        // Positive offset UTC+5:30 (+19_800s) from 23:00 UTC wraps to next day 04:30.
        // 1970-01-01 00:00 + 23h = 82_800; ref_now = 80_000 (<= 86_400 away -> HH:MM).
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    ref_now_unix_secs: 80_000,
                    resets_in_secs: Some(2_800),
                    resets_at_unix_secs: Some(82_800),
                    utc_offset_secs: 19_800,
                    ..base_input(&ok)
                },
                &absolute,
            ),
            "04:30"
        );
        // Epoch day 0 at UTC-5 when > 24h from synthetic ref_now = 0 -> use day 4 = Mon 1970-01-05 00:00 UTC.
        assert_eq!(days_since_epoch_to_ymd(4), "1970-01-05");
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    ref_now_unix_secs: 0,
                    resets_in_secs: Some(4 * 86_400 + 9 * 3_600 + 15 * 60),
                    resets_at_unix_secs: None,
                    utc_offset_secs: 0,
                    ..base_input(&ok)
                },
                &absolute,
            ),
            "Mon 09:15"
        );
    }

    #[test]
    fn sparkline_scales_caps_to_eight_and_handles_zero_and_empty() {
        let ok = on_pace();
        let spark_rule = [MenuBarLayoutRule {
            token: MenuBarToken::TokensSparkline,
            when: MenuBarPredicate::Always,
        }];
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    sparkline_samples: &[],
                    ..base_input(&ok)
                },
                &spark_rule,
            ),
            ""
        );
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    sparkline_samples: &[0, 0, 0, 0],
                    ..base_input(&ok)
                },
                &spark_rule,
            ),
            "▁▁▁▁"
        );
        // 10 samples: only the 8 most recent (0..=7) are rendered.
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    sparkline_samples: &[99, 99, 0, 1, 2, 3, 4, 5, 6, 7],
                    ..base_input(&ok)
                },
                &spark_rule,
            ),
            "▁▂▃▄▅▆▇█"
        );
    }

    #[test]
    fn skips_duplicates_caps_max_rules_sanitizes_and_appends_anomalies() {
        let hot = burning_hot();
        // Rule 1 does not match; Rule 2 emits Pace; Rule 3 is duplicate Pace and skipped.
        let dup_rules = [
            MenuBarLayoutRule {
                token: MenuBarToken::Pace,
                when: MenuBarPredicate::WhenPaceAtLeast {
                    min_severity: MenuBarSeverity::Exhausted,
                },
            },
            MenuBarLayoutRule {
                token: MenuBarToken::Pace,
                when: MenuBarPredicate::WhenUsedAtLeast {
                    min_used_percent: 70,
                },
            },
            MenuBarLayoutRule {
                token: MenuBarToken::Pace,
                when: MenuBarPredicate::Always,
            },
        ];
        assert_eq!(
            render_menu_bar_rules(&base_input(&hot), &dup_rules),
            "72% ▲"
        );

        // Cap at MAX_MENU_BAR_RULES (9th rule is ignored).
        let mut nine_rules = vec![
            MenuBarLayoutRule {
                token: MenuBarToken::Pace,
                when: MenuBarPredicate::WhenUsedAtLeast {
                    min_used_percent: 99,
                },
            };
            MAX_MENU_BAR_RULES
        ];
        nine_rules.push(MenuBarLayoutRule {
            token: MenuBarToken::ResetCountdown,
            when: MenuBarPredicate::Always,
        });
        assert_eq!(render_menu_bar_rules(&base_input(&hot), &nine_rules), "");

        // sanitize_menu_bar_rules truncates to MAX_MENU_BAR_RULES and clamps min_used_percent.
        let mut raw = vec![
            MenuBarLayoutRule {
                token: MenuBarToken::Pace,
                when: MenuBarPredicate::WhenUsedAtLeast {
                    min_used_percent: 150,
                },
            };
            10
        ];
        raw[1] = MenuBarLayoutRule {
            token: MenuBarToken::ResetCountdown,
            when: MenuBarPredicate::WhenResetWithinSecs { max_secs: 600 },
        };
        let sanitized = sanitize_menu_bar_rules(raw);
        assert_eq!(sanitized.len(), MAX_MENU_BAR_RULES);
        assert_eq!(
            sanitized[0].when,
            MenuBarPredicate::WhenUsedAtLeast {
                min_used_percent: 100,
            }
        );
        assert_eq!(
            sanitized[1].when,
            MenuBarPredicate::WhenResetWithinSecs { max_secs: 600 }
        );
    }

    #[test]
    fn appends_anomaly_suffixes_with_and_without_segments() {
        let hot = burning_hot();
        let defaults = default_menu_bar_rules();
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    bottleneck_stale: true,
                    degraded_count: 1,
                    other_attention: 2,
                    ..base_input(&hot)
                },
                &defaults,
            ),
            "72% ▲ · 45m ~ !1 ~2"
        );
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    used_percent: 20,
                    resets_in_secs: Some(7_200),
                    bottleneck_stale: false,
                    degraded_count: 1,
                    other_attention: 2,
                    ..base_input(&on_pace())
                },
                &defaults,
            ),
            "!1 ~2"
        );
        assert_eq!(
            render_menu_bar_rules(
                &MenuBarEvalInput {
                    used_percent: 20,
                    resets_in_secs: Some(7_200),
                    bottleneck_stale: true,
                    degraded_count: 0,
                    other_attention: 0,
                    ..base_input(&on_pace())
                },
                &defaults,
            ),
            "~"
        );
    }
}
