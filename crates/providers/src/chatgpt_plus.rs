use crate::cache::{
    find_cached_entry, join_path, load_usage_cache, make_degraded, make_unconfigured,
    snapshot_from_cache, static_label,
};
use pace_core::{
    AttributionSummary, Clock, FileSystem, NonEmptyLabel, ProviderAdapter, ProviderId,
    ProviderSnapshot, ProviderState, Ratio, SourceHealth, WindowDuration, WindowKind,
    pacing::make_quota_window,
};
use serde::Deserialize;

const CODEX_5H_PROMPT_ESTIMATE_CAP: u64 = 120;

/// Adapter for `OpenAI` `ChatGPT` Plus / Codex CLI.
#[derive(Debug, Default, Clone, Copy)]
pub struct ChatGptPlusAdapter;

#[derive(Debug, Deserialize)]
struct CodexHistoryLine {
    #[serde(default)]
    ts: Option<u64>,
    #[serde(default)]
    session_id: Option<String>,
}

fn summarize_codex_history(
    fs: &dyn FileSystem,
    codex_dir: &str,
    now_secs: u64,
) -> Result<(usize, usize), String> {
    let history_path = join_path(codex_dir, &["history.jsonl"]);
    if !fs.exists(&history_path) {
        return Ok((0, 0));
    }
    let raw = fs
        .read_to_string(&history_path)
        .map_err(|err| err.to_string())?;
    let mut total_recent = 0_usize;
    let mut bad_lines = 0_usize;
    let five_hours = WindowDuration::ROLLING_5H.as_secs();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<CodexHistoryLine>(trimmed) {
            Ok(item) => {
                let _ = item.session_id.as_deref();
                let in_window = item
                    .ts
                    .is_none_or(|ts| now_secs.saturating_sub(ts) <= five_hours);
                if in_window {
                    total_recent += 1;
                }
            }
            Err(_) => {
                bad_lines += 1;
            }
        }
    }

    Ok((total_recent, bad_lines))
}

impl ProviderAdapter for ChatGptPlusAdapter {
    fn id(&self) -> ProviderId {
        ProviderId::ChatGptPlus
    }

    fn probe(&self, fs: &dyn FileSystem, clock: &dyn Clock) -> ProviderSnapshot {
        let Some(home) = fs.home_dir() else {
            return make_unconfigured(
                self.id(),
                SourceHealth::Missing,
                None,
                "No HOME directory available",
            );
        };

        let codex_dir = join_path(home, &[".codex"]);
        let exists = fs.exists(&codex_dir);
        let detected_path = exists.then(|| codex_dir.clone());

        match load_usage_cache(fs) {
            Ok(Some(cache)) => {
                if let Some(entry) = find_cached_entry(&cache, self.id()) {
                    return snapshot_from_cache(self.id(), entry, detected_path, clock, None);
                }
            }
            Ok(None) => {}
            Err(err) => return make_degraded(self.id(), detected_path, &err),
        }

        if exists {
            match summarize_codex_history(fs, &codex_dir, clock.now_unix_secs()) {
                Ok((recent_prompts, bad_lines)) => {
                    if recent_prompts > 0 {
                        let used = Ratio::from_parts(
                            u64::try_from(recent_prompts).unwrap_or(u64::MAX),
                            CODEX_5H_PROMPT_ESTIMATE_CAP,
                        )
                        .unwrap_or(Ratio::ZERO);
                        let elapsed = Ratio::from_parts(1, 2).unwrap_or(Ratio::ZERO);

                        return ProviderSnapshot {
                            id: self.id(),
                            display_name: static_label(self.id().display_name()),
                            short_code: static_label(self.id().short_code()),
                            source_health: SourceHealth::LiveLocal,
                            detected_path,
                            state: ProviderState::Active {
                                plan_label: static_label("ChatGPT Plus (Local Est.)"),
                                windows: vec![make_quota_window(
                                    WindowKind::Rolling5h,
                                    used,
                                    elapsed,
                                    WindowDuration::ROLLING_5H,
                                    None,
                                    None,
                                )],
                                sparkline: vec![
                                    used.percent_rounded().saturating_div(3),
                                    used.percent_rounded(),
                                ],
                                top_attribution: NonEmptyLabel::new("codex-cli").ok().map(|m| {
                                    AttributionSummary {
                                        top_project: static_label("local-workspace"),
                                        top_model: m,
                                        cache_hit_ratio: None,
                                    }
                                }),
                            },
                        };
                    }

                    if bad_lines > 0 {
                        return make_degraded(
                            self.id(),
                            detected_path,
                            "Unable to parse ~/.codex/history.jsonl",
                        );
                    }

                    return make_unconfigured(
                        self.id(),
                        SourceHealth::DetectedNoApi,
                        detected_path,
                        "Codex CLI detected (~/.codex); awaiting session activity or pace cache",
                    );
                }
                Err(err) => return make_degraded(self.id(), detected_path, &err),
            }
        }

        make_unconfigured(
            self.id(),
            SourceHealth::Missing,
            None,
            "Install Codex CLI (~/.codex) or add chatgpt-plus to ~/.cache/pace/usage.json",
        )
    }
}
