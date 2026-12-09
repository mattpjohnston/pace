use crate::cache::{
    find_cached_entry, join_path, load_usage_cache, make_degraded, make_unconfigured,
    snapshot_from_cache,
};
use pace_core::{Clock, FileSystem, ProviderAdapter, ProviderId, ProviderSnapshot, SourceHealth};

/// Adapter for xAI Grok Ultra / Grok Build (shared 7-day weekly pool).
#[derive(Debug, Default, Clone, Copy)]
pub struct GrokUltraAdapter;

impl ProviderAdapter for GrokUltraAdapter {
    fn id(&self) -> ProviderId {
        ProviderId::GrokUltra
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

        let grok_dir = join_path(home, &[".grok"]);
        let exists = fs.exists(&grok_dir);
        let detected_path = exists.then_some(grok_dir);

        match load_usage_cache(fs) {
            Ok(Some(cache)) => {
                if let Some(entry) = find_cached_entry(&cache, self.id()) {
                    return snapshot_from_cache(self.id(), entry, detected_path, clock, None);
                }
            }
            Ok(None) => {}
            Err(err) => return make_degraded(self.id(), detected_path, &err),
        }

        if detected_path.is_some() {
            return make_unconfigured(
                self.id(),
                SourceHealth::DetectedNoApi,
                detected_path,
                "Grok CLI detected (~/.grok); Ultra shared weekly pool has no public quota endpoint — sync via ~/.cache/pace/usage.json",
            );
        }

        make_unconfigured(
            self.id(),
            SourceHealth::Missing,
            None,
            "Install Grok CLI (~/.grok) or add grok-ultra to ~/.cache/pace/usage.json",
        )
    }
}
