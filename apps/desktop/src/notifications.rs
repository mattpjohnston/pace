use pace_core::{
    DashboardSnapshot, MAX_RESET_RECEIPTS, RESET_BOUNDARY_JITTER_SECS,
    RESET_NOTIFICATIONS_SCHEMA_VERSION, ResetNotificationEvent, ResetNotificationState,
    WindowIdentityKey, evaluate_reset_notifications, record_receipt,
};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

const RECEIPTS_FILENAME: &str = "reset-notifications.json";
const DISPATCH_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_WAIT_STEP: Duration = Duration::from_millis(25);
const MAX_SESSION_SUPPRESSED: usize = 256;

#[cfg(any(target_os = "windows", test))]
const WINDOWS_TOAST_SCRIPT: &str = "\
$ErrorActionPreference = 'Stop'
$title = [System.Security.SecurityElement]::Escape($env:PACE_NOTIFY_TITLE)
$body = [System.Security.SecurityElement]::Escape($env:PACE_NOTIFY_BODY)
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument
$xml.LoadXml(\"<toast><visual><binding template='ToastGeneric'><text>$title</text><text>$body</text></binding></visual></toast>\")
$toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('pace').Show($toast)";

pub(super) trait NotificationDispatcher: Send + Sync {
    fn send(&self, event: &ResetNotificationEvent) -> Result<(), String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NotificationCommandSpec {
    program: &'static str,
    args: Vec<String>,
    env: Vec<(&'static str, String)>,
}

#[cfg(any(target_os = "macos", test))]
fn build_macos_command_spec(event: &ResetNotificationEvent) -> NotificationCommandSpec {
    NotificationCommandSpec {
        program: "/usr/bin/osascript",
        args: vec![
            "-e".to_owned(),
            "on run argv".to_owned(),
            "-e".to_owned(),
            "display notification (item 2 of argv) with title (item 1 of argv)".to_owned(),
            "-e".to_owned(),
            "end run".to_owned(),
            "--".to_owned(),
            event.title.clone(),
            event.body.clone(),
        ],
        env: Vec::new(),
    }
}

#[cfg(any(target_os = "linux", test))]
fn build_linux_command_spec(event: &ResetNotificationEvent) -> NotificationCommandSpec {
    NotificationCommandSpec {
        program: "notify-send",
        args: vec![
            "--app-name=pace".to_owned(),
            "--".to_owned(),
            event.title.clone(),
            event.body.clone(),
        ],
        env: Vec::new(),
    }
}

#[cfg(any(target_os = "windows", test))]
fn build_windows_command_spec(event: &ResetNotificationEvent) -> NotificationCommandSpec {
    NotificationCommandSpec {
        program: "powershell.exe",
        args: vec![
            "-NoProfile".to_owned(),
            "-NonInteractive".to_owned(),
            "-ExecutionPolicy".to_owned(),
            "Bypass".to_owned(),
            "-Command".to_owned(),
            WINDOWS_TOAST_SCRIPT.to_owned(),
        ],
        env: vec![
            ("PACE_NOTIFY_TITLE", event.title.clone()),
            ("PACE_NOTIFY_BODY", event.body.clone()),
        ],
    }
}

fn run_command_with_timeout(
    spec: &NotificationCommandSpec,
    timeout: Duration,
) -> Result<(), String> {
    let mut cmd = Command::new(spec.program);
    cmd.args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, value) in &spec.env {
        cmd.env(key, value);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to launch {}: {err}", spec.program))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("{} exited with status {status}", spec.program))
                };
            }
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{} timed out after {:?}", spec.program, timeout));
                }
                thread::sleep(POLL_WAIT_STEP);
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed waiting for {}: {err}", spec.program));
            }
        }
    }
}

pub(super) struct OsNotificationDispatcher;

impl NotificationDispatcher for OsNotificationDispatcher {
    fn send(&self, event: &ResetNotificationEvent) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        let spec = build_macos_command_spec(event);
        #[cfg(target_os = "linux")]
        let spec = build_linux_command_spec(event);
        #[cfg(target_os = "windows")]
        let spec = build_windows_command_spec(event);
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            let _ = event;
            return Err("desktop notifications are unsupported on this platform".to_owned());
        }
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        run_command_with_timeout(&spec, DISPATCH_TIMEOUT)
    }
}

fn read_state_from_disk(path: &Path) -> ResetNotificationState {
    let Ok(raw) = fs::read_to_string(path) else {
        return ResetNotificationState::default();
    };
    let Ok(mut state) = serde_json::from_str::<ResetNotificationState>(&raw) else {
        return ResetNotificationState::default();
    };
    if state.schema_version != RESET_NOTIFICATIONS_SCHEMA_VERSION {
        return ResetNotificationState::default();
    }
    while state.receipts.len() > MAX_RESET_RECEIPTS {
        if let Some((oldest_idx, _)) = state
            .receipts
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| (entry.notified_at_unix_secs, entry.reset_at_unix_secs))
        {
            state.receipts.remove(oldest_idx);
        } else {
            break;
        }
    }
    state
}

fn persist_state_atomic(path: &Path, state: &ResetNotificationState) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "missing reset-notifications parent directory".to_owned())?;
    fs::create_dir_all(parent)
        .map_err(|err| format!("failed to create notification state dir: {err}"))?;
    let json = serde_json::to_string_pretty(state)
        .map_err(|err| format!("failed to serialize notification state: {err}"))?;
    let mut tmp = NamedTempFile::new_in(parent)
        .map_err(|err| format!("failed to create temp notification file: {err}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("failed to set 0600 permissions on notification file: {err}"))?;
    }
    tmp.write_all(json.as_bytes())
        .map_err(|err| format!("failed to write notification state: {err}"))?;
    tmp.flush()
        .map_err(|err| format!("failed to flush notification state: {err}"))?;
    tmp.as_file()
        .sync_all()
        .map_err(|err| format!("failed to sync temp notification file: {err}"))?;
    tmp.persist(path)
        .map_err(|err| format!("failed to persist notification state: {err}"))?;
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn matches_key_within_jitter(
    entries: &[(WindowIdentityKey, u64)],
    key: &WindowIdentityKey,
    reset_at_unix_secs: u64,
) -> bool {
    entries.iter().any(|(entry_key, entry_reset)| {
        *entry_key == *key && entry_reset.abs_diff(reset_at_unix_secs) <= RESET_BOUNDARY_JITTER_SECS
    })
}

struct ManagerInner {
    state: ResetNotificationState,
    in_flight: Vec<(WindowIdentityKey, u64)>,
    session_suppressed: Vec<(WindowIdentityKey, u64)>,
    last_evaluated_at: Option<u64>,
}

pub(super) struct ResetNotificationManager {
    path: PathBuf,
    inner: Mutex<ManagerInner>,
}

impl ResetNotificationManager {
    pub(super) fn load_or_default(app_data_dir: &Path) -> Self {
        let path = app_data_dir.join(RECEIPTS_FILENAME);
        let state = read_state_from_disk(&path);
        Self {
            path,
            inner: Mutex::new(ManagerInner {
                state,
                in_flight: Vec::new(),
                session_suppressed: Vec::new(),
                last_evaluated_at: None,
            }),
        }
    }

    pub(super) fn evaluate_and_persist(
        &self,
        snapshot: &DashboardSnapshot,
        now_secs: u64,
        notify_enabled: bool,
    ) -> Vec<ResetNotificationEvent> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.last_evaluated_at.is_some_and(|last| now_secs < last) {
            return Vec::new();
        }
        inner.last_evaluated_at = Some(now_secs);

        let before = inner.state.clone();
        let candidates = evaluate_reset_notifications(&mut inner.state, snapshot, now_secs);
        if inner.state != before {
            let _ = persist_state_atomic(&self.path, &inner.state);
        }

        if !notify_enabled || candidates.is_empty() {
            return Vec::new();
        }

        let mut pending = Vec::new();
        for event in candidates {
            let key = event.receipt.identity_key();
            let reset_at = event.receipt.reset_at_unix_secs;
            if matches_key_within_jitter(&inner.session_suppressed, &key, reset_at)
                || matches_key_within_jitter(&inner.in_flight, &key, reset_at)
            {
                continue;
            }
            inner.in_flight.push((key, reset_at));
            pending.push(event);
        }
        drop(inner);
        pending
    }

    pub(super) fn dispatch_and_finalize(
        &self,
        events: Vec<ResetNotificationEvent>,
        dispatcher: &dyn NotificationDispatcher,
    ) -> usize {
        let mut delivered = 0_usize;
        for event in events {
            let result = dispatcher.send(&event);
            let key = event.receipt.identity_key();
            let reset_at = event.receipt.reset_at_unix_secs;

            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(idx) = inner
                .in_flight
                .iter()
                .position(|(in_key, in_reset)| *in_key == key && *in_reset == reset_at)
            {
                inner.in_flight.swap_remove(idx);
            }
            if result.is_ok() {
                record_receipt(&mut inner.state, event.receipt);
                let _ = persist_state_atomic(&self.path, &inner.state);
                delivered = delivered.saturating_add(1);
            } else if !matches_key_within_jitter(&inner.session_suppressed, &key, reset_at) {
                inner.session_suppressed.push((key, reset_at));
                if inner.session_suppressed.len() > MAX_SESSION_SUPPRESSED {
                    let excess = inner.session_suppressed.len() - MAX_SESSION_SUPPRESSED;
                    inner.session_suppressed.drain(0..excess);
                }
            }
            drop(inner);
        }
        delivered
    }
}

#[cfg(test)]
mod tests {
    use super::{
        NotificationDispatcher, RECEIPTS_FILENAME, ResetNotificationManager,
        build_linux_command_spec, build_macos_command_spec, build_windows_command_spec,
    };
    use pace_core::{
        DashboardSnapshot, LimitResetNotificationReceipt, NonEmptyLabel, ProviderId,
        ProviderSnapshot, ProviderState, QuotaWindow, Ratio, ResetNotificationEvent,
        ResetNotificationState, SourceHealth, WindowDuration, WindowKind, build_dashboard,
        make_quota_window,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread;

    fn label(s: &str) -> NonEmptyLabel {
        NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback())
    }

    fn ratio(v: f64) -> Ratio {
        Ratio::new(v).unwrap_or(Ratio::ZERO)
    }

    fn active_window(used: f64, elapsed: f64, resets_at: u64, observed_at: u64) -> QuotaWindow {
        make_quota_window(
            WindowKind::Rolling5h,
            None,
            ratio(used),
            Some(ratio(elapsed)),
            WindowDuration::ROLLING_5H,
            Some(observed_at),
            None,
            None,
        )
        .with_resets_at(Some(resets_at))
    }

    fn claude_snapshot(now: u64, used: f64, elapsed: f64, resets_at: u64) -> DashboardSnapshot {
        build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: label("Claude Pro"),
                short_code: label("Claude"),
                account_label: Some(label("Personal")),
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: label("Claude Pro"),
                    windows: vec![active_window(used, elapsed, resets_at, now)],
                    sparkline: vec![],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        )
    }

    struct RecordingDispatcher {
        events: Mutex<Vec<ResetNotificationEvent>>,
        fail: bool,
        calls: AtomicUsize,
    }

    impl RecordingDispatcher {
        fn succeeding() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
                fail: false,
                calls: AtomicUsize::new(0),
            }
        }

        fn failing() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
                fail: true,
                calls: AtomicUsize::new(0),
            }
        }
    }

    impl NotificationDispatcher for RecordingDispatcher {
        fn send(&self, event: &ResetNotificationEvent) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            if self.fail {
                return Err("mock dispatcher unavailable".to_owned());
            }
            let mut guard = self
                .events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.push(event.clone());
            drop(guard);
            Ok(())
        }
    }

    fn evaluate_and_dispatch(
        mgr: &ResetNotificationManager,
        snapshot: &DashboardSnapshot,
        now_secs: u64,
        notify_enabled: bool,
        dispatcher: &dyn NotificationDispatcher,
    ) -> usize {
        let events = mgr.evaluate_and_persist(snapshot, now_secs, notify_enabled);
        if events.is_empty() {
            return 0;
        }
        mgr.dispatch_and_finalize(events, dispatcher)
    }

    #[test]
    fn persists_atomically_with_0600_recovers_corrupt_json_and_dedups_across_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let state_path = tmp.path().join(RECEIPTS_FILENAME);

        // Corrupt JSON recovers safely to clean default state.
        std::fs::write(&state_path, "{corrupt-json")?;
        let mgr = ResetNotificationManager::load_or_default(tmp.path());
        let dispatcher = RecordingDispatcher::succeeding();

        // Cold start seeds constrained window without emitting.
        assert_eq!(
            evaluate_and_dispatch(
                &mgr,
                &claude_snapshot(1_000, 0.90, 0.50, 2_000),
                1_000,
                true,
                &dispatcher,
            ),
            0
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&state_path)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Passing reset boundary dispatches once and writes receipt.
        assert_eq!(
            evaluate_and_dispatch(
                &mgr,
                &claude_snapshot(2_050, 0.0, 0.01, 20_050),
                2_050,
                true,
                &dispatcher,
            ),
            1
        );
        assert_eq!(dispatcher.calls.load(Ordering::Acquire), 1);

        // Reload after restart preserves receipt and prevents duplicate delivery even if tracked rolls back.
        let persisted_raw = std::fs::read_to_string(&state_path)?;
        let mut persisted: ResetNotificationState = serde_json::from_str(&persisted_raw)?;
        assert_eq!(persisted.receipts.len(), 1);
        persisted.tracked = vec![pace_core::TrackedResetWindow {
            key: persisted.receipts[0].identity_key(),
            provider_short: None,
            resets_at_unix_secs: 2_020,
            last_used_percent: 90,
            was_constrained: true,
        }];
        std::fs::write(&state_path, serde_json::to_string_pretty(&persisted)?)?;

        let restarted = ResetNotificationManager::load_or_default(tmp.path());
        assert_eq!(
            evaluate_and_dispatch(
                &restarted,
                &claude_snapshot(2_100, 0.0, 0.02, 20_050),
                2_100,
                true,
                &dispatcher,
            ),
            0
        );
        assert_eq!(dispatcher.calls.load(Ordering::Acquire), 1);

        // Wrong schema version falls back safely to defaults.
        std::fs::write(
            &state_path,
            r#"{"schema_version":999,"tracked":[],"receipts":[]}"#,
        )?;
        let wrong_schema = ResetNotificationManager::load_or_default(tmp.path());
        assert_eq!(
            evaluate_and_dispatch(
                &wrong_schema,
                &claude_snapshot(3_000, 0.90, 0.50, 4_000),
                3_000,
                true,
                &dispatcher,
            ),
            0
        );
        Ok(())
    }

    #[test]
    fn failed_dispatch_does_not_persist_receipt_and_suppresses_session_spam()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let state_path = tmp.path().join(RECEIPTS_FILENAME);
        let mgr = ResetNotificationManager::load_or_default(tmp.path());
        let failing = RecordingDispatcher::failing();

        assert_eq!(
            evaluate_and_dispatch(
                &mgr,
                &claude_snapshot(1_000, 0.95, 0.50, 2_000),
                1_000,
                true,
                &failing,
            ),
            0
        );
        assert_eq!(
            evaluate_and_dispatch(
                &mgr,
                &claude_snapshot(2_050, 0.0, 0.01, 20_050),
                2_050,
                true,
                &failing,
            ),
            0
        );
        assert_eq!(failing.calls.load(Ordering::Acquire), 1);

        // No permanent receipt persisted after delivery failure.
        let disk: ResetNotificationState =
            serde_json::from_str(&std::fs::read_to_string(&state_path)?)?;
        assert_eq!(disk.receipts, Vec::new());

        // Even if the same cycle is re-injected into tracked during the same session, session suppression prevents repeat spam.
        {
            let mut inner = mgr
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.state.tracked = vec![pace_core::TrackedResetWindow {
                key: pace_core::WindowIdentityKey {
                    provider_id: ProviderId::ClaudePro,
                    account_label: Some("Personal".to_owned()),
                    window_kind: WindowKind::Rolling5h,
                    pool_label: None,
                },
                provider_short: None,
                resets_at_unix_secs: 2_015,
                last_used_percent: 95,
                was_constrained: true,
            }];
            drop(inner);
        }
        assert_eq!(
            evaluate_and_dispatch(
                &mgr,
                &claude_snapshot(2_080, 0.0, 0.02, 20_050),
                2_080,
                true,
                &failing,
            ),
            0
        );
        assert_eq!(failing.calls.load(Ordering::Acquire), 1);
        Ok(())
    }

    #[test]
    fn toggling_notify_disabled_across_reset_advances_tracked_without_stale_fire_on_reenable()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let state_path = tmp.path().join(RECEIPTS_FILENAME);
        let mgr = ResetNotificationManager::load_or_default(tmp.path());
        let dispatcher = RecordingDispatcher::succeeding();

        // Constrained window tracked while notifications are enabled.
        assert_eq!(
            mgr.evaluate_and_persist(&claude_snapshot(1_000, 0.92, 0.50, 2_000), 1_000, true),
            Vec::new()
        );

        // Notifications toggled off across the reset boundary: state.tracked advances without dispatching or writing receipts.
        assert_eq!(
            mgr.evaluate_and_persist(&claude_snapshot(2_050, 0.0, 0.01, 20_050), 2_050, false),
            Vec::new()
        );
        let disk: ResetNotificationState =
            serde_json::from_str(&std::fs::read_to_string(&state_path)?)?;
        assert_eq!(disk.receipts, Vec::new());
        assert_eq!(disk.tracked.len(), 1);
        assert_eq!(disk.tracked[0].resets_at_unix_secs, 20_050);
        assert!(!disk.tracked[0].was_constrained);

        // Re-enabled after reset: emits zero stale notifications.
        assert_eq!(
            evaluate_and_dispatch(
                &mgr,
                &claude_snapshot(2_100, 0.05, 0.02, 20_050),
                2_100,
                true,
                &dispatcher,
            ),
            0
        );
        assert_eq!(dispatcher.calls.load(Ordering::Acquire), 0);
        Ok(())
    }

    struct BlockingDispatcher {
        gate: Mutex<(bool, bool)>,
        cv: Condvar,
        calls: AtomicUsize,
    }

    impl BlockingDispatcher {
        const fn new() -> Self {
            Self {
                gate: Mutex::new((false, false)),
                cv: Condvar::new(),
                calls: AtomicUsize::new(0),
            }
        }

        fn wait_until_entered(&self) {
            let mut guard = self
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !guard.0 {
                guard = self
                    .cv
                    .wait(guard)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            drop(guard);
        }

        fn release(&self) {
            let mut guard = self
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.1 = true;
            drop(guard);
            self.cv.notify_all();
        }
    }

    impl NotificationDispatcher for BlockingDispatcher {
        fn send(&self, _event: &ResetNotificationEvent) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            let mut guard = self
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.0 = true;
            self.cv.notify_all();
            while !guard.1 {
                guard = self
                    .cv
                    .wait(guard)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            drop(guard);
            Ok(())
        }
    }

    #[test]
    fn in_flight_reservation_prevents_duplicate_emission_and_monotonic_clock_blocks_regression()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let mgr = Arc::new(ResetNotificationManager::load_or_default(tmp.path()));
        let dispatcher = Arc::new(BlockingDispatcher::new());

        assert_eq!(
            mgr.evaluate_and_persist(&claude_snapshot(1_000, 0.95, 0.50, 2_000), 1_000, true),
            Vec::new()
        );

        let events =
            mgr.evaluate_and_persist(&claude_snapshot(2_050, 0.0, 0.01, 20_050), 2_050, true);
        assert_eq!(events.len(), 1);

        // Spawn OS delivery on a background thread that blocks inside dispatcher.send.
        let dispatch_mgr = Arc::clone(&mgr);
        let dispatch_sink = Arc::clone(&dispatcher);
        let handle =
            thread::spawn(move || dispatch_mgr.dispatch_and_finalize(events, &*dispatch_sink));
        dispatcher.wait_until_entered();

        // While delivery is in-flight, an out-of-order older poll is ignored and cannot regress tracked state.
        assert_eq!(
            mgr.evaluate_and_persist(&claude_snapshot(1_500, 0.95, 0.70, 2_000), 1_500, true),
            Vec::new()
        );
        {
            let inner = mgr
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(inner.state.tracked.len(), 1);
            assert_eq!(inner.state.tracked[0].resets_at_unix_secs, 20_050);
            drop(inner);
        }

        // Even if the same cycle re-appears within jitter while delivery is still in-flight, reservation suppresses duplicates.
        {
            let mut inner = mgr
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.state.tracked = vec![pace_core::TrackedResetWindow {
                key: pace_core::WindowIdentityKey {
                    provider_id: ProviderId::ClaudePro,
                    account_label: Some("Personal".to_owned()),
                    window_kind: WindowKind::Rolling5h,
                    pool_label: None,
                },
                provider_short: None,
                resets_at_unix_secs: 2_020,
                last_used_percent: 95,
                was_constrained: true,
            }];
            drop(inner);
        }
        assert_eq!(
            mgr.evaluate_and_persist(&claude_snapshot(2_060, 0.0, 0.02, 20_050), 2_060, true),
            Vec::new()
        );

        // Complete delivery and verify receipt was persisted and in_flight was cleared.
        dispatcher.release();
        let delivered = handle
            .join()
            .map_err(|_| "dispatch thread panicked".to_owned())?;
        assert_eq!(delivered, 1);
        assert_eq!(dispatcher.calls.load(Ordering::Acquire), 1);
        {
            let inner = mgr
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(inner.in_flight, Vec::new());
            assert_eq!(inner.state.receipts.len(), 1);
            drop(inner);
        }
        Ok(())
    }

    #[test]
    fn os_command_specs_pass_untrusted_text_via_argv_or_env_without_interpolation() {
        let hostile_title = "Claude \"$(rm -rf /)\" '; calc.exe; <tag>&";
        let hostile_body = "5h (`id`) \"' & <xml> $env:PATH";
        let event = ResetNotificationEvent {
            receipt: LimitResetNotificationReceipt {
                provider_id: ProviderId::ClaudePro,
                account_label: Some("Personal".to_owned()),
                window_kind: WindowKind::Rolling5h,
                pool_label: None,
                reset_at_unix_secs: 2_000,
                notified_at_unix_secs: 2_001,
            },
            title: hostile_title.to_owned(),
            body: hostile_body.to_owned(),
        };

        let mac = build_macos_command_spec(&event);
        assert_eq!(mac.program, "/usr/bin/osascript");
        assert_eq!(
            mac.args,
            vec![
                "-e",
                "on run argv",
                "-e",
                "display notification (item 2 of argv) with title (item 1 of argv)",
                "-e",
                "end run",
                "--",
                hostile_title,
                hostile_body,
            ]
        );
        // Script arguments before `--` never contain title or body.
        for script_arg in &mac.args[..7] {
            assert!(!script_arg.contains(hostile_title));
            assert!(!script_arg.contains(hostile_body));
        }

        let linux = build_linux_command_spec(&event);
        assert_eq!(linux.program, "notify-send");
        assert_eq!(
            linux.args,
            vec!["--app-name=pace", "--", hostile_title, hostile_body]
        );

        let win = build_windows_command_spec(&event);
        assert_eq!(win.program, "powershell.exe");
        assert!(win.args.iter().all(|arg| !arg.contains(hostile_title)));
        assert!(win.args.iter().all(|arg| !arg.contains(hostile_body)));
        assert!(win.args.iter().any(|arg| arg.contains("PACE_NOTIFY_TITLE")));
        assert!(win.args.iter().any(|arg| arg.contains("PACE_NOTIFY_BODY")));
        assert!(
            win.args
                .iter()
                .any(|arg| arg.contains("[System.Security.SecurityElement]::Escape"))
        );
        assert_eq!(
            win.env,
            vec![
                ("PACE_NOTIFY_TITLE", hostile_title.to_owned()),
                ("PACE_NOTIFY_BODY", hostile_body.to_owned()),
            ]
        );
    }
}
