use pace_core::{PaceStatus, ProviderId, ProviderState, SourceHealth};
use pace_providers::probe_fixture_dir;
use std::error::Error;
use std::path::PathBuf;

fn fixture_path(name: &str) -> String {
    let mut pb = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    pb.push("tests");
    pb.push("fixtures");
    pb.push(name);
    pb.to_string_lossy().into_owned()
}

#[test]
fn full_active_fixture_loads_all_five_tier1_providers_and_bottleneck() -> Result<(), Box<dyn Error>>
{
    let dir = fixture_path("full_active");
    let snapshot = probe_fixture_dir(&dir, 1_765_000_000);

    assert_eq!(snapshot.total_providers, 5);
    assert_eq!(snapshot.active_count, 5);

    let bottleneck = snapshot
        .bottleneck
        .as_ref()
        .ok_or("expected active bottleneck")?;
    assert_eq!(bottleneck.provider_id, ProviderId::ClaudePro);
    assert_eq!(bottleneck.used_percent, 72);
    assert!(matches!(bottleneck.pace, PaceStatus::BurningHot { .. }));

    let claude = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::ClaudePro)
        .ok_or("missing ClaudePro")?;
    assert!(matches!(claude.state, ProviderState::Active { .. }));
    if let ProviderState::Active {
        top_attribution, ..
    } = &claude.state
    {
        let attr = top_attribution
            .as_ref()
            .ok_or("expected Claude attribution from JSONL")?;
        assert_eq!(attr.top_project.as_str(), "pace");
        assert_eq!(attr.top_model.as_str(), "claude-sonnet-4-6");
        assert!(attr.cache_hit_ratio.is_some());
    }

    let json = serde_json::to_string(&snapshot)?;
    for forbidden in ["sk-ant-", "Bearer ", "AIza", "xai-", "gho_"] {
        assert!(
            !json.contains(forbidden),
            "unexpected token pattern {forbidden}"
        );
    }
    Ok(())
}

#[test]
fn empty_home_returns_five_unconfigured_providers_cleanly() {
    let dir = fixture_path("empty_home");
    let snapshot = probe_fixture_dir(&dir, 1_765_000_000);

    assert_eq!(snapshot.total_providers, 5);
    assert_eq!(snapshot.active_count, 0);
    assert!(snapshot.bottleneck.is_none());
    for p in &snapshot.providers {
        assert_eq!(p.source_health, SourceHealth::Missing);
        assert!(matches!(p.state, ProviderState::Unconfigured { .. }));
    }
}

#[test]
fn corrupt_home_never_panics_and_marks_degraded() {
    let dir = fixture_path("corrupt_home");
    let snapshot = probe_fixture_dir(&dir, 1_765_000_000);

    assert_eq!(snapshot.total_providers, 5);
    assert_eq!(snapshot.active_count, 0);
    for p in &snapshot.providers {
        assert_eq!(p.source_health, SourceHealth::ParseError);
        assert!(matches!(p.state, ProviderState::Degraded { .. }));
    }
}
