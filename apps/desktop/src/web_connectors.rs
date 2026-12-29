use pace_core::{Clock, FileSystem as _, ProviderId};
use pace_providers::RealFileSystem;
use pace_providers::SystemClock;
use pace_providers::setup::{WebConnectorState, WebConnectorStatus};
use pace_providers::web_parsers::{
    MAX_WEB_PAYLOAD_BYTES, ParsedWebPayload, parse_web_provider_payload,
};
use pace_providers::web_telemetry::{
    WEB_CONNECTOR_PROVIDERS, WebAttentionKind, WebConnectorAttention, remove_web_telemetry,
    write_web_connector_attention_atomic, write_web_telemetry_atomic,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tauri::webview::{NewWindowResponse, PageLoadEvent, WebviewWindowBuilder};
use tauri::{Emitter, Manager, Url, WebviewUrl, WindowEvent};
use tempfile::NamedTempFile;

const TELEMETRY_TITLE_PREFIX: &str = "__PACE_TELEMETRY__:";
const DISK_STATE_SCHEMA_VERSION: u32 = 1;
const BACKGROUND_SYNC_INTERVAL: Duration = Duration::from_secs(300);
const BACKGROUND_PROVIDER_SPACING: Duration = Duration::from_secs(20);
const BACKGROUND_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(15);
const INTERACTIVE_POLL_INTERVAL: Duration = Duration::from_secs(4);
const CONNECT_INITIAL_DELAY: Duration = Duration::from_secs(25);
const DELETE_RETRY_BACKOFF_MS: [u64; 3] = [150, 300, 600];
#[cfg(any(target_vendor = "apple", windows))]
const PROFILE_RETRY_BACKOFF_MS: [u64; 4] = [150, 300, 600, 1_000];

/// Static configuration for one isolated provider `WebView` connector.
#[derive(Debug, Clone, Copy)]
struct WebConnectorSpec {
    site_label: &'static str,
    window_label: &'static str,
    window_title: &'static str,
    profile_id: [u8; 16],
    start_url: &'static str,
    target_hosts: &'static [&'static str],
    /// First-party and primary identity-provider hosts permitted to open OAuth popups and navigate top-level.
    allowed_auth_hosts: &'static [&'static str],
    /// Narrow verification/IdP-asset hosts permitted for subframes inside OAuth popups (Wry's URL-only `on_navigation` fires for subframes too).
    allowed_popup_verification_hosts: &'static [&'static str],
    /// Additional verification/payment-fraud hosts permitted only inside primary window navigation.
    allowed_embedded_hosts: &'static [&'static str],
}

const CLAUDE_SPEC: WebConnectorSpec = WebConnectorSpec {
    site_label: "claude.ai",
    window_label: "web-connect-claude-pro",
    window_title: "Sign in to Claude — pace",
    profile_id: [
        0x70, 0x61, 0x63, 0x65, 0x2d, 0x77, 0x65, 0x62, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01,
    ],
    start_url: "https://claude.ai/settings/usage",
    target_hosts: &["claude.ai"],
    allowed_auth_hosts: &[
        "claude.ai",
        "claude.com",
        "anthropic.com",
        "accounts.google.com",
        "accounts.youtube.com",
        "consent.google.com",
        "login.microsoftonline.com",
        "login.live.com",
        "appleid.apple.com",
        "idmsa.apple.com",
    ],
    allowed_popup_verification_hosts: &[
        "apis.google.com",
        "gds.google.com",
        "ogs.google.com",
        "gstatic.com",
        "googleusercontent.com",
        "recaptcha.net",
        "hcaptcha.com",
        "msftauth.net",
        "msauth.net",
        "cdn-apple.com",
    ],
    allowed_embedded_hosts: &[
        "challenges.cloudflare.com",
        "cloudflareinsights.com",
        "arkoselabs.com",
        "funcaptcha.com",
        "js.stripe.com",
        "m.stripe.network",
    ],
};

const CHATGPT_SPEC: WebConnectorSpec = WebConnectorSpec {
    site_label: "chatgpt.com",
    window_label: "web-connect-chatgpt-plus",
    window_title: "Sign in to ChatGPT — pace",
    profile_id: [
        0x70, 0x61, 0x63, 0x65, 0x2d, 0x77, 0x65, 0x62, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x02,
    ],
    start_url: "https://chatgpt.com/",
    target_hosts: &["chatgpt.com"],
    allowed_auth_hosts: &[
        "chatgpt.com",
        "openai.com",
        "auth.openai.com",
        "auth0.openai.com",
        "accounts.google.com",
        "accounts.youtube.com",
        "consent.google.com",
        "login.microsoftonline.com",
        "login.live.com",
        "appleid.apple.com",
        "idmsa.apple.com",
    ],
    allowed_popup_verification_hosts: &[
        "apis.google.com",
        "gds.google.com",
        "ogs.google.com",
        "gstatic.com",
        "googleusercontent.com",
        "recaptcha.net",
        "hcaptcha.com",
        "msftauth.net",
        "msauth.net",
        "cdn-apple.com",
    ],
    allowed_embedded_hosts: &[
        "challenges.cloudflare.com",
        "cloudflareinsights.com",
        "arkoselabs.com",
        "funcaptcha.com",
    ],
};

const GROK_SPEC: WebConnectorSpec = WebConnectorSpec {
    site_label: "grok.com",
    window_label: "web-connect-grok-ultra",
    window_title: "Sign in to Grok — pace",
    profile_id: [
        0x70, 0x61, 0x63, 0x65, 0x2d, 0x77, 0x65, 0x62, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x03,
    ],
    start_url: "https://grok.com/",
    target_hosts: &["grok.com"],
    allowed_auth_hosts: &[
        "grok.com",
        "accounts.x.ai",
        "x.ai",
        "x.com",
        "twitter.com",
        "accounts.google.com",
        "accounts.youtube.com",
        "consent.google.com",
        "appleid.apple.com",
        "idmsa.apple.com",
    ],
    allowed_popup_verification_hosts: &[
        "apis.google.com",
        "gds.google.com",
        "ogs.google.com",
        "gstatic.com",
        "googleusercontent.com",
        "recaptcha.net",
        "hcaptcha.com",
        "cdn-apple.com",
    ],
    allowed_embedded_hosts: &[
        "challenges.cloudflare.com",
        "cloudflareinsights.com",
        "arkoselabs.com",
        "funcaptcha.com",
    ],
};

const GEMINI_SPEC: WebConnectorSpec = WebConnectorSpec {
    site_label: "gemini.google.com",
    window_label: "web-connect-google-ultra",
    window_title: "Sign in to Gemini — pace",
    profile_id: [
        0x70, 0x61, 0x63, 0x65, 0x2d, 0x77, 0x65, 0x62, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x04,
    ],
    start_url: "https://gemini.google.com/app",
    target_hosts: &["gemini.google.com"],
    allowed_auth_hosts: &[
        "gemini.google.com",
        "accounts.google.com",
        "accounts.youtube.com",
        "consent.google.com",
        "myaccount.google.com",
    ],
    allowed_popup_verification_hosts: &[
        "apis.google.com",
        "gds.google.com",
        "ogs.google.com",
        "gstatic.com",
        "googleusercontent.com",
        "recaptcha.net",
    ],
    allowed_embedded_hosts: &["challenges.cloudflare.com", "cloudflareinsights.com"],
};

const OPENCODE_SPEC: WebConnectorSpec = WebConnectorSpec {
    site_label: "opencode.ai",
    window_label: "web-connect-opencode-go",
    window_title: "Sign in to OpenCode — pace",
    profile_id: [
        0x70, 0x61, 0x63, 0x65, 0x2d, 0x77, 0x65, 0x62, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x05,
    ],
    start_url: "https://opencode.ai/console",
    target_hosts: &["opencode.ai"],
    allowed_auth_hosts: &[
        "opencode.ai",
        "github.com",
        "accounts.google.com",
        "accounts.youtube.com",
        "consent.google.com",
        "login.microsoftonline.com",
        "login.live.com",
        "appleid.apple.com",
        "idmsa.apple.com",
    ],
    allowed_popup_verification_hosts: &[
        "apis.google.com",
        "gds.google.com",
        "ogs.google.com",
        "gstatic.com",
        "googleusercontent.com",
        "recaptcha.net",
        "hcaptcha.com",
        "msftauth.net",
        "msauth.net",
        "cdn-apple.com",
    ],
    allowed_embedded_hosts: &[
        "challenges.cloudflare.com",
        "cloudflareinsights.com",
        "js.stripe.com",
        "m.stripe.network",
    ],
};

/// Returns the static connector specification for `provider`, or `None` for CLI-only providers.
#[must_use]
const fn spec_for_provider(provider: ProviderId) -> Option<&'static WebConnectorSpec> {
    match provider {
        ProviderId::ClaudePro => Some(&CLAUDE_SPEC),
        ProviderId::ChatGptPlus => Some(&CHATGPT_SPEC),
        ProviderId::GrokUltra => Some(&GROK_SPEC),
        ProviderId::GoogleUltra => Some(&GEMINI_SPEC),
        ProviderId::OpenCodeGo => Some(&OPENCODE_SPEC),
        _ => None,
    }
}

fn host_matches(host_lower: &str, allowed: &str) -> bool {
    let allowed_lower = allowed.to_ascii_lowercase();
    host_lower == allowed_lower || host_lower.ends_with(&format!(".{allowed_lower}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavScope {
    /// Opening a new OAuth popup (`on_new_window`): strictly primary auth hosts only.
    PopupOpen,
    /// Navigating inside an OAuth popup (`on_navigation`, which Wry invokes for subframes too):
    /// primary auth hosts + narrow IdP/reCAPTCHA challenge frames, excluding payment/Turnstile hosts.
    PopupNavigation,
    /// Navigating inside the primary provider sign-in window.
    PrimaryWindow,
}

fn is_google_recaptcha_url(url: &Url, host_lower: &str) -> bool {
    host_lower == "www.google.com" && url.path().starts_with("/recaptcha/")
}

/// Returns `true` when `url` is permitted inside the given navigation scope.
#[must_use]
fn is_navigation_allowed_with_scope(url: &Url, spec: &WebConnectorSpec, scope: NavScope) -> bool {
    let raw = url.as_str();
    if url.scheme() == "about" && matches!(url.path(), "blank" | "srcdoc") {
        return true;
    }
    if url.scheme() == "blob" {
        return raw
            .strip_prefix("blob:")
            .and_then(|inner| Url::parse(inner).ok())
            .is_some_and(|inner| {
                inner.scheme() == "https" && is_navigation_allowed_with_scope(&inner, spec, scope)
            });
    }
    if url.scheme() != "https" || url.port().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    if spec
        .allowed_auth_hosts
        .iter()
        .any(|allowed| host_matches(&lower, allowed))
    {
        return true;
    }
    match scope {
        NavScope::PopupOpen => false,
        NavScope::PopupNavigation => {
            is_google_recaptcha_url(url, &lower)
                || spec
                    .allowed_popup_verification_hosts
                    .iter()
                    .any(|allowed| host_matches(&lower, allowed))
        }
        NavScope::PrimaryWindow => {
            is_google_recaptcha_url(url, &lower)
                || spec
                    .allowed_popup_verification_hosts
                    .iter()
                    .any(|allowed| host_matches(&lower, allowed))
                || spec
                    .allowed_embedded_hosts
                    .iter()
                    .any(|allowed| host_matches(&lower, allowed))
        }
    }
}

#[must_use]
fn is_navigation_allowed(url: &Url, spec: &WebConnectorSpec) -> bool {
    is_navigation_allowed_with_scope(url, spec, NavScope::PrimaryWindow)
}

#[must_use]
fn is_popup_open_allowed(url: &Url, spec: &WebConnectorSpec) -> bool {
    is_navigation_allowed_with_scope(url, spec, NavScope::PopupOpen)
}

#[must_use]
fn is_popup_navigation_allowed(url: &Url, spec: &WebConnectorSpec) -> bool {
    is_navigation_allowed_with_scope(url, spec, NavScope::PopupNavigation)
}

#[must_use]
fn should_run_extractor_on_page_load(visible: bool, url: &Url, spec: &WebConnectorSpec) -> bool {
    is_target_origin(url, spec) && (!visible || !is_login_or_auth_path(url))
}

#[cfg(any(target_os = "macos", test))]
#[must_use]
fn sanitize_safari_short_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 16 {
        return None;
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.is_empty()
        || parts.len() > 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

#[cfg(any(target_os = "macos", test))]
#[must_use]
fn format_macos_safari_user_agent(safari_version: Option<&str>) -> String {
    let version = safari_version
        .and_then(sanitize_safari_short_version)
        .unwrap_or_else(|| "18.6".to_owned());
    format!(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{version} Safari/605.1.15"
    )
}

#[cfg(target_os = "macos")]
fn macos_safari_user_agent() -> &'static str {
    use objc2_foundation::{NSBundle, NSString};
    use std::sync::OnceLock;

    static UA: OnceLock<String> = OnceLock::new();
    UA.get_or_init(|| {
        let safari_path = NSString::from_str("/Applications/Safari.app");
        let version_key = NSString::from_str("CFBundleShortVersionString");
        let detected = NSBundle::bundleWithPath(&safari_path)
            .and_then(|bundle| bundle.infoDictionary())
            .and_then(|info| info.objectForKey(&version_key))
            .and_then(|val| val.downcast::<NSString>().ok())
            .map(|s| s.to_string());
        format_macos_safari_user_agent(detected.as_deref())
    })
}

/// Returns `true` when `url` matches one of `spec.target_hosts` over default-port HTTPS.
#[must_use]
fn is_target_origin(url: &Url, spec: &WebConnectorSpec) -> bool {
    if url.scheme() != "https" || url.port().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    spec.target_hosts
        .iter()
        .any(|target| lower == target.to_ascii_lowercase())
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(any(target_os = "macos", test))]
#[must_use]
fn parse_macos_product_version_major(version_str: &str) -> Option<u32> {
    let first = version_str.trim().split('.').next()?;
    first.parse::<u32>().ok()
}

#[cfg(any(target_os = "macos", test))]
#[must_use]
const fn macos_version_supports_isolated_profiles(major: u32) -> bool {
    major >= 14
}

#[cfg(target_os = "macos")]
fn ensure_platform_profile_isolation_supported() -> Result<(), String> {
    use std::sync::OnceLock;
    static MACOS_OK: OnceLock<bool> = OnceLock::new();
    let supported = *MACOS_OK.get_or_init(|| {
        let Ok(output) = std::process::Command::new("sw_vers")
            .arg("-productVersion")
            .output()
        else {
            return false;
        };
        if !output.status.success() {
            return false;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_macos_product_version_major(&stdout)
            .is_some_and(macos_version_supports_isolated_profiles)
    });
    if !supported {
        return Err("Isolated web sign-in requires macOS 14 (Sonoma) or newer".to_owned());
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct DiskProviderState {
    connected: bool,
    #[serde(default)]
    last_sync_unix: Option<u64>,
    #[serde(default)]
    last_note: Option<String>,
    #[serde(default)]
    needs_attention: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    needs_attention_kind: Option<WebAttentionKind>,
    #[serde(default)]
    needs_attention_at_unix: Option<u64>,
    #[serde(default)]
    session_generation: u64,
}

impl DiskProviderState {
    fn resolved_attention_kind(&self) -> WebAttentionKind {
        self.needs_attention_kind.unwrap_or_else(|| {
            if !self.connected
                || self
                    .needs_attention
                    .as_deref()
                    .is_some_and(|r| r.to_ascii_lowercase().contains("cleanup incomplete"))
            {
                WebAttentionKind::DisconnectIncomplete
            } else {
                WebAttentionKind::SessionExpired
            }
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WebConnectorsDiskState {
    schema_version: u32,
    #[serde(default)]
    providers: BTreeMap<String, DiskProviderState>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ActiveWindowMode {
    #[default]
    Idle,
    SigningIn,
    BackgroundSyncing,
}

#[derive(Debug, Clone, Default)]
struct ProviderRuntime {
    epoch: u64,
    disconnecting: bool,
    window_mode: ActiveWindowMode,
    ever_opened: bool,
    active_nonce: Option<String>,
    active_window_label: Option<String>,
    disk: DiskProviderState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TitleMessageEffect {
    Ignored,
    CloseWindowAndRefresh { show_main: bool },
    AbortHiddenSyncWithAttention,
    StayOpenInteractive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitTelemetryOutcome {
    Committed(TitleMessageEffect),
    IgnoredKeepTelemetry,
    IgnoredRemoveTelemetry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowActivationOutcome {
    Active,
    CancelledByDisconnect { clear_browsing_data: bool },
    SupersededOrFinished,
}

#[derive(Debug, Default)]
struct ClearFilesReport {
    telemetry_error: Option<String>,
    storage_errors: Vec<String>,
}

const fn should_clear_browsing_data_on_cancel(
    disconnecting: bool,
    connected: bool,
    window_mode: ActiveWindowMode,
    static_profile_id: bool,
) -> bool {
    if !static_profile_id {
        return true;
    }
    disconnecting || (!connected && matches!(window_mode, ActiveWindowMode::Idle))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClaimOutcome {
    Rejected(String),
    FocusExisting(String),
    Proceed {
        replace_stale: Option<String>,
        epoch: u64,
    },
}

struct DisconnectGuard<'a> {
    manager: &'a WebConnectorManager,
    provider: ProviderId,
}

struct DisconnectPlan<'a> {
    active_label: Option<String>,
    old_session_dir: PathBuf,
    was_opened: bool,
    _guard: DisconnectGuard<'a>,
}

impl Drop for DisconnectGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.manager.lock_runtime();
        if let Some(rt) = guard.get_mut(&self.provider) {
            rt.disconnecting = false;
        }
        drop(guard);
    }
}

/// Manages isolated per-provider `WebView` sessions and non-secret disk connector state.
pub(super) struct WebConnectorManager {
    state_path: PathBuf,
    session_root: PathBuf,
    cache_root: Option<PathBuf>,
    runtime: Mutex<BTreeMap<ProviderId, ProviderRuntime>>,
    disk_io_lock: Mutex<()>,
    provider_io_locks: BTreeMap<ProviderId, Arc<Mutex<()>>>,
    window_seq: AtomicU64,
}

impl WebConnectorManager {
    /// Builds a manager rooted at `app_data_dir` and the host user's cache directory.
    #[must_use]
    pub(super) fn load_or_default(app_data_dir: &Path) -> Self {
        let cache_root = RealFileSystem::from_env().cache_dir().map(PathBuf::from);
        Self::for_paths(
            app_data_dir.join("web-connectors.json"),
            app_data_dir.join("web-sessions"),
            cache_root,
        )
    }

    /// Constructs a manager with explicit paths (used in isolated unit tests).
    #[must_use]
    fn for_paths(state_path: PathBuf, session_root: PathBuf, cache_root: Option<PathBuf>) -> Self {
        let mut map = BTreeMap::new();
        let mut io_locks = BTreeMap::new();
        let loaded_disk = read_disk_state(&state_path);
        for provider in WEB_CONNECTOR_PROVIDERS {
            let mut disk = loaded_disk
                .providers
                .get(provider.cli_slug())
                .cloned()
                .unwrap_or_default();
            disk.needs_attention_kind = disk
                .needs_attention
                .is_some()
                .then(|| disk.resolved_attention_kind());
            map.insert(
                provider,
                ProviderRuntime {
                    epoch: 0,
                    disconnecting: false,
                    window_mode: ActiveWindowMode::Idle,
                    ever_opened: false,
                    active_nonce: None,
                    active_window_label: None,
                    disk,
                },
            );
            io_locks.insert(provider, Arc::new(Mutex::new(())));
        }

        let mgr = Self {
            state_path,
            session_root,
            cache_root,
            runtime: Mutex::new(map),
            disk_io_lock: Mutex::new(()),
            provider_io_locks: io_locks,
            window_seq: AtomicU64::new(1),
        };
        mgr.reconcile_startup_attention();
        mgr
    }

    fn read_attention_mirror(root: &Path, provider: ProviderId) -> Option<WebConnectorAttention> {
        let attn_path = pace_providers::web_telemetry::web_connector_attention_path(root, provider);
        let raw = fs::read_to_string(attn_path).ok()?;
        let val = serde_json::from_str::<serde_json::Value>(&raw).ok()?;
        let schema_ok = val
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            == Some(u64::from(
                pace_providers::web_telemetry::WEB_TELEMETRY_SCHEMA_VERSION,
            ));
        let provider_ok = val
            .get("provider")
            .and_then(|v| serde_json::from_value::<ProviderId>(v.clone()).ok())
            == Some(provider);
        if !schema_ok || !provider_ok {
            return None;
        }
        let kind = val
            .get("kind")
            .and_then(|v| serde_json::from_value::<WebAttentionKind>(v.clone()).ok())
            .unwrap_or_default();
        let reason = val
            .get("reason")
            .and_then(serde_json::Value::as_str)?
            .to_owned();
        let updated_at_unix_secs = val
            .get("updated_at_unix_secs")
            .and_then(serde_json::Value::as_u64)?;
        Some(WebConnectorAttention {
            kind,
            reason,
            updated_at_unix_secs,
        })
    }

    fn reconcile_provider_attention(
        root: &Path,
        provider: ProviderId,
        rt: &mut ProviderRuntime,
    ) -> bool {
        let mirror = Self::read_attention_mirror(root, provider);
        if let Some(ref m) = mirror
            && m.kind == WebAttentionKind::DisconnectIncomplete
        {
            // Always let an incomplete-disconnect mirror beat a missing or stale primary SessionExpired entry.
            let primary_is_disconnect = rt.disk.needs_attention.is_some()
                && rt.disk.resolved_attention_kind() == WebAttentionKind::DisconnectIncomplete;
            if !primary_is_disconnect {
                rt.disk.connected = false;
                rt.disk.needs_attention = Some(m.reason.clone());
                rt.disk.needs_attention_kind = Some(WebAttentionKind::DisconnectIncomplete);
                rt.disk.needs_attention_at_unix = Some(m.updated_at_unix_secs);
            }
            return !primary_is_disconnect;
        }
        let Some(reason) = rt.disk.needs_attention.clone() else {
            if let Err(err) = write_web_connector_attention_atomic(root, provider, None) {
                eprintln!(
                    "pace-desktop: failed to clear {} connector attention: {err}",
                    provider.cli_slug()
                );
            }
            return false;
        };

        let attn_kind = rt.disk.resolved_attention_kind();
        let normalized_reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
        let existing_ts = mirror
            .filter(|m| m.kind == attn_kind && m.reason == normalized_reason)
            .map(|m| m.updated_at_unix_secs);
        let attn_ts = rt
            .disk
            .needs_attention_at_unix
            .or(existing_ts)
            .unwrap_or_else(|| rt.disk.last_sync_unix.unwrap_or(0));
        let disk_sync_newer = rt.disk.last_sync_unix.is_some_and(|ts| attn_ts < ts);
        let telemetry_file = fs::read_to_string(pace_providers::web_telemetry::web_telemetry_path(
            root, provider,
        ))
        .ok()
        .filter(|raw| raw.len() <= pace_providers::web_telemetry::MAX_WEB_TELEMETRY_FILE_BYTES)
        .and_then(|raw| {
            serde_json::from_str::<pace_providers::web_telemetry::WebTelemetryFile>(&raw).ok()
        })
        .filter(|file| {
            pace_providers::web_telemetry::supports_web_connector(provider)
                && file.schema_version
                    == pace_providers::web_telemetry::WEB_TELEMETRY_SCHEMA_VERSION
                && file.provider == provider
        });
        let telemetry_newer = telemetry_file
            .as_ref()
            .is_some_and(|file| file.captured_at_unix_secs > attn_ts);
        let webview_file = telemetry_file.filter(|file| {
            rt.disk.connected
                && file.source == pace_providers::web_telemetry::WebTelemetrySource::Webview
                && file.captured_at_unix_secs > attn_ts
        });
        let webview_recovered = webview_file.is_some();

        if attn_kind == WebAttentionKind::SessionExpired && (disk_sync_newer || webview_recovered) {
            rt.disk.needs_attention = None;
            rt.disk.needs_attention_kind = None;
            rt.disk.needs_attention_at_unix = None;
            if let Some(file) = webview_file {
                rt.disk.last_sync_unix = Some(
                    file.captured_at_unix_secs
                        .max(rt.disk.last_sync_unix.unwrap_or(0)),
                );
                rt.disk.last_note = file.error_note.or(file.unsupported_note);
            }
            if let Err(err) = write_web_connector_attention_atomic(root, provider, None) {
                eprintln!(
                    "pace-desktop: failed to reconcile {} connector attention: {err}",
                    provider.cli_slug()
                );
            }
            return true;
        }

        let res = if attn_kind == WebAttentionKind::SessionExpired && telemetry_newer {
            write_web_connector_attention_atomic(root, provider, None)
        } else {
            let attn = WebConnectorAttention {
                kind: attn_kind,
                reason,
                updated_at_unix_secs: attn_ts,
            };
            write_web_connector_attention_atomic(root, provider, Some(&attn))
        };
        if let Err(err) = res {
            eprintln!(
                "pace-desktop: failed to reconcile {} connector attention: {err}",
                provider.cli_slug()
            );
        }
        false
    }

    fn reconcile_startup_attention(&self) {
        let Some(root) = &self.cache_root else {
            return;
        };
        let disk_guard = self.lock_disk_io();
        let mut guard = self.lock_runtime();
        let mut dirty = false;
        for (provider, rt) in &mut *guard {
            if Self::reconcile_provider_attention(root, *provider, rt) {
                dirty = true;
            }
        }
        let snapshot = dirty.then(|| build_disk_snapshot(&guard));
        drop(guard);
        if let Some(disk) = snapshot
            && let Err(err) = self.persist_disk_from_snapshot(&disk)
        {
            eprintln!("pace-desktop: failed to persist reconciled web-connectors.json: {err}");
        }
        drop(disk_guard);
    }

    fn lock_runtime(&self) -> std::sync::MutexGuard<'_, BTreeMap<ProviderId, ProviderRuntime>> {
        self.runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_disk_io(&self) -> std::sync::MutexGuard<'_, ()> {
        self.disk_io_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn provider_io_lock(&self, provider: ProviderId) -> Option<Arc<Mutex<()>>> {
        self.provider_io_locks.get(&provider).cloned()
    }

    fn persist_disk_from_snapshot(&self, disk: &WebConnectorsDiskState) -> Result<(), String> {
        write_disk_state_atomic(&self.state_path, disk)
    }

    /// Returns the ordered UI status summaries for all supported web-session providers.
    #[must_use]
    pub(super) fn status_list(&self) -> Vec<WebConnectorStatus> {
        let guard = self.lock_runtime();
        let statuses = WEB_CONNECTOR_PROVIDERS
            .iter()
            .filter_map(|&provider| {
                let spec = spec_for_provider(provider)?;
                let rt = guard.get(&provider)?;
                let state = if rt.window_mode == ActiveWindowMode::SigningIn {
                    WebConnectorState::SigningIn
                } else if let Some(reason) = &rt.disk.needs_attention {
                    WebConnectorState::NeedsAttention {
                        reason: reason.clone(),
                        attention_kind: Some(rt.disk.resolved_attention_kind()),
                    }
                } else if rt.disk.connected {
                    WebConnectorState::Connected {
                        last_sync_unix: rt.disk.last_sync_unix,
                        note: rt.disk.last_note.clone(),
                    }
                } else {
                    WebConnectorState::Disconnected
                };
                Some(WebConnectorStatus {
                    provider,
                    display_name: provider.display_name().to_owned(),
                    site_label: spec.site_label.to_owned(),
                    syncing: rt.window_mode == ActiveWindowMode::BackgroundSyncing,
                    state,
                })
            })
            .collect();
        drop(guard);
        statuses
    }

    fn next_window_label(&self, spec: &WebConnectorSpec) -> String {
        let seq = self.window_seq.fetch_add(1, Ordering::Relaxed);
        format!("{}-{seq}", spec.window_label)
    }

    fn session_dir_and_generation(&self, provider: ProviderId) -> (PathBuf, u64) {
        let generation = {
            let guard = self.lock_runtime();
            guard
                .get(&provider)
                .map_or(0, |rt| rt.disk.session_generation)
        };
        (
            session_dir_for_generation(&self.session_root, provider, generation),
            generation,
        )
    }

    #[cfg(test)]
    fn session_dir(&self, provider: ProviderId) -> PathBuf {
        self.session_dir_and_generation(provider).0
    }

    fn claim_attempt_slot(
        &self,
        provider: ProviderId,
        visible: bool,
        require_connected: bool,
        window_label: &str,
        nonce: &str,
    ) -> ClaimOutcome {
        let mut guard = self.lock_runtime();
        let Some(rt) = guard.get_mut(&provider) else {
            return ClaimOutcome::Rejected(format!(
                "provider `{}` has no web connector",
                provider.cli_slug()
            ));
        };
        if rt.disconnecting {
            return ClaimOutcome::Rejected(
                "Disconnect is in progress for this provider".to_owned(),
            );
        }
        if rt.disk.needs_attention.is_some()
            && rt.disk.resolved_attention_kind() == WebAttentionKind::DisconnectIncomplete
        {
            return ClaimOutcome::Rejected(
                "Session cleanup is incomplete — click Disconnect to retry before signing in again"
                    .to_owned(),
            );
        }
        if !visible {
            match rt.window_mode {
                ActiveWindowMode::Idle => {}
                ActiveWindowMode::SigningIn => {
                    return ClaimOutcome::Rejected(
                        "Sign-in window is already open for this provider".to_owned(),
                    );
                }
                ActiveWindowMode::BackgroundSyncing => {
                    return ClaimOutcome::Rejected(
                        "Sync is already in progress for this provider".to_owned(),
                    );
                }
            }
        }
        if require_connected && (!rt.disk.connected || rt.disk.needs_attention.is_some()) {
            return ClaimOutcome::Rejected(
                "Connect this web account first before syncing".to_owned(),
            );
        }
        if visible
            && rt.window_mode == ActiveWindowMode::SigningIn
            && let Some(existing) = rt.active_window_label.clone()
        {
            return ClaimOutcome::FocusExisting(existing);
        }

        rt.epoch = rt.epoch.wrapping_add(1);
        let epoch = rt.epoch;
        let replace_stale = rt.active_window_label.take();
        rt.window_mode = if visible {
            ActiveWindowMode::SigningIn
        } else {
            ActiveWindowMode::BackgroundSyncing
        };
        rt.active_nonce = Some(nonce.to_owned());
        rt.active_window_label = Some(window_label.to_owned());
        drop(guard);
        ClaimOutcome::Proceed {
            replace_stale,
            epoch,
        }
    }

    fn clear_missing_interactive_label(&self, provider: ProviderId, missing_label: &str) {
        let mut guard = self.lock_runtime();
        if let Some(rt) = guard.get_mut(&provider)
            && rt.active_window_label.as_deref() == Some(missing_label)
        {
            rt.window_mode = ActiveWindowMode::Idle;
            rt.active_nonce = None;
            rt.active_window_label = None;
        }
        drop(guard);
    }

    fn active_session_dir_and_generation(
        &self,
        provider: ProviderId,
        window_label: &str,
        expected_nonce: &str,
    ) -> Option<(PathBuf, u64)> {
        let guard = self.lock_runtime();
        let active_generation = guard
            .get(&provider)
            .filter(|rt| {
                !rt.disconnecting
                    && rt.active_window_label.as_deref() == Some(window_label)
                    && rt
                        .active_nonce
                        .as_deref()
                        .is_some_and(|n| constant_time_eq(n, expected_nonce))
            })
            .map(|rt| rt.disk.session_generation);
        drop(guard);
        active_generation.map(|dir_gen| {
            (
                session_dir_for_generation(&self.session_root, provider, dir_gen),
                dir_gen,
            )
        })
    }

    fn is_window_epoch_active(
        &self,
        provider: ProviderId,
        window_label: &str,
        expected_nonce: &str,
    ) -> bool {
        self.active_session_dir_and_generation(provider, window_label, expected_nonce)
            .is_some()
    }

    fn confirm_window_opened_if_active(
        &self,
        provider: ProviderId,
        window_label: &str,
        expected_nonce: &str,
        expected_generation: u64,
    ) -> WindowActivationOutcome {
        let mut guard = self.lock_runtime();
        let Some(rt) = guard.get_mut(&provider) else {
            return WindowActivationOutcome::SupersededOrFinished;
        };
        let matches_slot = rt.active_window_label.as_deref() == Some(window_label)
            && rt
                .active_nonce
                .as_deref()
                .is_some_and(|n| constant_time_eq(n, expected_nonce));
        if !rt.disconnecting && rt.disk.session_generation == expected_generation && matches_slot {
            rt.ever_opened = true;
            drop(guard);
            return WindowActivationOutcome::Active;
        }
        if rt.disconnecting || rt.disk.session_generation != expected_generation {
            let clear_browsing_data = should_clear_browsing_data_on_cancel(
                rt.disconnecting,
                rt.disk.connected,
                rt.window_mode,
                cfg!(any(target_vendor = "apple", windows)),
            );
            drop(guard);
            return WindowActivationOutcome::CancelledByDisconnect {
                clear_browsing_data,
            };
        }
        drop(guard);
        WindowActivationOutcome::SupersededOrFinished
    }

    fn finish_window_if_matching(&self, provider: ProviderId, expected_nonce: &str) -> bool {
        let mut guard = self.lock_runtime();
        let Some(rt) = guard.get_mut(&provider) else {
            return false;
        };
        if !rt
            .active_nonce
            .as_deref()
            .is_some_and(|n| constant_time_eq(n, expected_nonce))
        {
            return false;
        }
        rt.window_mode = ActiveWindowMode::Idle;
        rt.active_nonce = None;
        rt.active_window_label = None;
        drop(guard);
        true
    }

    fn verify_active_title_slot(
        &self,
        provider: ProviderId,
        window_label: &str,
        nonce: &str,
    ) -> Option<(u64, bool)> {
        let guard = self.lock_runtime();
        let found = guard
            .get(&provider)
            .filter(|rt| {
                !rt.disconnecting
                    && rt.active_window_label.as_deref() == Some(window_label)
                    && rt
                        .active_nonce
                        .as_deref()
                        .is_some_and(|n| constant_time_eq(n, nonce))
            })
            .map(|rt| (rt.epoch, rt.window_mode == ActiveWindowMode::SigningIn));
        drop(guard);
        found
    }

    fn commit_telemetry_success(
        &self,
        provider: ProviderId,
        expected_epoch: u64,
        nonce: &str,
        captured_at: u64,
        note: Option<String>,
        was_visible: bool,
    ) -> CommitTelemetryOutcome {
        let disk_guard = self.lock_disk_io();
        let mut guard = self.lock_runtime();
        let snapshot_to_write = if let Some(rt) = guard.get_mut(&provider)
            && !rt.disconnecting
            && rt.epoch == expected_epoch
            && rt
                .active_nonce
                .as_deref()
                .is_some_and(|n| constant_time_eq(n, nonce))
        {
            rt.window_mode = ActiveWindowMode::Idle;
            rt.active_nonce = None;
            rt.active_window_label = None;
            rt.disk.connected = true;
            rt.disk.last_sync_unix = Some(captured_at);
            rt.disk.last_note = note;
            rt.disk.needs_attention = None;
            rt.disk.needs_attention_kind = None;
            rt.disk.needs_attention_at_unix = None;
            Some(build_disk_snapshot(&guard))
        } else {
            None
        };
        let remove_stale_telemetry = snapshot_to_write.is_none()
            && guard
                .get(&provider)
                .is_some_and(|rt| rt.disconnecting || !rt.disk.connected);
        drop(guard);
        if let Some(snapshot) = snapshot_to_write {
            if let Err(err) = self.persist_disk_from_snapshot(&snapshot) {
                eprintln!("pace-desktop: failed to persist web-connectors.json: {err}");
            }
            if let Some(root) = &self.cache_root
                && let Err(err) = write_web_connector_attention_atomic(root, provider, None)
            {
                eprintln!(
                    "pace-desktop: failed to clear {} connector attention: {err}",
                    provider.cli_slug()
                );
            }
            drop(disk_guard);
            CommitTelemetryOutcome::Committed(TitleMessageEffect::CloseWindowAndRefresh {
                show_main: was_visible,
            })
        } else {
            drop(disk_guard);
            if remove_stale_telemetry {
                CommitTelemetryOutcome::IgnoredRemoveTelemetry
            } else {
                CommitTelemetryOutcome::IgnoredKeepTelemetry
            }
        }
    }

    fn commit_hidden_attention(
        &self,
        provider: ProviderId,
        expected_epoch: Option<u64>,
        nonce: &str,
        reason: String,
    ) -> TitleMessageEffect {
        let disk_guard = self.lock_disk_io();
        let mut guard = self.lock_runtime();
        let attn_reason = reason.clone();
        let attn_ts = SystemClock.now_unix_secs();
        let snapshot_to_write = if let Some(rt) = guard.get_mut(&provider)
            && !rt.disconnecting
            && rt.window_mode != ActiveWindowMode::SigningIn
            && expected_epoch.is_none_or(|ep| rt.epoch == ep)
            && rt
                .active_nonce
                .as_deref()
                .is_some_and(|n| constant_time_eq(n, nonce))
        {
            rt.window_mode = ActiveWindowMode::Idle;
            rt.active_nonce = None;
            rt.active_window_label = None;
            rt.disk.needs_attention = Some(reason);
            rt.disk.needs_attention_kind = Some(WebAttentionKind::SessionExpired);
            rt.disk.needs_attention_at_unix = Some(attn_ts);
            Some(build_disk_snapshot(&guard))
        } else {
            None
        };
        drop(guard);
        if let Some(snapshot) = snapshot_to_write {
            if let Err(err) = self.persist_disk_from_snapshot(&snapshot) {
                eprintln!("pace-desktop: failed to persist web-connectors.json: {err}");
            }
            if let Some(root) = &self.cache_root {
                let attn = WebConnectorAttention {
                    kind: WebAttentionKind::SessionExpired,
                    reason: attn_reason,
                    updated_at_unix_secs: attn_ts,
                };
                if let Err(err) = write_web_connector_attention_atomic(root, provider, Some(&attn))
                {
                    eprintln!(
                        "pace-desktop: failed to persist {} connector attention: {err}",
                        provider.cli_slug()
                    );
                }
            }
            drop(disk_guard);
            TitleMessageEffect::AbortHiddenSyncWithAttention
        } else {
            drop(disk_guard);
            TitleMessageEffect::Ignored
        }
    }

    fn handle_title_message(
        &self,
        provider: ProviderId,
        window_label: &str,
        page_url: Option<&Url>,
        title: &str,
        now_secs: u64,
    ) -> TitleMessageEffect {
        let Some(spec) = spec_for_provider(provider) else {
            return TitleMessageEffect::Ignored;
        };
        let Some((nonce, raw_json)) = parse_title_envelope(title) else {
            return TitleMessageEffect::Ignored;
        };
        let Some(url) = page_url else {
            return TitleMessageEffect::Ignored;
        };
        if !is_target_origin(url, spec) {
            eprintln!(
                "pace-desktop: rejected web extractor message from non-target origin {} ({})",
                url.host_str().unwrap_or(""),
                provider.cli_slug()
            );
            return TitleMessageEffect::Ignored;
        }

        let Some(io_lock) = self.provider_io_lock(provider) else {
            return TitleMessageEffect::Ignored;
        };
        let _io_guard = io_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let Some((expected_epoch, was_visible)) =
            self.verify_active_title_slot(provider, window_label, nonce)
        else {
            return TitleMessageEffect::Ignored;
        };

        let parsed = match parse_web_provider_payload(provider, raw_json, now_secs) {
            Ok(outcome) => outcome,
            Err(err) => {
                eprintln!(
                    "pace-desktop: rejected invalid {} web telemetry payload: {err}",
                    provider.cli_slug()
                );
                return TitleMessageEffect::Ignored;
            }
        };

        match parsed {
            ParsedWebPayload::Telemetry(file) => self.persist_and_commit_telemetry(
                provider,
                window_label,
                nonce,
                expected_epoch,
                was_visible,
                *file,
            ),
            ParsedWebPayload::AuthRequired(reason)
            | ParsedWebPayload::ChallengeRequired(reason) => {
                if was_visible {
                    TitleMessageEffect::StayOpenInteractive
                } else {
                    self.commit_hidden_attention(provider, Some(expected_epoch), nonce, reason)
                }
            }
        }
    }

    fn persist_and_commit_telemetry(
        &self,
        provider: ProviderId,
        window_label: &str,
        nonce: &str,
        expected_epoch: u64,
        was_visible: bool,
        file: pace_providers::web_telemetry::WebTelemetryFile,
    ) -> TitleMessageEffect {
        let Some((rechecked_epoch, _)) =
            self.verify_active_title_slot(provider, window_label, nonce)
        else {
            return TitleMessageEffect::Ignored;
        };
        if rechecked_epoch != expected_epoch {
            return TitleMessageEffect::Ignored;
        }
        let Some(cache_root) = &self.cache_root else {
            eprintln!(
                "pace-desktop: cannot persist {} web telemetry because cache directory is unavailable",
                provider.cli_slug()
            );
            return TitleMessageEffect::Ignored;
        };
        if let Err(err) = write_web_telemetry_atomic(cache_root, &file) {
            eprintln!(
                "pace-desktop: failed to write {} web telemetry: {err}",
                provider.cli_slug()
            );
            return TitleMessageEffect::Ignored;
        }
        let display_note = file.error_note.or(file.unsupported_note);
        match self.commit_telemetry_success(
            provider,
            expected_epoch,
            nonce,
            file.captured_at_unix_secs,
            display_note,
            was_visible,
        ) {
            CommitTelemetryOutcome::Committed(effect) => effect,
            CommitTelemetryOutcome::IgnoredKeepTelemetry => TitleMessageEffect::Ignored,
            CommitTelemetryOutcome::IgnoredRemoveTelemetry => {
                // Guard against an interleaved disconnect completing right before commit.
                let _ = remove_web_telemetry(cache_root, provider);
                TitleMessageEffect::Ignored
            }
        }
    }

    fn connected_providers_for_poll(&self) -> Vec<ProviderId> {
        let guard = self.lock_runtime();
        let list = WEB_CONNECTOR_PROVIDERS
            .iter()
            .copied()
            .filter(|id| {
                guard.get(id).is_some_and(|rt| {
                    !rt.disconnecting
                        && rt.disk.connected
                        && rt.disk.needs_attention.is_none()
                        && rt.window_mode == ActiveWindowMode::Idle
                })
            })
            .collect();
        drop(guard);
        list
    }

    fn begin_disconnect(&self, provider: ProviderId) -> Result<DisconnectPlan<'_>, String> {
        let disk_guard = self.lock_disk_io();
        let mut guard = self.lock_runtime();
        let Some(rt) = guard.get_mut(&provider) else {
            drop(guard);
            drop(disk_guard);
            return Err(format!(
                "provider `{}` has no web connector",
                provider.cli_slug()
            ));
        };
        if rt.disconnecting {
            drop(guard);
            drop(disk_guard);
            return Err("Disconnect is already in progress for this provider".to_owned());
        }
        let old_generation = rt.disk.session_generation;
        let old_session_dir =
            session_dir_for_generation(&self.session_root, provider, old_generation);
        let was_opened = rt.ever_opened || rt.active_window_label.is_some();
        let next_generation = old_generation.saturating_add(1);

        rt.disconnecting = true;
        rt.epoch = rt.epoch.wrapping_add(1);
        rt.window_mode = ActiveWindowMode::Idle;
        rt.ever_opened = false;
        rt.active_nonce = None;
        let active_label = rt.active_window_label.take();
        rt.disk = DiskProviderState {
            session_generation: next_generation,
            ..DiskProviderState::default()
        };
        let snapshot = build_disk_snapshot(&guard);
        drop(guard);
        if let Err(err) = self.persist_disk_from_snapshot(&snapshot) {
            eprintln!("pace-desktop: failed to persist web-connectors.json on disconnect: {err}");
        }
        drop(disk_guard);
        Ok(DisconnectPlan {
            active_label,
            old_session_dir,
            was_opened,
            _guard: DisconnectGuard {
                manager: self,
                provider,
            },
        })
    }

    fn mark_disconnect_incomplete(&self, provider: ProviderId, reason: String) {
        let disk_guard = self.lock_disk_io();
        let mut guard = self.lock_runtime();
        let attn_reason = reason.clone();
        let attn_ts = SystemClock.now_unix_secs();
        let snapshot_to_write = if let Some(rt) = guard.get_mut(&provider)
            && !rt.disk.connected
            && rt.window_mode == ActiveWindowMode::Idle
        {
            rt.disk.needs_attention = Some(reason);
            rt.disk.needs_attention_kind = Some(WebAttentionKind::DisconnectIncomplete);
            rt.disk.needs_attention_at_unix = Some(attn_ts);
            Some(build_disk_snapshot(&guard))
        } else {
            None
        };
        drop(guard);
        if let Some(snapshot) = snapshot_to_write {
            if let Err(err) = self.persist_disk_from_snapshot(&snapshot) {
                eprintln!("pace-desktop: failed to persist incomplete disconnect state: {err}");
            }
            if let Some(root) = &self.cache_root {
                let attn = WebConnectorAttention {
                    kind: WebAttentionKind::DisconnectIncomplete,
                    reason: attn_reason,
                    updated_at_unix_secs: attn_ts,
                };
                if let Err(err) = write_web_connector_attention_atomic(root, provider, Some(&attn))
                {
                    eprintln!(
                        "pace-desktop: failed to persist {} connector attention: {err}",
                        provider.cli_slug()
                    );
                }
            }
        }
        drop(disk_guard);
    }

    fn clear_provider_files(
        &self,
        provider: ProviderId,
        old_session_dir: &Path,
        prior_cleanup_failed: bool,
    ) -> ClearFilesReport {
        let Some(io_lock) = self.provider_io_lock(provider) else {
            return ClearFilesReport::default();
        };
        let _io_guard = io_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut report = ClearFilesReport::default();
        if let Some(cache_root) = &self.cache_root
            && let Err(err) = remove_web_telemetry(cache_root, provider)
        {
            report.telemetry_error = Some(err);
        }

        if let Err(err) = remove_dir_all_with_retry(old_session_dir, &DELETE_RETRY_BACKOFF_MS) {
            report.storage_errors.push(err);
        }

        let slug = provider.cli_slug();
        if let Ok(entries) = fs::read_dir(&self.session_root) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if matches_provider_session_dir_name(&name_str, slug) {
                    let path = entry.path();
                    if path != old_session_dir
                        && let Err(err) = remove_dir_all_with_retry(&path, &DELETE_RETRY_BACKOFF_MS)
                    {
                        report.storage_errors.push(err);
                    }
                }
            }
        }

        // Remove the attention mirror last so an interrupted retry keeps the cleanup warning.
        if !prior_cleanup_failed
            && report.telemetry_error.is_none()
            && report.storage_errors.is_empty()
            && let Some(cache_root) = &self.cache_root
            && let Err(err) = write_web_connector_attention_atomic(cache_root, provider, None)
        {
            eprintln!(
                "pace-desktop: failed to clear {} connector attention: {err}",
                provider.cli_slug()
            );
            report.telemetry_error = Some(err);
        }

        report
    }
}

fn session_dir_for_generation(
    session_root: &Path,
    provider: ProviderId,
    generation: u64,
) -> PathBuf {
    let slug = provider.cli_slug();
    if generation == 0 {
        session_root.join(slug)
    } else {
        session_root.join(format!("{slug}-g{generation}"))
    }
}

fn matches_provider_session_dir_name(name: &str, slug: &str) -> bool {
    if name == slug {
        return true;
    }
    let Some(suffix) = name.strip_prefix(slug).and_then(|s| s.strip_prefix("-g")) else {
        return false;
    };
    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
}

fn build_disk_snapshot(guard: &BTreeMap<ProviderId, ProviderRuntime>) -> WebConnectorsDiskState {
    let mut providers = BTreeMap::new();
    for (id, rt) in guard {
        if rt.disk.connected
            || rt.disk.last_sync_unix.is_some()
            || rt.disk.last_note.is_some()
            || rt.disk.needs_attention.is_some()
            || rt.disk.session_generation > 0
        {
            providers.insert(id.cli_slug().to_owned(), rt.disk.clone());
        }
    }
    WebConnectorsDiskState {
        schema_version: DISK_STATE_SCHEMA_VERSION,
        providers,
    }
}

fn remove_dir_all_with_retry(dir: &Path, backoff_ms: &[u64]) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    let mut last_err = match fs::remove_dir_all(dir) {
        Ok(()) => return Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => err,
    };
    for &delay in backoff_ms {
        thread::sleep(Duration::from_millis(delay));
        if !dir.exists() {
            return Ok(());
        }
        match fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => last_err = err,
        }
    }
    Err(format!(
        "failed to remove isolated session directory {}: {last_err}",
        dir.display()
    ))
}

fn parse_title_envelope(title: &str) -> Option<(&str, &str)> {
    let rest = title.strip_prefix(TELEMETRY_TITLE_PREFIX)?;
    let (nonce, payload) = rest.split_once(':')?;
    if nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if payload.len() > MAX_WEB_PAYLOAD_BYTES {
        return None;
    }
    Some((nonce, payload))
}

fn generate_hex_nonce() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|err| format!("CSPRNG nonce failed: {err}"))?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

fn read_disk_state(path: &Path) -> WebConnectorsDiskState {
    let Ok(raw) = fs::read_to_string(path) else {
        return WebConnectorsDiskState {
            schema_version: DISK_STATE_SCHEMA_VERSION,
            providers: BTreeMap::new(),
        };
    };
    serde_json::from_str::<WebConnectorsDiskState>(&raw).unwrap_or(WebConnectorsDiskState {
        schema_version: DISK_STATE_SCHEMA_VERSION,
        providers: BTreeMap::new(),
    })
}

fn ensure_owner_dir_strict(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|err| format!("failed to create {}: {err}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|err| format!("failed to set permissions on {}: {err}", dir.display()))?;
    }
    Ok(())
}

fn write_disk_state_atomic(path: &Path, state: &WebConnectorsDiskState) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err("missing parent dir for web-connectors.json".to_owned());
    };
    ensure_owner_dir_strict(parent)?;
    let encoded = serde_json::to_string_pretty(state)
        .map_err(|err| format!("failed to serialize web-connectors.json: {err}"))?;
    let mut tmp = NamedTempFile::new_in(parent)
        .map_err(|err| format!("failed to create temp file in {}: {err}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("failed to set permissions on temp file: {err}"))?;
    }
    tmp.write_all(encoded.as_bytes())
        .map_err(|err| format!("failed to write temp file: {err}"))?;
    tmp.flush()
        .map_err(|err| format!("failed to flush temp file: {err}"))?;
    tmp.as_file()
        .sync_all()
        .map_err(|err| format!("failed to sync temp file: {err}"))?;
    tmp.persist(path)
        .map_err(|err| format!("failed to persist {}: {}", path.display(), err.error))?;
    Ok(())
}

fn destroy_oauth_popups(app: &tauri::AppHandle, parent_label: &str) {
    let prefix = format!("{parent_label}-oauth-");
    for (label, win) in app.webview_windows() {
        if label.starts_with(&prefix) {
            let _ = win.destroy();
        }
    }
}

fn is_login_or_auth_path(url: &Url) -> bool {
    let lower = url.path().to_ascii_lowercase();
    lower.contains("/login")
        || lower.contains("/signin")
        || lower.contains("/sign-in")
        || lower.contains("/auth")
        || lower.contains("/oauth")
}

fn build_extractor_script(provider: ProviderId, nonce: &str) -> Option<String> {
    let nonce_lit = serde_json::to_string(nonce).unwrap_or_else(|_| "\"\"".to_owned());
    let body = match provider {
        ProviderId::ClaudePro => claude_extractor_body(),
        ProviderId::ChatGptPlus => chatgpt_extractor_body(),
        ProviderId::GrokUltra => grok_extractor_body(),
        ProviderId::GoogleUltra => gemini_extractor_body(),
        ProviderId::OpenCodeGo => opencode_extractor_body(),
        _ => return None,
    };
    Some(format!(
        r#"(function(){{
  var NONCE={nonce_lit};
  var runId=(window.__paceRunId=(window.__paceRunId||0)+1);
  function emit(p){{
    if(runId!==window.__paceRunId)return;
    var prev=document.title||'';
    document.title='{TELEMETRY_TITLE_PREFIX}'+NONCE+':'+JSON.stringify(p);
    setTimeout(function(){{
      if(document.title&&document.title.indexOf('{TELEMETRY_TITLE_PREFIX}')===0){{document.title=prev;}}
    }},150);
  }}
  function hasChallenge(){{
    var t=(document.title||'').toLowerCase();
    if(t.indexOf('just a moment')!==-1||t.indexOf('attention required')!==-1)return true;
    return !!document.querySelector('#challenge-form,.cf-browser-verification,.cf-turnstile,input[name="cf-turnstile-response"],iframe[src*="challenges.cloudflare.com"]');
  }}
  async function run(){{
    if(runId!==window.__paceRunId)return;
    if(hasChallenge()){{emit({{status:'challenge_required',note:'Browser verification required — complete check or Reconnect'}});return;}}
    {body}
  }}
  setTimeout(function(){{run().catch(function(){{}});}},750);
}})();"#
    ))
}

const fn claude_extractor_body() -> &'static str {
    r"
    if(location.hostname!=='claude.ai')return;
    var r=await fetch('/api/organizations',{credentials:'include',headers:{Accept:'application/json'}});
    if(r.status===401){emit({status:'auth_required',note:'Sign in to Claude'});return;}
    if(r.status===403||(r.headers.get('cf-mitigated')||'')==='challenge'){
      var ct=(r.headers.get('content-type')||'').toLowerCase();
      if(ct.indexOf('html')!==-1||(r.headers.get('cf-mitigated')||'')==='challenge'){
        emit({status:'challenge_required',note:'Browser verification required — click Reconnect'});
      }else{
        emit({status:'auth_required',note:'Sign in to Claude'});
      }
      return;
    }
    var ctOrg=(r.headers.get('content-type')||'').toLowerCase();
    if(!r.ok||ctOrg.indexOf('json')===-1)return;
    var orgs=await r.json();
    if(!Array.isArray(orgs)||orgs.length===0){emit({status:'auth_required',note:'Sign in to Claude'});return;}
    var org=orgs.find(function(o){return Array.isArray(o.capabilities)&&o.capabilities.indexOf('chat')!==-1;})||orgs[0];
    if(!org||!org.uuid)return;
    var hint=null;
    var caps=Array.isArray(org.capabilities)?org.capabilities.join(' '):'';
    var tier=typeof org.rate_limit_tier==='string'?org.rate_limit_tier:'';
    var claudeTokens=(caps+' '+tier).toLowerCase().split(/[^a-z0-9]+/);
    if(claudeTokens.indexOf('enterprise')!==-1)hint='enterprise';
    else if(claudeTokens.indexOf('team')!==-1)hint='team';
    else if(claudeTokens.indexOf('max')!==-1)hint='max';
    else if(claudeTokens.indexOf('pro')!==-1||claudeTokens.indexOf('claudepro')!==-1)hint='pro';
    else if(claudeTokens.indexOf('free')!==-1)hint='free';
    var uRes=await fetch('/api/organizations/'+encodeURIComponent(org.uuid)+'/usage?cedar_ember=1',{credentials:'include',headers:{Accept:'application/json'}});
    if(uRes.status===400){
      uRes=await fetch('/api/organizations/'+encodeURIComponent(org.uuid)+'/usage',{credentials:'include',headers:{Accept:'application/json'}});
    }
    if(uRes.status===401){emit({status:'auth_required',note:'Sign in to Claude'});return;}
    if(uRes.status===403||(uRes.headers.get('cf-mitigated')||'')==='challenge'){
      var uct=(uRes.headers.get('content-type')||'').toLowerCase();
      if(uct.indexOf('html')!==-1||(uRes.headers.get('cf-mitigated')||'')==='challenge'){
        emit({status:'challenge_required',note:'Browser verification required — click Reconnect'});
      }else{
        emit({status:'auth_required',note:'Sign in to Claude'});
      }
      return;
    }
    if(uRes.status===429||uRes.status>=500)return;
    if(uRes.status===404){emit({status:'unsupported',plan_hint:hint,note:'Claude web did not expose quota meters for this plan'});return;}
    var uCtOk=(uRes.headers.get('content-type')||'').toLowerCase();
    if(!uRes.ok||uCtOk.indexOf('json')===-1)return;
    var u=await uRes.json();
    function pickWin(w){
      if(!w||typeof w!=='object')return null;
      return {utilization:typeof w.utilization==='number'?w.utilization:null,resets_at:w.resets_at??null};
    }
    function capStr(v,n){return typeof v==='string'?v.slice(0,n):null;}
    function capTs(v){return typeof v==='number'?v:(typeof v==='string'?v.slice(0,64):null);}
    function pickCedarEmber(ce){
      if(!ce||typeof ce!=='object')return null;
      var rawGrants=Array.isArray(ce.grants)?ce.grants.slice(0,16):[];
      var grants=rawGrants.filter(function(g){return g&&typeof g==='object';}).map(function(g){
        return {
          label:capStr(g.label,64),
          resets_left:typeof g.resets_left==='number'?g.resets_left:null,
          starts_at:capTs(g.starts_at),
          ends_at:capTs(g.ends_at),
          clears:Array.isArray(g.clears)?g.clears.filter(function(c){return typeof c==='string';}).map(function(c){return c.slice(0,32);}).slice(0,8):[],
          paused:typeof g.paused==='boolean'?g.paused:null,
          usable_now:typeof g.usable_now==='boolean'?g.usable_now:null,
          use_requires_limit:typeof g.use_requires_limit==='boolean'?g.use_requires_limit:null
        };
      });
      return {
        eligible:typeof ce.eligible==='boolean'?ce.eligible:null,
        resets_left_total:typeof ce.resets_left_total==='number'?ce.resets_left_total:null,
        cooldown_until:capTs(ce.cooldown_until),
        grants:grants
      };
    }
    emit({
      status:'ok',
      plan_hint:hint,
      usage:{
        five_hour:pickWin(u.five_hour),
        seven_day:pickWin(u.seven_day),
        seven_day_sonnet:pickWin(u.seven_day_sonnet),
        seven_day_opus:pickWin(u.seven_day_opus)
      },
      cedar_ember:pickCedarEmber(u.cedar_ember)
    });
    "
}

const fn chatgpt_extractor_body() -> &'static str {
    r"
    if(location.hostname!=='chatgpt.com')return;
    var sr=await fetch('/api/auth/session',{credentials:'include',headers:{Accept:'application/json'}});
    if(sr.status===401){emit({status:'auth_required',note:'Sign in to ChatGPT'});return;}
    if(sr.status===403||(sr.headers.get('cf-mitigated')||'')==='challenge'){
      var sct403=(sr.headers.get('content-type')||'').toLowerCase();
      if(sct403.indexOf('html')!==-1||(sr.headers.get('cf-mitigated')||'')==='challenge'){
        emit({status:'challenge_required',note:'Browser verification required — click Reconnect'});
      }else{
        emit({status:'auth_required',note:'Sign in to ChatGPT'});
      }
      return;
    }
    var sct=(sr.headers.get('content-type')||'').toLowerCase();
    if(!sr.ok||sct.indexOf('json')===-1)return;
    var sess=await sr.json();
    var bearer=sess&&typeof sess.accessToken==='string'?sess.accessToken:null;
    if(!bearer){emit({status:'auth_required',note:'Sign in to ChatGPT'});return;}
    var ur=await fetch('/backend-api/wham/usage',{credentials:'include',headers:{Accept:'application/json',Authorization:'Bearer '+bearer}});
    if(ur.status===401){emit({status:'auth_required',note:'Sign in to ChatGPT'});return;}
    if(ur.status===403||(ur.headers.get('cf-mitigated')||'')==='challenge'){
      var uct403=(ur.headers.get('content-type')||'').toLowerCase();
      if(uct403.indexOf('html')!==-1||(ur.headers.get('cf-mitigated')||'')==='challenge'){
        emit({status:'challenge_required',note:'Browser verification required — click Reconnect'});
      }else{
        emit({status:'auth_required',note:'Sign in to ChatGPT'});
      }
      return;
    }
    if(ur.status===429||ur.status>=500)return;
    if(ur.status===404){
      var fallbackPlan=(sess.account&&typeof sess.account.planType==='string')?sess.account.planType:null;
      emit({status:'unsupported',plan_type:fallbackPlan,note:'ChatGPT web did not expose quota meters for this plan'});
      return;
    }
    var uCtOk=(ur.headers.get('content-type')||'').toLowerCase();
    if(!ur.ok||uCtOk.indexOf('json')===-1)return;
    var u=await ur.json();
    var rl=(u&&u.rate_limit)||u||{};
    function pickCg(w){
      if(!w||typeof w!=='object')return null;
      return {
        used_percent:typeof w.used_percent==='number'?w.used_percent:null,
        limit_window_seconds:typeof w.limit_window_seconds==='number'?w.limit_window_seconds:null,
        reset_at:w.reset_at??null,
        reset_after_seconds:typeof w.reset_after_seconds==='number'?w.reset_after_seconds:null
      };
    }
    function capStr(v,n){return typeof v==='string'?v.slice(0,n):null;}
    function capTs(v){return typeof v==='number'?v:(typeof v==='string'?v.slice(0,64):null);}
    function pickResetCredits(rc){
      if(!rc||typeof rc!=='object')return null;
      var count=typeof rc.available_count==='number'?rc.available_count:(typeof rc.availableCount==='number'?rc.availableCount:null);
      var rawCredits=Array.isArray(rc.credits)?rc.credits.slice(0,16):null;
      var credits=rawCredits?rawCredits.filter(function(c){return c&&typeof c==='object';}).map(function(c){
        return {
          status:capStr(c.status,32),
          reset_type:capStr(c.reset_type,48)??capStr(c.resetType,48),
          expires_at:capTs(c.expires_at??c.expiresAt),
          title:capStr(c.title,64)
        };
      }):null;
      return {available_count:count,credits:credits};
    }
    var rawCredits=(u&&(u.rate_limit_reset_credits||u.rateLimitResetCredits))||null;
    if(!rawCredits){
      try{
        var cr=await fetch('/backend-api/wham/rate-limit-reset-credits',{credentials:'include',headers:{Accept:'application/json',Authorization:'Bearer '+bearer}});
        var cCt=(cr.headers.get('content-type')||'').toLowerCase();
        if(cr.ok&&cCt.indexOf('json')!==-1){
          rawCredits=await cr.json();
        }
      }catch(e){}
    }
    emit({
      status:'ok',
      plan_type:(u&&u.plan_type)||(sess.account&&sess.account.planType)||null,
      primary_window:pickCg(rl.primary_window),
      secondary_window:pickCg(rl.secondary_window),
      rate_limit_reset_credits:pickResetCredits(rawCredits)
    });
    "
}

const fn grok_extractor_body() -> &'static str {
    r#"
    if(location.hostname!=='grok.com')return;
    var r=await fetch('/rest/rate-limits',{credentials:'include',headers:{Accept:'application/json'}});
    if(r.status===401){emit({status:'auth_required',note:'Sign in to Grok'});return;}
    if(r.status===403||(r.headers.get('cf-mitigated')||'')==='challenge'){
      var ct403=(r.headers.get('content-type')||'').toLowerCase();
      if(ct403.indexOf('html')!==-1||(r.headers.get('cf-mitigated')||'')==='challenge'){
        emit({status:'challenge_required',note:'Browser verification required — click Reconnect'});
      }else{
        emit({status:'auth_required',note:'Sign in to Grok'});
      }
      return;
    }
    if(r.status===429||r.status>=500)return;
    var ct=(r.headers.get('content-type')||'').toLowerCase();
    if(r.ok&&ct.indexOf('json')!==-1){
      var g=await r.json();
      function capStr(v,n){return typeof v==='string'?v.slice(0,n):null;}
      function capTs(v){return typeof v==='number'?v:(typeof v==='string'?v.slice(0,64):null);}
      function pickGrokResets(v){
        if(typeof v==='number'&&isFinite(v)&&v>0)return v;
        if(!v||typeof v!=='object')return null;
        if(Array.isArray(v)){
          return v.slice(0,16).filter(function(x){return x&&typeof x==='object';}).map(function(x){
            return {
              status:capStr(x.status,32),
              expires_at:capTs(x.expires_at??x.expiresAt??x.expire_time??x.expireTime),
              usable_now:typeof x.usable_now==='boolean'?x.usable_now:(typeof x.usableNow==='boolean'?x.usableNow:(typeof x.claimable==='boolean'?x.claimable:null)),
              requires_limit:typeof x.requires_limit==='boolean'?x.requires_limit:(typeof x.requiresLimit==='boolean'?x.requiresLimit:null),
              remaining_count:typeof x.remaining_count==='number'?x.remaining_count:(typeof x.remainingCount==='number'?x.remainingCount:(typeof x.resets_left==='number'?x.resets_left:(typeof x.count==='number'?x.count:null))),
              paused:typeof x.paused==='boolean'?x.paused:null,
              label:capStr(x.label??x.title??x.display_label??x.displayLabel,64)
            };
          });
        }
        var nested=Array.isArray(v.tokens)?v.tokens:(Array.isArray(v.credits)?v.credits:(Array.isArray(v.grants)?v.grants:(Array.isArray(v.resets)?v.resets:null)));
        if(nested)return pickGrokResets(nested);
        var cnt=typeof v.available_count==='number'?v.available_count:(typeof v.availableCount==='number'?v.availableCount:(typeof v.remaining_count==='number'?v.remaining_count:(typeof v.remainingCount==='number'?v.remainingCount:(typeof v.total_remaining==='number'?v.total_remaining:(typeof v.resets_left_total==='number'?v.resets_left_total:(typeof v.count==='number'?v.count:null))))));
        return {
          available_count:cnt,
          usable_now:typeof v.usable_now==='boolean'?v.usable_now:(typeof v.usableNow==='boolean'?v.usableNow:(typeof v.claimable==='boolean'?v.claimable:null)),
          requires_limit:typeof v.requires_limit==='boolean'?v.requires_limit:(typeof v.requiresLimit==='boolean'?v.requiresLimit:null),
          expires_at:capTs(v.expires_at??v.expiresAt??v.expire_time??v.expireTime),
          label:capStr(v.label??v.title??v.display_label??v.displayLabel,64)
        };
      }
      var rawGrokResets=g&&(g.resetTokens??g.reset_tokens??g.resetCredits??g.reset_credits??g.bankedResets??g.banked_resets??g.manualResets??g.manual_resets);
      emit({
        status:'ok',
        plan_label:'Grok',
        remaining_queries:typeof g.remainingQueries==='number'?g.remainingQueries:null,
        total_queries:typeof g.totalQueries==='number'?g.totalQueries:null,
        remaining_tokens:typeof g.remainingTokens==='number'?g.remainingTokens:null,
        total_tokens:typeof g.totalTokens==='number'?g.totalTokens:null,
        used_percent:typeof g.usedPercent==='number'?g.usedPercent:null,
        window_secs:typeof g.windowSizeSeconds==='number'?g.windowSizeSeconds:null,
        reset_after_seconds:typeof g.resetAfterSeconds==='number'?g.resetAfterSeconds:null,
        reset_tokens:pickGrokResets(rawGrokResets)
      });
      return;
    }
    var loginBtn=document.querySelector('a[href*="accounts.x.ai"],button[data-testid*="sign-in"]');
    if(loginBtn){emit({status:'auth_required',note:'Sign in to Grok'});return;}
    var signedInDom=document.querySelector('[data-testid="user-menu"],[data-testid="profile-button"],button[aria-label*="Account"],a[href*="/settings"]');
    if(!signedInDom)return;
    emit({status:'unsupported',plan_label:'Grok',note:'Grok web does not expose numeric quota meters yet — click Sync or use Grok CLI'});
    "#
}

const fn gemini_extractor_body() -> &'static str {
    r#"
    if(location.hostname!=='gemini.google.com')return;
    var hasSignIn=!!document.querySelector('a[href*="accounts.google.com/ServiceLogin"]');
    var hasAcct=!!document.querySelector('a[href*="accounts.google.com/SignOutOptions"],a[href*="myaccount.google.com"],img.gb_O,img.gb_P,img[src*="googleusercontent.com/ogw/"],img[src*="googleusercontent.com/a/"],a[aria-label*="Google Account"],button[aria-label*="Google Account"]');
    if(hasSignIn&&!hasAcct){emit({status:'auth_required',note:'Sign in to Gemini'});return;}
    if(!hasAcct){return;}
    emit({status:'unsupported',plan_label:'Google AI',note:'Gemini web does not expose numeric quota meters yet — use agy CLI for live Google AI quotas'});
    "#
}

const fn opencode_extractor_body() -> &'static str {
    r"
    if(location.origin!=='https://opencode.ai')return;
    function sameOcApi(u,ep){if(!u)return false;try{var p=new URL(u,location.origin);return p.origin==='https://opencode.ai'&&p.pathname===ep;}catch(_){return false;}}
    function isJsonCt(ct){var m=(ct||'').split(';')[0].trim().toLowerCase();return m==='application/json'||m.endsWith('+json');}
    var r=await fetch('https://opencode.ai/console/api/orgs',{credentials:'include',headers:{Accept:'application/json'}});
    if(!sameOcApi(r.url,'/console/api/orgs'))return;
    if(r.status===401){emit({status:'auth_required',note:'Sign in to OpenCode'});return;}
    if(r.status===403||(r.headers.get('cf-mitigated')||'')==='challenge'){
      var ct403=(r.headers.get('content-type')||'').toLowerCase();
      if(ct403.indexOf('html')!==-1||(r.headers.get('cf-mitigated')||'')==='challenge'){
        emit({status:'challenge_required',note:'Browser verification required — click Reconnect'});
      }else{
        emit({status:'auth_required',note:'Sign in to OpenCode'});
      }
      return;
    }
    if(!r.ok||!isJsonCt(r.headers.get('content-type')))return;
    var rawOrgs=await r.json();
    var list=Array.isArray(rawOrgs)?rawOrgs:(rawOrgs&&(Array.isArray(rawOrgs.orgs)?rawOrgs.orgs:(Array.isArray(rawOrgs.workspaces)?rawOrgs.workspaces:(Array.isArray(rawOrgs.data)?rawOrgs.data:[]))));
    var ids=[];
    var reserved={api:1,auth:1,login:1,logout:1,go:1,zen:1,settings:1,billing:1,new:1,invite:1,callback:1,workspace:1};
    var pm=location.pathname.match(/\/workspace\/([^\/?#]+)/)||location.pathname.match(/^\/console\/([^\/?#]+)/);
    if(pm&&pm[1]){
      var cand=pm[1];
      try{cand=decodeURIComponent(cand);}catch(_){}
      if(cand&&!reserved[cand.toLowerCase()])ids.push(cand);
    }
    for(var i=0;i<list.length;i++){
      var item=list[i];
      var oid=item&&(item.id||item.orgId||item.workspaceId);
      if(typeof oid==='string'&&oid&&ids.indexOf(oid)===-1)ids.push(oid);
    }
    if(ids.length===0){emit({status:'auth_required',note:'Sign in to OpenCode'});return;}
    function pickOc(m){
      if(!m||typeof m!=='object')return null;
      return {
        percent:typeof m.percent==='number'?m.percent:null,
        used_percent:typeof m.usedPercent==='number'?m.usedPercent:(typeof m.used_percent==='number'?m.used_percent:null),
        used_micro_cents:m.usedMicroCents??m.used_micro_cents??null,
        limit_micro_cents:m.limitMicroCents??m.limit_micro_cents??null,
        resets_at:m.resetsAt??m.resets_at??null
      };
    }
    var sawOk=false;
    var sawInconclusive=false;
    for(var j=0;j<ids.length;j++){
      var sr=await fetch('https://opencode.ai/console/api/go/status',{credentials:'include',headers:{Accept:'application/json','x-org-id':ids[j]}});
      if(!sameOcApi(sr.url,'/console/api/go/status')){sawInconclusive=true;continue;}
      if(sr.status===401){emit({status:'auth_required',note:'Sign in to OpenCode'});return;}
      if(sr.status===403||(sr.headers.get('cf-mitigated')||'')==='challenge'){
        var sct=(sr.headers.get('content-type')||'').toLowerCase();
        if(sct.indexOf('html')!==-1||(sr.headers.get('cf-mitigated')||'')==='challenge'){
          emit({status:'challenge_required',note:'Browser verification required — click Reconnect'});
          return;
        }
        sawInconclusive=true;
        continue;
      }
      var jsonCt=isJsonCt(sr.headers.get('content-type'));
      if(sr.status===404){if(!jsonCt){sawInconclusive=true;}continue;}
      if(sr.status===429)return;
      if(sr.status>=500){sawInconclusive=true;continue;}
      if(!sr.ok||!jsonCt){sawInconclusive=true;continue;}
      sawOk=true;
      var st=await sr.json();
      var acc=(st&&st.access)||null;
      var meters=(acc&&acc.meters)||(st&&st.meters)||(st&&st.usage)||null;
      if(meters&&(meters.fiveHour||meters.rolling||meters.week||meters.weekly||meters.month||meters.monthly)){
        emit({
          status:'ok',
          plan_label:'OpenCode Go',
          ends_at:(acc&&acc.endsAt)||null,
          five_hour:pickOc(meters.fiveHour||meters.rolling),
          weekly:pickOc(meters.week||meters.weekly),
          monthly:pickOc(meters.month||meters.monthly)
        });
        return;
      }
    }
    if(sawInconclusive)return;
    emit({status:'unsupported',plan_label:'OpenCode',note:sawOk?'No active OpenCode Go quota meters found for this workspace':'No active OpenCode Go subscription found on this account'});
    "
}

fn build_oauth_popup(
    app: &tauri::AppHandle,
    parent_label: &str,
    popup_idx: u64,
    url: &Url,
    features: tauri::webview::NewWindowFeatures,
    spec: &'static WebConnectorSpec,
    session_dir: &Path,
) -> NewWindowResponse<tauri::Wry> {
    if !is_popup_open_allowed(url, spec) {
        let scheme = url.scheme();
        let host = url.host_str().unwrap_or("<none>");
        eprintln!(
            "pace-desktop: blocked {} OAuth popup to `{scheme}://{host}`",
            spec.site_label
        );
        return NewWindowResponse::Deny;
    }
    let Ok(blank) = "about:blank".parse() else {
        return NewWindowResponse::Deny;
    };
    let popup_label = format!("{parent_label}-oauth-{popup_idx}");
    let title = url
        .host_str()
        .map_or_else(|| spec.window_title.to_owned(), |h| format!("{h} — pace"));
    let popup_builder = WebviewWindowBuilder::new(app, popup_label, WebviewUrl::External(blank))
        .window_features(features)
        .data_directory(session_dir.to_path_buf())
        .profile_identifier(spec.profile_id)
        .title(title)
        .on_navigation(move |nav_url| {
            let allowed = is_popup_navigation_allowed(nav_url, spec);
            if !allowed {
                let scheme = nav_url.scheme();
                let host = nav_url.host_str().unwrap_or("<none>");
                eprintln!(
                    "pace-desktop: blocked {} OAuth popup navigation to `{scheme}://{host}`",
                    spec.site_label
                );
            }
            allowed
        })
        .on_new_window(|_, _| NewWindowResponse::Deny);
    #[cfg(target_os = "macos")]
    let popup_builder = popup_builder.user_agent(macos_safari_user_agent());
    match popup_builder.build() {
        Ok(window) => NewWindowResponse::Create { window },
        Err(err) => {
            eprintln!("pace-desktop: failed to create OAuth popup window: {err}");
            NewWindowResponse::Deny
        }
    }
}

enum SlotAcquisition {
    FocusedExisting,
    Claimed { window_label: String, nonce: String },
}

fn claim_or_focus_window_slot(
    app: &tauri::AppHandle,
    manager: &WebConnectorManager,
    provider: ProviderId,
    spec: &'static WebConnectorSpec,
    visible: bool,
    require_connected: bool,
) -> Result<SlotAcquisition, String> {
    let mut nonce = generate_hex_nonce()?;
    let mut window_label = manager.next_window_label(spec);
    let replace_stale = match manager.claim_attempt_slot(
        provider,
        visible,
        require_connected,
        &window_label,
        &nonce,
    ) {
        ClaimOutcome::Rejected(reason) => return Err(reason),
        ClaimOutcome::FocusExisting(existing_label) => {
            if let Some(existing) = app.get_webview_window(&existing_label) {
                let _ = existing.show();
                let _ = existing.set_focus();
                return Ok(SlotAcquisition::FocusedExisting);
            }
            manager.clear_missing_interactive_label(provider, &existing_label);
            nonce = generate_hex_nonce()?;
            window_label = manager.next_window_label(spec);
            match manager.claim_attempt_slot(
                provider,
                visible,
                require_connected,
                &window_label,
                &nonce,
            ) {
                ClaimOutcome::Proceed { replace_stale, .. } => replace_stale,
                ClaimOutcome::Rejected(reason) => return Err(reason),
                ClaimOutcome::FocusExisting(_) => {
                    return Err("Sign-in window is already opening".to_owned());
                }
            }
        }
        ClaimOutcome::Proceed { replace_stale, .. } => replace_stale,
    };

    if let Some(stale_label) = replace_stale {
        destroy_oauth_popups(app, &stale_label);
        if let Some(stale) = app.get_webview_window(&stale_label) {
            let _ = stale.destroy();
        }
    }

    Ok(SlotAcquisition::Claimed {
        window_label,
        nonce,
    })
}

fn build_connector_webview(
    app: &tauri::AppHandle,
    provider: ProviderId,
    spec: &'static WebConnectorSpec,
    visible: bool,
    window_label: &str,
    nonce: &str,
    session_dir: PathBuf,
) -> Result<(tauri::WebviewWindow, Arc<String>), String> {
    let start_url: Url = spec
        .start_url
        .parse()
        .map_err(|err| format!("invalid connector start URL `{}`: {err}", spec.start_url))?;

    let extractor = Arc::new(build_extractor_script(provider, nonce).ok_or_else(|| {
        format!(
            "provider `{}` has no web extractor script",
            provider.cli_slug()
        )
    })?);
    let oauth_seq = Arc::new(AtomicU64::new(1));
    let app_for_popup = app.clone();
    let parent_label_for_popup = window_label.to_owned();
    let session_dir_for_popup = session_dir.clone();
    let extractor_on_load = Arc::clone(&extractor);
    let app_for_page_load = app.clone();
    let label_for_page_load = window_label.to_owned();
    let nonce_for_page_load = nonce.to_owned();
    let app_for_title = app.clone();
    let label_for_title = window_label.to_owned();

    let builder = WebviewWindowBuilder::new(app, window_label, WebviewUrl::External(start_url))
        .title(spec.window_title)
        .inner_size(460.0, 680.0)
        .center()
        .visible(visible)
        .focused(visible)
        .skip_taskbar(!visible)
        .data_directory(session_dir)
        .profile_identifier(spec.profile_id)
        .on_navigation(move |url| {
            let allowed = is_navigation_allowed(url, spec);
            if !allowed {
                let scheme = url.scheme();
                let host = url.host_str().unwrap_or("<none>");
                eprintln!(
                    "pace-desktop: blocked {} sign-in navigation to `{scheme}://{host}`",
                    spec.site_label
                );
            }
            allowed
        })
        .on_new_window(move |url, features| {
            if !visible {
                return NewWindowResponse::Deny;
            }
            let idx = oauth_seq.fetch_add(1, Ordering::Relaxed);
            build_oauth_popup(
                &app_for_popup,
                &parent_label_for_popup,
                idx,
                &url,
                features,
                spec,
                &session_dir_for_popup,
            )
        })
        .on_page_load(move |win, payload| {
            if payload.event() != PageLoadEvent::Finished {
                return;
            }
            if should_run_extractor_on_page_load(visible, payload.url(), spec) {
                let _ = win.eval(extractor_on_load.as_str());
            } else if !visible && payload.url().scheme() == "https" {
                let app_clone = app_for_page_load.clone();
                let label = label_for_page_load.clone();
                let nonce_owned = nonce_for_page_load.clone();
                drop(tauri::async_runtime::spawn_blocking(move || {
                    let effect = app_clone
                        .state::<WebConnectorManager>()
                        .commit_hidden_attention(
                            provider,
                            None,
                            &nonce_owned,
                            "Session expired — click Reconnect".to_owned(),
                        );
                    dispatch_title_effect(&app_clone, &label, effect);
                }));
            }
        })
        .on_document_title_changed(move |win, title| {
            if !title.starts_with(TELEMETRY_TITLE_PREFIX) {
                return;
            }
            let current_url = win.url().ok();
            let now_secs = SystemClock.now_unix_secs();
            let app_clone = app_for_title.clone();
            let label = label_for_title.clone();
            drop(tauri::async_runtime::spawn_blocking(move || {
                let effect = app_clone
                    .state::<WebConnectorManager>()
                    .handle_title_message(provider, &label, current_url.as_ref(), &title, now_secs);
                dispatch_title_effect(&app_clone, &label, effect);
            }));
        });
    #[cfg(target_os = "macos")]
    let builder = builder.user_agent(macos_safari_user_agent());

    let built = builder
        .build()
        .map_err(|err| format!("failed to create {} WebView: {err}", spec.site_label))?;
    Ok((built, extractor))
}

fn teardown_disconnect_cancelled_webview(
    app: &tauri::AppHandle,
    manager: &WebConnectorManager,
    provider: ProviderId,
    window_label: &str,
    built: &tauri::WebviewWindow,
    clear_browsing_data: bool,
    stale_session: (&Path, u64),
) {
    let (stale_dir, expected_generation) = stale_session;
    destroy_oauth_popups(app, window_label);
    if clear_browsing_data {
        let _ = built.clear_all_browsing_data();
    }
    let _ = built.destroy();
    if let Some(io_lock) = manager.provider_io_lock(provider) {
        let _io_guard = io_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if manager.session_dir_and_generation(provider).1 != expected_generation {
            let _ = remove_dir_all_with_retry(stale_dir, &DELETE_RETRY_BACKOFF_MS);
        }
    }
}

/// Opens (or focuses) the isolated interactive sign-in window or launches a hidden background sync.
///
/// # Errors
///
/// Returns an error if the provider has no connector spec, platform lacks isolated profile support,
/// slot validation fails, URL parsing fails, or window creation fails.
pub(super) fn open_connector_window(
    app: &tauri::AppHandle,
    provider: ProviderId,
    visible: bool,
    require_connected: bool,
) -> Result<(), String> {
    let Some(spec) = spec_for_provider(provider) else {
        return Err(format!(
            "provider `{}` does not support web sign-in",
            provider.cli_slug()
        ));
    };
    #[cfg(target_os = "macos")]
    ensure_platform_profile_isolation_supported()?;
    let manager = app.state::<WebConnectorManager>();

    let SlotAcquisition::Claimed {
        window_label,
        nonce,
    } = claim_or_focus_window_slot(app, &manager, provider, spec, visible, require_connected)?
    else {
        return Ok(());
    };

    let (session_dir, expected_generation) = {
        let Some(io_lock) = manager.provider_io_lock(provider) else {
            let _ = manager.finish_window_if_matching(provider, &nonce);
            return Err(format!(
                "provider `{}` has no web connector lock",
                provider.cli_slug()
            ));
        };
        let io_guard = io_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((dir, generation)) =
            manager.active_session_dir_and_generation(provider, &window_label, &nonce)
        else {
            return Err("Connector attempt was superseded or cancelled before launch".to_owned());
        };
        if let Err(err) = ensure_owner_dir_strict(&dir) {
            drop(io_guard);
            let _ = manager.finish_window_if_matching(provider, &nonce);
            return Err(err);
        }
        (dir, generation)
    };

    let _ = app.emit("pace://setup-updated", ());

    let (built, extractor) = match build_connector_webview(
        app,
        provider,
        spec,
        visible,
        &window_label,
        &nonce,
        session_dir.clone(),
    ) {
        Ok(pair) => pair,
        Err(err) => {
            let _ = manager.finish_window_if_matching(provider, &nonce);
            let _ = app.emit("pace://setup-updated", ());
            return Err(err);
        }
    };

    match manager.confirm_window_opened_if_active(
        provider,
        &window_label,
        &nonce,
        expected_generation,
    ) {
        WindowActivationOutcome::Active => {}
        WindowActivationOutcome::CancelledByDisconnect {
            clear_browsing_data,
        } => {
            teardown_disconnect_cancelled_webview(
                app,
                &manager,
                provider,
                &window_label,
                &built,
                clear_browsing_data,
                (&session_dir, expected_generation),
            );
            return Err("Sign-in attempt was cancelled by disconnect".to_owned());
        }
        WindowActivationOutcome::SupersededOrFinished => {
            destroy_oauth_popups(app, &window_label);
            let _ = built.destroy();
            return Err("Connector launch was superseded before activation".to_owned());
        }
    }

    attach_window_lifecycle(app, &built, provider, &window_label, &nonce);
    if visible {
        spawn_interactive_poll_loop(app.clone(), provider, window_label, nonce, extractor);
    } else {
        spawn_background_watchdog(app.clone(), provider, window_label, nonce);
    }
    Ok(())
}

fn dispatch_title_effect(app: &tauri::AppHandle, window_label: &str, effect: TitleMessageEffect) {
    let app_handle = app.clone();
    let label = window_label.to_owned();
    match effect {
        TitleMessageEffect::Ignored | TitleMessageEffect::StayOpenInteractive => {}
        TitleMessageEffect::CloseWindowAndRefresh { show_main } => {
            drop(tauri::async_runtime::spawn(async move {
                destroy_oauth_popups(&app_handle, &label);
                if let Some(win) = app_handle.get_webview_window(&label) {
                    let _ = win.destroy();
                }
                let _ = app_handle.emit("pace://setup-updated", ());
                crate::refresh_async(&app_handle);
                if show_main && !crate::focus_settings_if_visible(&app_handle) {
                    crate::show_popover(&app_handle);
                }
            }));
        }
        TitleMessageEffect::AbortHiddenSyncWithAttention => {
            drop(tauri::async_runtime::spawn(async move {
                destroy_oauth_popups(&app_handle, &label);
                if let Some(win) = app_handle.get_webview_window(&label) {
                    let _ = win.destroy();
                }
                let _ = app_handle.emit("pace://setup-updated", ());
                crate::refresh_async(&app_handle);
            }));
        }
    }
}

fn attach_window_lifecycle(
    app: &tauri::AppHandle,
    win: &tauri::WebviewWindow,
    provider: ProviderId,
    window_label: &str,
    nonce: &str,
) {
    let app_handle = app.clone();
    let label = window_label.to_owned();
    let nonce_owned = nonce.to_owned();
    win.on_window_event(move |event| {
        if matches!(
            event,
            WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed
        ) {
            destroy_oauth_popups(&app_handle, &label);
            if app_handle
                .state::<WebConnectorManager>()
                .finish_window_if_matching(provider, &nonce_owned)
            {
                let _ = app_handle.emit("pace://setup-updated", ());
            }
        }
    });
}

fn spawn_interactive_poll_loop(
    app: tauri::AppHandle,
    provider: ProviderId,
    window_label: String,
    nonce: String,
    extractor: Arc<String>,
) {
    let Some(spec) = spec_for_provider(provider) else {
        return;
    };
    thread::spawn(move || {
        let mut last_url: Option<String> = None;
        let mut unchanged_ticks = 0_u32;
        loop {
            thread::sleep(INTERACTIVE_POLL_INTERVAL);
            if !app.state::<WebConnectorManager>().is_window_epoch_active(
                provider,
                &window_label,
                &nonce,
            ) {
                break;
            }
            let Some(win) = app.get_webview_window(&window_label) else {
                break;
            };
            if let Ok(url) = win.url()
                && is_target_origin(&url, spec)
                && !is_login_or_auth_path(&url)
            {
                let current = url.as_str().to_owned();
                if last_url.as_deref() == Some(current.as_str()) {
                    unchanged_ticks = unchanged_ticks.saturating_add(1);
                    if !unchanged_ticks.is_multiple_of(2) {
                        continue;
                    }
                } else {
                    last_url = Some(current);
                    unchanged_ticks = 0;
                }
                let _ = win.eval(extractor.as_str());
            } else {
                unchanged_ticks = 0;
            }
        }
    });
}

fn spawn_background_watchdog(
    app: tauri::AppHandle,
    provider: ProviderId,
    window_label: String,
    nonce: String,
) {
    thread::spawn(move || {
        thread::sleep(BACKGROUND_WATCHDOG_TIMEOUT);
        if app
            .state::<WebConnectorManager>()
            .finish_window_if_matching(provider, &nonce)
        {
            destroy_oauth_popups(&app, &window_label);
            if let Some(win) = app.get_webview_window(&window_label) {
                let _ = win.destroy();
            }
            let _ = app.emit("pace://setup-updated", ());
        }
    });
}

#[cfg(any(target_vendor = "apple", windows))]
async fn clear_platform_web_storage(
    app: &tauri::AppHandle,
    spec: &'static WebConnectorSpec,
    _old_session_dir: &Path,
    _cleared_active_webview: bool,
    _was_opened: bool,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    if ensure_platform_profile_isolation_supported().is_err() {
        return Ok(());
    }

    let mut last_err = match app.remove_profile(spec.profile_id).await {
        Ok(()) => return Ok(()),
        Err(err) => err.to_string(),
    };
    for &delay_ms in &PROFILE_RETRY_BACKOFF_MS {
        let _ = tauri::async_runtime::spawn_blocking(move || {
            thread::sleep(Duration::from_millis(delay_ms));
        })
        .await;
        match app.remove_profile(spec.profile_id).await {
            Ok(()) => return Ok(()),
            Err(err) => last_err = err.to_string(),
        }
    }
    Err(format!(
        "failed to clear isolated WebView profile: {last_err}"
    ))
}

#[cfg(not(any(target_vendor = "apple", windows)))]
async fn clear_platform_web_storage(
    app: &tauri::AppHandle,
    spec: &'static WebConnectorSpec,
    old_session_dir: &Path,
    cleared_active_webview: bool,
    was_opened: bool,
) -> Result<(), String> {
    if cleared_active_webview || (!was_opened && !old_session_dir.exists()) {
        return Ok(());
    }
    let Ok(blank) = "about:blank".parse::<Url>() else {
        return Ok(());
    };
    let cleanup_label = app.state::<WebConnectorManager>().next_window_label(spec);
    let win = WebviewWindowBuilder::new(
        app,
        format!("{cleanup_label}-cleanup"),
        WebviewUrl::External(blank),
    )
    .visible(false)
    .focused(false)
    .skip_taskbar(true)
    .data_directory(old_session_dir.to_path_buf())
    .profile_identifier(spec.profile_id)
    .on_navigation(|url| url.as_str() == "about:blank")
    .on_new_window(|_, _| NewWindowResponse::Deny)
    .build()
    .map_err(|err| format!("failed to open Linux cleanup WebView: {err}"))?;

    let clear_res = win
        .clear_all_browsing_data()
        .map_err(|err| format!("failed to queue Linux browsing data reset: {err}"));
    let _ =
        tauri::async_runtime::spawn_blocking(|| thread::sleep(Duration::from_millis(150))).await;
    let _ = win.destroy();
    let _ =
        tauri::async_runtime::spawn_blocking(|| thread::sleep(Duration::from_millis(200))).await;
    clear_res
}

fn format_disconnect_cleanup_result(
    telemetry_error: Option<String>,
    storage_errors: &[String],
) -> Result<(), String> {
    match (telemetry_error, storage_errors.is_empty()) {
        (None, true) => Ok(()),
        (Some(tel_err), true) => Err(format!(
            "Isolated browser session was cleared, but telemetry cache could not be removed ({tel_err}) — click Disconnect again or restart pace"
        )),
        (None, false) => Err(format!(
            "Telemetry cache cleared, but isolated browser storage could not be completely removed ({}) — click Disconnect again or restart pace",
            storage_errors.join("; ")
        )),
        (Some(tel_err), false) => Err(format!(
            "Disconnect cleanup was incomplete (telemetry cache: {tel_err}; browser storage: {}) — click Disconnect again or restart pace",
            storage_errors.join("; ")
        )),
    }
}

/// Disconnects `provider`, clears its isolated browsing profile & cookies, and removes its telemetry cache.
///
/// # Errors
///
/// Returns an error if disconnect is already running or removing the non-secret telemetry cache or
/// isolated profile/session storage fails.
pub(super) async fn disconnect_provider(
    app: &tauri::AppHandle,
    provider: ProviderId,
) -> Result<(), String> {
    let Some(spec) = spec_for_provider(provider) else {
        return Err(format!(
            "provider `{}` does not support web sign-in",
            provider.cli_slug()
        ));
    };

    let manager = app.state::<WebConnectorManager>();
    let plan = manager.begin_disconnect(provider)?;

    let mut storage_errors: Vec<String> = Vec::new();
    let mut cleared_active_webview = false;
    if let Some(label) = plan.active_label.as_deref() {
        destroy_oauth_popups(app, label);
        if let Some(win) = app.get_webview_window(label) {
            cleared_active_webview = true;
            if let Err(err) = win.clear_all_browsing_data() {
                storage_errors.push(format!("failed to queue browsing data reset: {err}"));
            }
            let _ =
                tauri::async_runtime::spawn_blocking(|| thread::sleep(Duration::from_millis(150)))
                    .await;
            let _ = win.destroy();
            let _ =
                tauri::async_runtime::spawn_blocking(|| thread::sleep(Duration::from_millis(200)))
                    .await;
        }
    }

    if let Err(err) = clear_platform_web_storage(
        app,
        spec,
        &plan.old_session_dir,
        cleared_active_webview,
        plan.was_opened,
    )
    .await
    {
        storage_errors.push(err);
    }

    let app_for_files = app.clone();
    let old_dir_for_files = plan.old_session_dir.clone();
    let prior_cleanup_failed = !storage_errors.is_empty();
    let report = tauri::async_runtime::spawn_blocking(move || {
        app_for_files
            .state::<WebConnectorManager>()
            .clear_provider_files(provider, &old_dir_for_files, prior_cleanup_failed)
    })
    .await
    .map_err(|err| format!("disconnect cleanup task failed: {err}"))?;
    let telemetry_error = report.telemetry_error;
    storage_errors.extend(report.storage_errors);

    if telemetry_error.is_some() || !storage_errors.is_empty() {
        manager.mark_disconnect_incomplete(
            provider,
            "Session cleanup incomplete — click Disconnect to retry".to_owned(),
        );
    }
    drop(plan);

    let _ = app.emit("pace://setup-updated", ());
    crate::refresh_async(app);

    format_disconnect_cleanup_result(telemetry_error, &storage_errors)
}

const fn web_connector_cycle_remaining(cycle_elapsed: Duration) -> Duration {
    BACKGROUND_SYNC_INTERVAL.saturating_sub(cycle_elapsed)
}

/// Spawns gentle staggered hidden background syncs for already-connected web providers.
pub(super) fn spawn_web_connector_poller(app: tauri::AppHandle) {
    thread::spawn(move || {
        thread::sleep(CONNECT_INITIAL_DELAY);
        loop {
            let cycle_start = Instant::now();
            let providers = app
                .state::<WebConnectorManager>()
                .connected_providers_for_poll();
            for (idx, provider) in providers.into_iter().enumerate() {
                if idx > 0 {
                    thread::sleep(BACKGROUND_PROVIDER_SPACING);
                }
                if let Err(err) = open_connector_window(&app, provider, false, true) {
                    eprintln!(
                        "pace-desktop: skipped {} background web sync: {err}",
                        provider.cli_slug()
                    );
                }
            }
            let remaining = web_connector_cycle_remaining(cycle_start.elapsed());
            if !remaining.is_zero() {
                thread::sleep(remaining);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{
        ActiveWindowMode, ClaimOutcome, CommitTelemetryOutcome, TELEMETRY_TITLE_PREFIX,
        TitleMessageEffect, WebConnectorManager, WindowActivationOutcome, build_extractor_script,
        format_disconnect_cleanup_result, format_macos_safari_user_agent, is_navigation_allowed,
        is_popup_navigation_allowed, is_popup_open_allowed, is_target_origin,
        macos_version_supports_isolated_profiles, parse_macos_product_version_major,
        sanitize_safari_short_version, should_clear_browsing_data_on_cancel,
        should_run_extractor_on_page_load, spec_for_provider,
    };
    use pace_core::ProviderId;
    use pace_providers::setup::WebConnectorState;
    use pace_providers::web_telemetry::{WEB_CONNECTOR_PROVIDERS, web_telemetry_path};
    use std::fs;
    use tauri::Url;
    use tempfile::TempDir;

    #[test]
    fn extractor_scripts_emit_valid_unescaped_js_for_all_providers() {
        let nonce = "0123456789abcdef0123456789abcdef";
        for body in [
            super::claude_extractor_body(),
            super::chatgpt_extractor_body(),
            super::grok_extractor_body(),
            super::gemini_extractor_body(),
            super::opencode_extractor_body(),
        ] {
            assert!(!body.contains("{{"));
            assert_eq!(body.matches('{').count(), body.matches('}').count());
            assert_eq!(body.matches('(').count(), body.matches(')').count());
        }
        for provider in WEB_CONNECTOR_PROVIDERS {
            let Some(script) = build_extractor_script(provider, nonce) else {
                continue;
            };
            assert!(script.contains(nonce));
            assert!(!script.contains("{{"));
            assert!(!script.contains("usage:{{"));
            assert_eq!(script.matches('{').count(), script.matches('}').count());
            assert_eq!(script.matches('(').count(), script.matches(')').count());
            assert!(!script.contains("\"\"accounts."));
            assert!(!script.contains("\"\"cf-turnstile-response\"\""));
        }
        assert!(build_extractor_script(ProviderId::GitHubCopilot, nonce).is_none());
        assert!(spec_for_provider(ProviderId::GitHubCopilot).is_none());
        for optional in ProviderId::OPTIONAL_BUILTIN {
            assert!(build_extractor_script(optional, nonce).is_none());
            assert!(spec_for_provider(optional).is_none());
        }
        if let Ok(custom) = pace_core::CustomProviderId::new("my-api") {
            let id = ProviderId::Custom(custom);
            assert!(build_extractor_script(id, nonce).is_none());
            assert!(spec_for_provider(id).is_none());
        }
    }

    #[test]
    fn navigation_and_target_origin_enforce_https_subframes_and_host_allowlists()
    -> Result<(), Box<dyn std::error::Error>> {
        let spec = spec_for_provider(ProviderId::ClaudePro).ok_or("missing Claude spec")?;

        let target: Url = "https://claude.ai/settings/usage".parse()?;
        assert!(is_target_origin(&target, spec));
        assert!(is_navigation_allowed(&target, spec));

        let console_sso: Url = "https://console.anthropic.com/login".parse()?;
        assert!(!is_target_origin(&console_sso, spec));
        assert!(is_navigation_allowed(&console_sso, spec));

        for allowed_subframe in [
            "about:blank",
            "about:blank#turnstile",
            "about:srcdoc",
            "blob:https://claude.ai/550e8400-e29b-41d4-a716-446655440000",
            "https://www.google.com/recaptcha/api2/anchor",
            "https://www.recaptcha.net/recaptcha/enterprise/anchor",
            "https://newassets.hcaptcha.com/captcha/v1/checkbox.html",
            "https://apis.google.com/js/api.js",
            "https://consent.google.com/m",
            "https://challenges.cloudflare.com/turnstile/v0/api.js",
            "https://js.stripe.com/v3/m-outer.html",
            "https://m.stripe.network/inner.html",
        ] {
            let url: Url = allowed_subframe.parse()?;
            assert!(!is_target_origin(&url, spec));
            assert!(
                is_navigation_allowed(&url, spec),
                "expected allowance for `{allowed_subframe}`"
            );
        }

        for rejected in [
            "about:config",
            "http://claude.ai/settings/usage",
            "https://claude.ai:8443/settings/usage",
            "https://evilclaude.ai/settings/usage",
            "https://evil.example.com/oauth",
            "https://www.google.com/search?q=escape",
            "https://untrusted.okta.com/login",
            "https://untrusted.auth0.com/authorize",
            "https://untrusted.workos.com/sso",
            "https://dash.cloudflare.com/",
            "blob:http://claude.ai/123",
            "blob:https://evil.example.com/123",
            "javascript:alert(1)",
        ] {
            let url: Url = rejected.parse()?;
            assert!(
                !is_navigation_allowed(&url, spec),
                "expected rejection for `{rejected}`"
            );
            assert!(!is_target_origin(&url, spec));
        }

        let login_url: Url = "https://claude.ai/login".parse()?;
        assert!(!should_run_extractor_on_page_load(true, &login_url, spec));
        assert!(should_run_extractor_on_page_load(false, &login_url, spec));
        assert!(should_run_extractor_on_page_load(true, &target, spec));
        assert!(!should_run_extractor_on_page_load(true, &console_sso, spec));

        let oc_spec = spec_for_provider(ProviderId::OpenCodeGo).ok_or("missing OpenCode spec")?;
        let oc_ok: Url = "https://opencode.ai/console/wrk_123/go".parse()?;
        let oc_443: Url = "https://opencode.ai:443/console/wrk_123/go".parse()?;
        let oc_alt_port: Url = "https://opencode.ai:8443/console/wrk_123/go".parse()?;
        assert!(is_target_origin(&oc_ok, oc_spec));
        assert!(is_target_origin(&oc_443, oc_spec));
        assert!(!is_target_origin(&oc_alt_port, oc_spec));
        assert!(!is_navigation_allowed(&oc_alt_port, oc_spec));
        let oc_script = build_extractor_script(ProviderId::OpenCodeGo, "nonce-oc")
            .ok_or("missing oc script")?;
        assert!(oc_script.contains("location.origin!=='https://opencode.ai'"));
        assert!(oc_script.contains("match(/^\\/console\\/([^\\/?#]+)/)"));
        assert!(oc_script.contains("sameOcApi(sr.url,'/console/api/go/status')"));
        assert!(oc_script.contains("sawInconclusive=true;continue;"));
        assert!(oc_script.contains("if(sawInconclusive)return;"));
        Ok(())
    }

    #[test]
    fn oauth_popup_open_and_navigation_scopes_enforce_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let spec = spec_for_provider(ProviderId::ClaudePro).ok_or("missing Claude spec")?;
        // OAuth popup creation requires primary auth hosts only; subsequent popup navigations
        // allow narrow embedded IdP/reCAPTCHA verification frames while still blocking Stripe,
        // Turnstile, general www.google.com search, and untrusted hosts.
        assert!(is_popup_open_allowed(
            &"https://accounts.google.com/o/oauth2/v2/auth".parse()?,
            spec
        ));
        assert!(!is_popup_open_allowed(
            &"https://www.google.com/recaptcha/api2/anchor".parse()?,
            spec
        ));
        assert!(is_popup_navigation_allowed(
            &"https://accounts.google.com/o/oauth2/v2/auth".parse()?,
            spec
        ));
        assert!(is_popup_navigation_allowed(
            &"https://claude.ai/api/auth/callback".parse()?,
            spec
        ));
        assert!(is_popup_navigation_allowed(
            &"https://www.google.com/recaptcha/api2/anchor".parse()?,
            spec
        ));
        assert!(!is_popup_navigation_allowed(
            &"https://www.google.com/search?q=phish".parse()?,
            spec
        ));
        assert!(!is_popup_navigation_allowed(
            &"https://js.stripe.com/v3/m-outer.html".parse()?,
            spec
        ));
        assert!(!is_popup_navigation_allowed(
            &"https://challenges.cloudflare.com/turnstile/v0/api.js".parse()?,
            spec
        ));
        assert!(!is_popup_navigation_allowed(
            &"https://evil.example.com/phish".parse()?,
            spec
        ));
        Ok(())
    }

    #[test]
    fn safari_user_agent_and_macos_version_gate_work() {
        assert_eq!(
            sanitize_safari_short_version(" 27.2\n").as_deref(),
            Some("27.2")
        );
        assert_eq!(
            sanitize_safari_short_version("18.6.1").as_deref(),
            Some("18.6.1")
        );
        assert_eq!(sanitize_safari_short_version("27.2 (beta)"), None);
        assert_eq!(sanitize_safari_short_version(""), None);
        assert_eq!(
            format_macos_safari_user_agent(Some("27.2")),
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/27.2 Safari/605.1.15"
        );
        assert_eq!(
            format_macos_safari_user_agent(None),
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.6 Safari/605.1.15"
        );
        assert_eq!(parse_macos_product_version_major("14.6.1\n"), Some(14));
        assert_eq!(parse_macos_product_version_major("13.7"), Some(13));
        assert!(!macos_version_supports_isolated_profiles(13));
        assert!(macos_version_supports_isolated_profiles(14));
    }

    #[test]
    fn atomic_slot_claiming_prevents_toctou_and_cancel_reconnect_preserves_attention()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let mgr = WebConnectorManager::for_paths(
            tmp.path().join("web-connectors.json"),
            tmp.path().join("web-sessions"),
            Some(cache_root.clone()),
        );

        let bg_nonce = "11111111111111111111111111111111";
        let fg_nonce = "22222222222222222222222222222222";
        // Hidden sync requires connected account.
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, false, true, "bg-0", bg_nonce),
            ClaimOutcome::Rejected(_)
        ));

        // Interactive sign-in claims slot cleanly.
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, true, false, "fg-1", fg_nonce),
            ClaimOutcome::Proceed { .. }
        ));
        // Hidden sync cannot clobber open interactive sign-in.
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, false, false, "bg-1", bg_nonce),
            ClaimOutcome::Rejected(_)
        ));
        // Second interactive request returns FocusExisting rather than replacing slot.
        assert_eq!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, true, false, "fg-2", bg_nonce),
            ClaimOutcome::FocusExisting("fg-1".to_owned())
        );

        // Put provider into NeedsAttention, open Reconnect, then cancel without signing in.
        let target_url: Url = "https://claude.ai/settings/usage".parse()?;
        assert_eq!(
            mgr.handle_title_message(
                ProviderId::ClaudePro,
                "fg-1",
                Some(&target_url),
                &format!(
                    r#"{TELEMETRY_TITLE_PREFIX}{fg_nonce}:{{"status":"ok","plan_hint":"pro","usage":{{"five_hour":{{"utilization":20.0,"resets_at":1765009000}}}}}}"#
                ),
                1_765_000_000,
            ),
            TitleMessageEffect::CloseWindowAndRefresh { show_main: true }
        );
        let bg_nonce_2 = "33333333333333333333333333333333";
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, false, true, "bg-2", bg_nonce_2),
            ClaimOutcome::Proceed { .. }
        ));
        assert_eq!(
            mgr.commit_hidden_attention(
                ProviderId::ClaudePro,
                None,
                bg_nonce_2,
                "Session expired — click Reconnect".to_owned(),
            ),
            TitleMessageEffect::AbortHiddenSyncWithAttention
        );

        let reconn_nonce = "44444444444444444444444444444444";
        assert!(matches!(
            mgr.claim_attempt_slot(
                ProviderId::ClaudePro,
                true,
                false,
                "fg-reconn",
                reconn_nonce
            ),
            ClaimOutcome::Proceed { .. }
        ));
        assert!(matches!(
            mgr.status_list()[0].state,
            WebConnectorState::SigningIn
        ));
        assert!(mgr.finish_window_if_matching(ProviderId::ClaudePro, reconn_nonce));
        // Canceled Reconnect must keep NeedsAttention intact!
        assert!(matches!(
            mgr.status_list()[0].state,
            WebConnectorState::NeedsAttention { .. }
        ));
        let rfs = pace_providers::RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        // Mirror file is written into cache_root/pace/web-telemetry/<provider>.attention.json.
        assert!(
            pace_providers::web_telemetry::web_connector_attention_path(
                &cache_root,
                ProviderId::ClaudePro
            )
            .exists()
        );
        let mirrored = pace_providers::web_telemetry::load_web_connector_attention(
            &rfs,
            ProviderId::ClaudePro,
        );
        assert!(mirrored.is_some());
        Ok(())
    }

    #[test]
    fn disconnect_blocks_attempts_and_prevents_zombie_telemetry_resurrection()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let mgr = WebConnectorManager::for_paths(
            state_path,
            session_root.clone(),
            Some(cache_root.clone()),
        );

        let nonce = "0123456789abcdef0123456789abcdef";
        let label = "web-connect-claude-pro-1";
        let target_url: Url = "https://claude.ai/settings/usage".parse()?;
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, true, false, label, nonce),
            ClaimOutcome::Proceed { .. }
        ));
        let ok_payload = r#"{"status":"ok","plan_hint":"max","usage":{"five_hour":{"utilization":36.0,"resets_at":1765009000}}}"#;
        assert_eq!(
            mgr.handle_title_message(
                ProviderId::ClaudePro,
                label,
                Some(&target_url),
                &format!("{TELEMETRY_TITLE_PREFIX}{nonce}:{ok_payload}"),
                1_765_000_120,
            ),
            TitleMessageEffect::CloseWindowAndRefresh { show_main: true }
        );

        fs::create_dir_all(session_root.join("claude-pro"))?;
        let bg_nonce = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let bg_label = "web-connect-claude-pro-2";
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, false, true, bg_label, bg_nonce),
            ClaimOutcome::Proceed { .. }
        ));

        // Begin disconnect while bg_label holds the pre-disconnect nonce.
        let plan = mgr.begin_disconnect(ProviderId::ClaudePro)?;
        assert_eq!(plan.active_label.as_deref(), Some(bg_label));
        // Overlapping disconnect fails loudly while guard is held.
        assert!(mgr.begin_disconnect(ProviderId::ClaudePro).is_err());
        // Generation rotated so subsequent sessions get a fresh directory.
        assert_eq!(
            mgr.session_dir(ProviderId::ClaudePro),
            session_root.join("claude-pro-g1")
        );
        // Attempting a new background sync during disconnect is rejected immediately.
        assert!(matches!(
            mgr.claim_attempt_slot(
                ProviderId::ClaudePro,
                false,
                true,
                "bg-3",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            ),
            ClaimOutcome::Rejected(_)
        ));
        // Late title message from bg_label during/after disconnect must not resurrect telemetry!
        fs::create_dir_all(session_root.join("claude-pro-g2"))?;
        let report = mgr.clear_provider_files(ProviderId::ClaudePro, &plan.old_session_dir, false);
        assert_eq!(report.telemetry_error, None);
        assert_eq!(report.storage_errors, Vec::<String>::new());
        assert!(
            !pace_providers::web_telemetry::web_connector_attention_path(
                &cache_root,
                ProviderId::ClaudePro
            )
            .exists()
        );
        assert_eq!(
            mgr.handle_title_message(
                ProviderId::ClaudePro,
                bg_label,
                Some(&target_url),
                &format!("{TELEMETRY_TITLE_PREFIX}{bg_nonce}:{ok_payload}"),
                1_765_000_200,
            ),
            TitleMessageEffect::Ignored
        );
        assert!(!web_telemetry_path(&cache_root, ProviderId::ClaudePro).exists());
        assert!(!session_root.join("claude-pro").exists());
        assert!(!session_root.join("claude-pro-g2").exists());
        assert_eq!(mgr.status_list()[0].state, WebConnectorState::Disconnected);
        Ok(())
    }

    #[test]
    fn title_rejection_checks_nonce_and_origin_and_missing_cache_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let mgr =
            WebConnectorManager::for_paths(state_path, session_root.clone(), Some(cache_root));

        let nonce = "0123456789abcdef0123456789abcdef";
        let label = "web-connect-claude-pro-1";
        let target_url: Url = "https://claude.ai/settings/usage".parse()?;
        let other_origin: Url = "https://accounts.google.com/ServiceLogin".parse()?;
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, true, false, label, nonce),
            ClaimOutcome::Proceed { .. }
        ));
        let ok_payload = r#"{"status":"ok","plan_hint":"max","usage":{"five_hour":{"utilization":36.0,"resets_at":1765009000}}}"#;

        for (url_opt, title) in [
            (
                Some(&target_url),
                format!("{TELEMETRY_TITLE_PREFIX}ffffffffffffffffffffffffffffffff:{ok_payload}"),
            ),
            (
                Some(&other_origin),
                format!("{TELEMETRY_TITLE_PREFIX}{nonce}:{ok_payload}"),
            ),
            (
                None,
                format!("{TELEMETRY_TITLE_PREFIX}{nonce}:{ok_payload}"),
            ),
        ] {
            assert_eq!(
                mgr.handle_title_message(
                    ProviderId::ClaudePro,
                    label,
                    url_opt,
                    &title,
                    1_765_000_120
                ),
                TitleMessageEffect::Ignored
            );
        }

        // cache_root == None must never silently commit Connected.
        let no_cache_mgr =
            WebConnectorManager::for_paths(tmp.path().join("no-cache.json"), session_root, None);
        assert!(matches!(
            no_cache_mgr.claim_attempt_slot(ProviderId::ClaudePro, true, false, label, nonce),
            ClaimOutcome::Proceed { .. }
        ));
        assert_eq!(
            no_cache_mgr.handle_title_message(
                ProviderId::ClaudePro,
                label,
                Some(&target_url),
                &format!("{TELEMETRY_TITLE_PREFIX}{nonce}:{ok_payload}"),
                1_765_000_120,
            ),
            TitleMessageEffect::Ignored
        );
        assert_eq!(
            no_cache_mgr.status_list()[0].state,
            WebConnectorState::SigningIn
        );
        assert!(no_cache_mgr.finish_window_if_matching(ProviderId::ClaudePro, nonce));
        assert_eq!(
            no_cache_mgr.status_list()[0].state,
            WebConnectorState::Disconnected
        );
        Ok(())
    }

    #[test]
    fn watchdog_timeout_preserves_connected_telemetry() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let mgr =
            WebConnectorManager::for_paths(state_path, session_root, Some(cache_root.clone()));

        let nonce = "0123456789abcdef0123456789abcdef";
        let label = "web-connect-claude-pro-1";
        let target_url: Url = "https://claude.ai/settings/usage".parse()?;
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, true, false, label, nonce),
            ClaimOutcome::Proceed { .. }
        ));
        let ok_payload = r#"{"status":"ok","plan_hint":"max","usage":{"five_hour":{"utilization":36.0,"resets_at":1765009000}}}"#;
        assert_eq!(
            mgr.handle_title_message(
                ProviderId::ClaudePro,
                label,
                Some(&target_url),
                &format!("{TELEMETRY_TITLE_PREFIX}{nonce}:{ok_payload}"),
                1_765_000_120,
            ),
            TitleMessageEffect::CloseWindowAndRefresh { show_main: true }
        );
        assert!(web_telemetry_path(&cache_root, ProviderId::ClaudePro).exists());

        // Simulate background sync expiring via watchdog right before commit_telemetry_success:
        // connected telemetry must remain intact and commit must return IgnoredKeepTelemetry.
        let bg_nonce = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let bg_label = "web-connect-claude-pro-2";
        let ClaimOutcome::Proceed {
            epoch: bg_epoch, ..
        } = mgr.claim_attempt_slot(ProviderId::ClaudePro, false, true, bg_label, bg_nonce)
        else {
            return Err("expected background claim to proceed".into());
        };
        assert!(mgr.status_list()[0].syncing);
        assert!(mgr.finish_window_if_matching(ProviderId::ClaudePro, bg_nonce));
        assert!(!mgr.status_list()[0].syncing);
        assert_eq!(
            mgr.commit_telemetry_success(
                ProviderId::ClaudePro,
                bg_epoch,
                bg_nonce,
                1_765_000_180,
                None,
                false,
            ),
            CommitTelemetryOutcome::IgnoredKeepTelemetry
        );
        assert_eq!(
            mgr.handle_title_message(
                ProviderId::ClaudePro,
                bg_label,
                Some(&target_url),
                &format!("{TELEMETRY_TITLE_PREFIX}{bg_nonce}:{ok_payload}"),
                1_765_000_180,
            ),
            TitleMessageEffect::Ignored
        );
        assert!(web_telemetry_path(&cache_root, ProviderId::ClaudePro).exists());
        Ok(())
    }

    #[test]
    fn background_double_claim_rejected_and_activation_distinguishes_supersession_from_disconnect()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let mgr = WebConnectorManager::for_paths(state_path, session_root, Some(cache_root));

        let nonce = "0123456789abcdef0123456789abcdef";
        let label = "web-connect-claude-pro-1";
        let target_url: Url = "https://claude.ai/settings/usage".parse()?;
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, true, false, label, nonce),
            ClaimOutcome::Proceed { .. }
        ));
        let ok_payload = r#"{"status":"ok","plan_hint":"max","usage":{"five_hour":{"utilization":36.0,"resets_at":1765009000}}}"#;
        assert_eq!(
            mgr.handle_title_message(
                ProviderId::ClaudePro,
                label,
                Some(&target_url),
                &format!("{TELEMETRY_TITLE_PREFIX}{nonce}:{ok_payload}"),
                1_765_000_120,
            ),
            TitleMessageEffect::CloseWindowAndRefresh { show_main: true }
        );

        let bg_nonce = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let bg_label = "web-connect-claude-pro-2";
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, false, true, bg_label, bg_nonce),
            ClaimOutcome::Proceed { .. }
        ));
        // Second background claim while BackgroundSyncing is active is rejected.
        assert!(matches!(
            mgr.claim_attempt_slot(
                ProviderId::ClaudePro,
                false,
                true,
                "web-connect-claude-pro-3",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            ),
            ClaimOutcome::Rejected(_)
        ));
        assert_eq!(
            mgr.confirm_window_opened_if_active(ProviderId::ClaudePro, bg_label, bg_nonce, 0),
            WindowActivationOutcome::Active
        );

        // Interactive sign-in supersedes bg_label without rotating session_generation:
        // stale bg_label must observe SupersededOrFinished and never clear browsing data.
        let int_nonce = "cccccccccccccccccccccccccccccccc";
        let int_label = "web-connect-claude-pro-4";
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, true, false, int_label, int_nonce),
            ClaimOutcome::Proceed { .. }
        ));
        assert_eq!(
            mgr.confirm_window_opened_if_active(ProviderId::ClaudePro, bg_label, bg_nonce, 0),
            WindowActivationOutcome::SupersededOrFinished
        );

        // Static profile platforms (macOS/Windows) must skip clear_all_browsing_data when a
        // newer post-disconnect session is already connected or active.
        assert!(should_clear_browsing_data_on_cancel(
            true,
            false,
            ActiveWindowMode::Idle,
            true
        ));
        assert!(should_clear_browsing_data_on_cancel(
            false,
            false,
            ActiveWindowMode::Idle,
            true
        ));
        assert!(!should_clear_browsing_data_on_cancel(
            false,
            true,
            ActiveWindowMode::Idle,
            true
        ));
        assert!(!should_clear_browsing_data_on_cancel(
            false,
            false,
            ActiveWindowMode::SigningIn,
            true
        ));
        assert!(should_clear_browsing_data_on_cancel(
            false,
            true,
            ActiveWindowMode::SigningIn,
            false
        ));

        // Real begin_disconnect flips active interactive attempt into CancelledByDisconnect.
        let _plan = mgr.begin_disconnect(ProviderId::ClaudePro)?;
        assert_eq!(
            mgr.confirm_window_opened_if_active(ProviderId::ClaudePro, int_label, int_nonce, 0),
            WindowActivationOutcome::CancelledByDisconnect {
                clear_browsing_data: true,
            }
        );
        Ok(())
    }

    #[test]
    fn incomplete_disconnect_persists_needs_attention_until_retry_disconnect()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let mgr = WebConnectorManager::for_paths(
            state_path.clone(),
            session_root.clone(),
            Some(cache_root.clone()),
        );

        let nonce = "0123456789abcdef0123456789abcdef";
        let label = "web-connect-claude-pro-1";
        let target_url: Url = "https://claude.ai/settings/usage".parse()?;
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, true, false, label, nonce),
            ClaimOutcome::Proceed { .. }
        ));
        let ok_payload = r#"{"status":"ok","plan_hint":"max","usage":{"five_hour":{"utilization":36.0,"resets_at":1765009000}}}"#;
        assert_eq!(
            mgr.handle_title_message(
                ProviderId::ClaudePro,
                label,
                Some(&target_url),
                &format!("{TELEMETRY_TITLE_PREFIX}{nonce}:{ok_payload}"),
                1_765_000_120,
            ),
            TitleMessageEffect::CloseWindowAndRefresh { show_main: true }
        );

        let plan = mgr.begin_disconnect(ProviderId::ClaudePro)?;
        mgr.mark_disconnect_incomplete(
            ProviderId::ClaudePro,
            "Session cleanup incomplete — click Disconnect to retry".to_owned(),
        );
        drop(plan);

        let attn_path = pace_providers::web_telemetry::web_connector_attention_path(
            &cache_root,
            ProviderId::ClaudePro,
        );
        let mirrored: serde_json::Value = serde_json::from_str(&fs::read_to_string(&attn_path)?)?;
        assert_eq!(
            mirrored.get("kind").and_then(serde_json::Value::as_str),
            Some("disconnect_incomplete")
        );

        // Reloading from disk preserves NeedsAttention so Disconnect remains available.
        let reloaded = WebConnectorManager::for_paths(
            state_path.clone(),
            session_root.clone(),
            Some(cache_root.clone()),
        );
        assert_eq!(
            reloaded.status_list()[0].state,
            WebConnectorState::NeedsAttention {
                reason: "Session cleanup incomplete — click Disconnect to retry".to_owned(),
                attention_kind: Some(super::WebAttentionKind::DisconnectIncomplete),
            }
        );
        assert!(matches!(
            reloaded.claim_attempt_slot(ProviderId::ClaudePro, true, false, label, nonce),
            ClaimOutcome::Rejected(_)
        ));

        // A clean retry disconnect clears both files and NeedsAttention while keeping the new generation.
        let retry_plan = reloaded.begin_disconnect(ProviderId::ClaudePro)?;
        let retry_report = reloaded.clear_provider_files(
            ProviderId::ClaudePro,
            &retry_plan.old_session_dir,
            false,
        );
        assert!(retry_report.telemetry_error.is_none());
        assert_eq!(retry_report.storage_errors, Vec::<String>::new());
        drop(retry_plan);
        let after_retry =
            WebConnectorManager::for_paths(state_path, session_root, Some(cache_root));
        assert_eq!(
            after_retry.status_list()[0].state,
            WebConnectorState::Disconnected
        );
        assert_eq!(
            after_retry.session_dir(ProviderId::ClaudePro),
            after_retry.session_root.join("claude-pro-g2")
        );
        Ok(())
    }

    #[test]
    fn startup_reconcile_preserves_original_attention_timestamp_and_clears_when_capture_newer()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{DiskProviderState, WebConnectorsDiskState, write_web_telemetry_atomic};
        use std::collections::BTreeMap;

        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let orig_ts = 1_765_000_500_u64;
        let mut providers = BTreeMap::new();
        providers.insert(
            ProviderId::ClaudePro.cli_slug().to_owned(),
            DiskProviderState {
                connected: true,
                last_sync_unix: Some(1_765_000_100),
                last_note: None,
                needs_attention: Some("Session expired".to_owned()),
                needs_attention_kind: Some(super::WebAttentionKind::SessionExpired),
                needs_attention_at_unix: Some(orig_ts),
                session_generation: 1,
            },
        );
        fs::write(
            &state_path,
            serde_json::to_string(&WebConnectorsDiskState {
                schema_version: 1,
                providers,
            })?,
        )?;
        // Missing attention mirror must restore `orig_ts`, never current wall clock.
        let _mgr = WebConnectorManager::for_paths(
            state_path.clone(),
            session_root.clone(),
            Some(cache_root.clone()),
        );
        let attn_path = pace_providers::web_telemetry::web_connector_attention_path(
            &cache_root,
            ProviderId::ClaudePro,
        );
        let restored: serde_json::Value = serde_json::from_str(&fs::read_to_string(&attn_path)?)?;
        assert_eq!(
            restored
                .get("updated_at_unix_secs")
                .and_then(serde_json::Value::as_u64),
            Some(orig_ts)
        );

        // Newer browser-extension capture clears the older attention mirror on startup.
        write_web_telemetry_atomic(
            &cache_root,
            &pace_providers::web_telemetry::WebTelemetryFile {
                schema_version: pace_providers::web_telemetry::WEB_TELEMETRY_SCHEMA_VERSION,
                provider: ProviderId::ClaudePro,
                source: pace_providers::web_telemetry::WebTelemetrySource::Extension,
                plan_label: "Claude Pro".to_owned(),
                account_label: None,
                captured_at_unix_secs: orig_ts + 300,
                windows: vec![pace_providers::web_telemetry::WebTelemetryWindow {
                    kind: pace_core::WindowKind::Rolling5h,
                    pool_label: None,
                    used_ratio: 0.25,
                    elapsed_ratio: None,
                    window_secs: Some(pace_core::WindowDuration::ROLLING_5H.as_secs()),
                    resets_at_unix: Some(orig_ts + 10_000),
                    resets_at_iso: None,
                    cost_usd: None,
                    budget_usd: None,
                }],
                error_note: None,
                unsupported_note: None,
                reset_tokens: None,
            },
        )?;
        let _mgr2 = WebConnectorManager::for_paths(state_path, session_root, Some(cache_root));
        assert!(!attn_path.exists());
        Ok(())
    }

    #[test]
    fn startup_reconcile_preserves_disconnect_incomplete_despite_newer_capture()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{DiskProviderState, WebConnectorsDiskState, write_web_telemetry_atomic};
        use std::collections::BTreeMap;

        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let orig_ts = 1_765_000_500_u64;
        let attn_path = pace_providers::web_telemetry::web_connector_attention_path(
            &cache_root,
            ProviderId::ClaudePro,
        );
        write_web_telemetry_atomic(
            &cache_root,
            &pace_providers::web_telemetry::WebTelemetryFile {
                schema_version: pace_providers::web_telemetry::WEB_TELEMETRY_SCHEMA_VERSION,
                provider: ProviderId::ClaudePro,
                source: pace_providers::web_telemetry::WebTelemetrySource::Extension,
                plan_label: "Claude Pro".to_owned(),
                account_label: None,
                captured_at_unix_secs: orig_ts + 300,
                windows: vec![pace_providers::web_telemetry::WebTelemetryWindow {
                    kind: pace_core::WindowKind::Rolling5h,
                    pool_label: None,
                    used_ratio: 0.25,
                    elapsed_ratio: None,
                    window_secs: Some(pace_core::WindowDuration::ROLLING_5H.as_secs()),
                    resets_at_unix: Some(orig_ts + 10_000),
                    resets_at_iso: None,
                    cost_usd: None,
                    budget_usd: None,
                }],
                error_note: None,
                unsupported_note: None,
                reset_tokens: None,
            },
        )?;
        let mut inc_providers = BTreeMap::new();
        inc_providers.insert(
            ProviderId::ClaudePro.cli_slug().to_owned(),
            DiskProviderState {
                connected: true,
                last_sync_unix: Some(orig_ts + 400),
                last_note: None,
                needs_attention: Some(
                    "Session cleanup incomplete — click Disconnect to retry".to_owned(),
                ),
                needs_attention_kind: Some(super::WebAttentionKind::DisconnectIncomplete),
                needs_attention_at_unix: Some(orig_ts),
                session_generation: 1,
            },
        );
        fs::write(
            &state_path,
            serde_json::to_string(&WebConnectorsDiskState {
                schema_version: 1,
                providers: inc_providers,
            })?,
        )?;
        let _mgr = WebConnectorManager::for_paths(state_path, session_root, Some(cache_root));
        let preserved: serde_json::Value = serde_json::from_str(&fs::read_to_string(&attn_path)?)?;
        assert_eq!(
            preserved.get("kind").and_then(serde_json::Value::as_str),
            Some("disconnect_incomplete")
        );
        Ok(())
    }

    #[test]
    fn legacy_disk_state_without_attention_kind_preserves_disconnect_incomplete()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::write_web_telemetry_atomic;

        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let orig_ts = 1_765_000_500_u64;
        let attn_path = pace_providers::web_telemetry::web_connector_attention_path(
            &cache_root,
            ProviderId::ClaudePro,
        );
        write_web_telemetry_atomic(
            &cache_root,
            &pace_providers::web_telemetry::WebTelemetryFile {
                schema_version: pace_providers::web_telemetry::WEB_TELEMETRY_SCHEMA_VERSION,
                provider: ProviderId::ClaudePro,
                source: pace_providers::web_telemetry::WebTelemetrySource::Extension,
                plan_label: "Claude Pro".to_owned(),
                account_label: None,
                captured_at_unix_secs: orig_ts + 300,
                windows: vec![pace_providers::web_telemetry::WebTelemetryWindow {
                    kind: pace_core::WindowKind::Rolling5h,
                    pool_label: None,
                    used_ratio: 0.25,
                    elapsed_ratio: None,
                    window_secs: Some(pace_core::WindowDuration::ROLLING_5H.as_secs()),
                    resets_at_unix: Some(orig_ts + 10_000),
                    resets_at_iso: None,
                    cost_usd: None,
                    budget_usd: None,
                }],
                error_note: None,
                unsupported_note: None,
                reset_tokens: None,
            },
        )?;
        fs::write(
            &state_path,
            r#"{"schema_version":1,"providers":{"claude-pro":{"connected":false,"last_sync_unix":1765000100,"needs_attention":"Session cleanup incomplete — click Disconnect to retry","session_generation":1}}}"#,
        )?;
        let mgr = WebConnectorManager::for_paths(state_path, session_root, Some(cache_root));
        assert_eq!(
            mgr.status_list()[0].state,
            WebConnectorState::NeedsAttention {
                reason: "Session cleanup incomplete — click Disconnect to retry".to_owned(),
                attention_kind: Some(super::WebAttentionKind::DisconnectIncomplete),
            }
        );
        let preserved: serde_json::Value = serde_json::from_str(&fs::read_to_string(&attn_path)?)?;
        assert_eq!(
            preserved.get("kind").and_then(serde_json::Value::as_str),
            Some("disconnect_incomplete")
        );
        Ok(())
    }

    #[test]
    fn clear_provider_files_reports_attention_mirror_removal_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let attn_path = pace_providers::web_telemetry::web_connector_attention_path(
            &cache_root,
            ProviderId::ClaudePro,
        );
        // A directory at the attention file path makes remove_file fail on all platforms.
        fs::create_dir_all(&attn_path)?;
        let mgr =
            WebConnectorManager::for_paths(state_path, session_root.clone(), Some(cache_root));
        let report =
            mgr.clear_provider_files(ProviderId::ClaudePro, &session_root.join("claude"), false);
        assert!(
            report.telemetry_error.is_some(),
            "attention mirror removal failure must surface in ClearFilesReport"
        );
        Ok(())
    }

    #[test]
    fn clear_provider_files_propagates_history_cleanup_failure_to_disconnect_incomplete()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_providers::web_telemetry::{
            WEB_TELEMETRY_SCHEMA_VERSION, WebTelemetryFile, WebTelemetrySource, WebTelemetryWindow,
            web_connector_attention_path, web_telemetry_path,
        };

        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let telemetry_path = web_telemetry_path(&cache_root, ProviderId::ClaudePro);
        super::write_web_telemetry_atomic(
            &cache_root,
            &WebTelemetryFile {
                schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
                provider: ProviderId::ClaudePro,
                source: WebTelemetrySource::Webview,
                plan_label: "Claude Pro".to_owned(),
                account_label: None,
                captured_at_unix_secs: 1_765_000_000,
                windows: vec![WebTelemetryWindow {
                    kind: pace_core::WindowKind::Rolling5h,
                    pool_label: None,
                    used_ratio: 0.40,
                    elapsed_ratio: None,
                    window_secs: Some(pace_core::WindowDuration::ROLLING_5H.as_secs()),
                    resets_at_unix: Some(1_765_010_000),
                    resets_at_iso: None,
                    cost_usd: None,
                    budget_usd: None,
                }],
                error_note: None,
                unsupported_note: None,
                reset_tokens: None,
            },
        )?;

        // Placing a directory at `allowance-history.json` makes history cleanup fail across all
        // platforms even though `web-telemetry/claude-pro.json` deletes cleanly.
        let history_path = cache_root.join("pace").join("allowance-history.json");
        fs::create_dir_all(&history_path)?;

        let mgr = WebConnectorManager::for_paths(
            state_path,
            session_root.clone(),
            Some(cache_root.clone()),
        );
        let plan = mgr.begin_disconnect(ProviderId::ClaudePro)?;
        let report = mgr.clear_provider_files(ProviderId::ClaudePro, &plan.old_session_dir, false);
        assert!(!telemetry_path.exists());
        let err = report
            .telemetry_error
            .clone()
            .ok_or("history cleanup failure must propagate into report.telemetry_error")?;
        assert!(
            err.contains("allowance-history.json") || err.contains("non-regular history"),
            "unexpected telemetry_error: {err}"
        );
        assert!(
            super::format_disconnect_cleanup_result(report.telemetry_error, &report.storage_errors)
                .is_err()
        );

        let reason = "Session cleanup incomplete — click Disconnect to retry".to_owned();
        mgr.mark_disconnect_incomplete(ProviderId::ClaudePro, reason.clone());
        drop(plan);

        let status = mgr
            .status_list()
            .into_iter()
            .find(|s| s.provider == ProviderId::ClaudePro)
            .ok_or("missing claude connector status")?;
        assert_eq!(
            status.state,
            WebConnectorState::NeedsAttention {
                reason,
                attention_kind: Some(super::WebAttentionKind::DisconnectIncomplete),
            }
        );
        let attn_path = web_connector_attention_path(&cache_root, ProviderId::ClaudePro);
        let mirrored: serde_json::Value = serde_json::from_str(&fs::read_to_string(&attn_path)?)?;
        assert_eq!(
            mirrored.get("kind").and_then(serde_json::Value::as_str),
            Some("disconnect_incomplete")
        );

        // Removing the obstructing directory lets a retry succeed and clear the attention mirror.
        fs::remove_dir(&history_path)?;
        let retry_report =
            mgr.clear_provider_files(ProviderId::ClaudePro, &session_root.join("claude"), false);
        assert_eq!(retry_report.telemetry_error, None);
        assert!(!attn_path.exists());
        Ok(())
    }

    #[test]
    fn clear_provider_files_keeps_attention_mirror_when_prior_cleanup_failed()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let attn_path = pace_providers::web_telemetry::web_connector_attention_path(
            &cache_root,
            ProviderId::ClaudePro,
        );
        super::write_web_connector_attention_atomic(
            &cache_root,
            ProviderId::ClaudePro,
            Some(&super::WebConnectorAttention {
                kind: super::WebAttentionKind::DisconnectIncomplete,
                reason: "Session cleanup incomplete — click Disconnect to retry".to_owned(),
                updated_at_unix_secs: 1_765_000_500,
            }),
        )?;
        let mgr =
            WebConnectorManager::for_paths(state_path, session_root.clone(), Some(cache_root));
        let report =
            mgr.clear_provider_files(ProviderId::ClaudePro, &session_root.join("claude"), true);
        assert!(report.telemetry_error.is_none());
        assert_eq!(report.storage_errors, Vec::<String>::new());
        assert!(
            attn_path.exists(),
            "attention mirror must stay until all prior cleanup steps succeed"
        );
        Ok(())
    }

    #[test]
    fn startup_reconcile_recovers_connected_state_from_newer_webview_capture()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{DiskProviderState, WebConnectorsDiskState, write_web_telemetry_atomic};
        use std::collections::BTreeMap;

        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let orig_ts = 1_765_000_500_u64;
        let recovered_ts = orig_ts + 300;
        let attn_path = pace_providers::web_telemetry::web_connector_attention_path(
            &cache_root,
            ProviderId::ClaudePro,
        );
        let mut providers = BTreeMap::new();
        providers.insert(
            ProviderId::ClaudePro.cli_slug().to_owned(),
            DiskProviderState {
                connected: true,
                last_sync_unix: Some(1_765_000_100),
                last_note: None,
                needs_attention: Some("Session expired — click Reconnect".to_owned()),
                needs_attention_kind: Some(super::WebAttentionKind::SessionExpired),
                needs_attention_at_unix: Some(orig_ts),
                session_generation: 1,
            },
        );
        fs::write(
            &state_path,
            serde_json::to_string(&WebConnectorsDiskState {
                schema_version: 1,
                providers,
            })?,
        )?;
        write_web_telemetry_atomic(
            &cache_root,
            &pace_providers::web_telemetry::WebTelemetryFile {
                schema_version: pace_providers::web_telemetry::WEB_TELEMETRY_SCHEMA_VERSION,
                provider: ProviderId::ClaudePro,
                source: pace_providers::web_telemetry::WebTelemetrySource::Webview,
                plan_label: "Claude Pro".to_owned(),
                account_label: None,
                captured_at_unix_secs: recovered_ts,
                windows: vec![pace_providers::web_telemetry::WebTelemetryWindow {
                    kind: pace_core::WindowKind::Rolling5h,
                    pool_label: None,
                    used_ratio: 0.25,
                    elapsed_ratio: None,
                    window_secs: Some(pace_core::WindowDuration::ROLLING_5H.as_secs()),
                    resets_at_unix: Some(orig_ts + 10_000),
                    resets_at_iso: None,
                    cost_usd: None,
                    budget_usd: None,
                }],
                error_note: None,
                unsupported_note: None,
                reset_tokens: None,
            },
        )?;

        let mgr =
            WebConnectorManager::for_paths(state_path.clone(), session_root, Some(cache_root));
        assert!(!attn_path.exists());
        assert_eq!(
            mgr.status_list()[0].state,
            WebConnectorState::Connected {
                last_sync_unix: Some(recovered_ts),
                note: None,
            }
        );
        assert!(
            mgr.connected_providers_for_poll()
                .contains(&ProviderId::ClaudePro)
        );
        let persisted: serde_json::Value = serde_json::from_str(&fs::read_to_string(&state_path)?)?;
        let claude = persisted
            .get("providers")
            .and_then(|p| p.get("claude-pro"))
            .ok_or("missing persisted claude-pro entry")?;
        assert!(claude.get("needs_attention").is_none() || claude["needs_attention"].is_null());
        assert_eq!(
            claude
                .get("last_sync_unix")
                .and_then(serde_json::Value::as_u64),
            Some(recovered_ts)
        );
        Ok(())
    }

    #[test]
    fn startup_reconcile_hydrates_orphaned_disconnect_incomplete_mirror()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let claude_attn = pace_providers::web_telemetry::web_connector_attention_path(
            &cache_root,
            ProviderId::ClaudePro,
        );
        let codex_attn = pace_providers::web_telemetry::web_connector_attention_path(
            &cache_root,
            ProviderId::ChatGptPlus,
        );
        super::write_web_connector_attention_atomic(
            &cache_root,
            ProviderId::ClaudePro,
            Some(&super::WebConnectorAttention {
                kind: super::WebAttentionKind::DisconnectIncomplete,
                reason: "Session cleanup incomplete — click Disconnect to retry".to_owned(),
                updated_at_unix_secs: 1_765_000_500,
            }),
        )?;
        super::write_web_connector_attention_atomic(
            &cache_root,
            ProviderId::ChatGptPlus,
            Some(&super::WebConnectorAttention {
                kind: super::WebAttentionKind::SessionExpired,
                reason: "Session expired".to_owned(),
                updated_at_unix_secs: 1_765_000_500,
            }),
        )?;

        let mgr =
            WebConnectorManager::for_paths(state_path.clone(), session_root, Some(cache_root));
        assert!(claude_attn.exists());
        assert!(!codex_attn.exists());
        let persisted: serde_json::Value = serde_json::from_str(&fs::read_to_string(&state_path)?)?;
        assert_eq!(
            persisted
                .pointer("/providers/claude-pro/needs_attention_kind")
                .and_then(serde_json::Value::as_str),
            Some("disconnect_incomplete")
        );
        assert_eq!(
            mgr.status_list()[0].state,
            WebConnectorState::NeedsAttention {
                reason: "Session cleanup incomplete — click Disconnect to retry".to_owned(),
                attention_kind: Some(super::WebAttentionKind::DisconnectIncomplete),
            }
        );
        assert!(matches!(
            mgr.claim_attempt_slot(
                ProviderId::ClaudePro,
                true,
                false,
                "web-connect-claude-pro-1",
                "0123456789abcdef0123456789abcdef",
            ),
            ClaimOutcome::Rejected(_)
        ));
        Ok(())
    }

    #[test]
    fn startup_reconcile_disconnect_incomplete_mirror_beats_stale_session_expired_primary()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{DiskProviderState, WebConnectorsDiskState};
        use std::collections::BTreeMap;

        let tmp = TempDir::new()?;
        let state_path = tmp.path().join("web-connectors.json");
        let session_root = tmp.path().join("web-sessions");
        let cache_root = tmp.path().join("cache");
        let claude_attn = pace_providers::web_telemetry::web_connector_attention_path(
            &cache_root,
            ProviderId::ClaudePro,
        );
        let mut providers = BTreeMap::new();
        providers.insert(
            ProviderId::ClaudePro.cli_slug().to_owned(),
            DiskProviderState {
                connected: true,
                last_sync_unix: Some(1_765_000_100),
                last_note: None,
                needs_attention: Some("Session expired — click Reconnect".to_owned()),
                needs_attention_kind: Some(super::WebAttentionKind::SessionExpired),
                needs_attention_at_unix: Some(1_765_000_400),
                session_generation: 1,
            },
        );
        fs::write(
            &state_path,
            serde_json::to_string(&WebConnectorsDiskState {
                schema_version: 1,
                providers,
            })?,
        )?;
        super::write_web_connector_attention_atomic(
            &cache_root,
            ProviderId::ClaudePro,
            Some(&super::WebConnectorAttention {
                kind: super::WebAttentionKind::DisconnectIncomplete,
                reason: "Session cleanup incomplete — click Disconnect to retry".to_owned(),
                updated_at_unix_secs: 1_765_000_500,
            }),
        )?;

        let mgr =
            WebConnectorManager::for_paths(state_path.clone(), session_root, Some(cache_root));
        let preserved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&claude_attn)?)?;
        assert_eq!(
            preserved.get("kind").and_then(serde_json::Value::as_str),
            Some("disconnect_incomplete")
        );
        let persisted: serde_json::Value = serde_json::from_str(&fs::read_to_string(&state_path)?)?;
        assert_eq!(
            persisted
                .pointer("/providers/claude-pro/needs_attention_kind")
                .and_then(serde_json::Value::as_str),
            Some("disconnect_incomplete")
        );
        assert_eq!(
            mgr.status_list()[0].state,
            WebConnectorState::NeedsAttention {
                reason: "Session cleanup incomplete — click Disconnect to retry".to_owned(),
                attention_kind: Some(super::WebAttentionKind::DisconnectIncomplete),
            }
        );
        assert!(matches!(
            mgr.claim_attempt_slot(
                ProviderId::ClaudePro,
                true,
                false,
                "web-connect-claude-pro-1",
                "0123456789abcdef0123456789abcdef",
            ),
            ClaimOutcome::Rejected(_)
        ));
        Ok(())
    }

    #[test]
    fn active_session_dir_lookup_is_atomic_and_disconnect_messages_distinguish_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let session_root = tmp.path().join("web-sessions");
        let mgr = WebConnectorManager::for_paths(
            tmp.path().join("web-connectors.json"),
            session_root.clone(),
            Some(tmp.path().join("cache")),
        );

        let nonce = "0123456789abcdef0123456789abcdef";
        let label = "web-connect-claude-pro-1";
        assert!(matches!(
            mgr.claim_attempt_slot(ProviderId::ClaudePro, true, false, label, nonce),
            ClaimOutcome::Proceed { .. }
        ));
        assert_eq!(
            mgr.active_session_dir_and_generation(ProviderId::ClaudePro, label, nonce),
            Some((session_root.join("claude-pro"), 0))
        );
        assert_eq!(
            mgr.active_session_dir_and_generation(
                ProviderId::ClaudePro,
                label,
                "ffffffffffffffffffffffffffffffff",
            ),
            None
        );

        let _plan = mgr.begin_disconnect(ProviderId::ClaudePro)?;
        assert_eq!(
            mgr.active_session_dir_and_generation(ProviderId::ClaudePro, label, nonce),
            None
        );

        assert!(format_disconnect_cleanup_result(None, &[]).is_ok());
        let tel_only = format_disconnect_cleanup_result(Some("io".to_owned()), &[])
            .err()
            .ok_or("expected telemetry-only error")?;
        assert!(tel_only.contains("Isolated browser session was cleared"));
        assert!(tel_only.contains("telemetry cache could not be removed (io)"));

        let storage_only = format_disconnect_cleanup_result(None, &["busy".to_owned()])
            .err()
            .ok_or("expected storage-only error")?;
        assert!(storage_only.contains("Telemetry cache cleared"));
        assert!(
            storage_only
                .contains("isolated browser storage could not be completely removed (busy)")
        );

        let combined =
            format_disconnect_cleanup_result(Some("perm".to_owned()), &["locked".to_owned()])
                .err()
                .ok_or("expected combined error")?;
        assert!(combined.contains("telemetry cache: perm"));
        assert!(combined.contains("browser storage: locked"));
        Ok(())
    }

    #[test]
    fn macos_product_version_gate_requires_sonoma_or_newer() {
        assert_eq!(parse_macos_product_version_major("14.5\n"), Some(14));
        assert_eq!(parse_macos_product_version_major("15.0.1"), Some(15));
        assert_eq!(parse_macos_product_version_major("13.6"), Some(13));
        assert_eq!(parse_macos_product_version_major(""), None);
        assert!(macos_version_supports_isolated_profiles(14));
        assert!(macos_version_supports_isolated_profiles(15));
        assert!(!macos_version_supports_isolated_profiles(13));
    }

    #[test]
    fn background_web_sync_cycle_fits_within_stale_observation_threshold() {
        use std::time::Duration;

        let stagger_count =
            u32::try_from(WEB_CONNECTOR_PROVIDERS.len().saturating_sub(1)).unwrap_or(u32::MAX);
        let max_stagger = super::BACKGROUND_PROVIDER_SPACING.saturating_mul(stagger_count);
        assert!(max_stagger < super::BACKGROUND_SYNC_INTERVAL);
        assert_eq!(
            super::web_connector_cycle_remaining(max_stagger),
            super::BACKGROUND_SYNC_INTERVAL.saturating_sub(max_stagger)
        );
        assert_eq!(
            super::web_connector_cycle_remaining(
                super::BACKGROUND_SYNC_INTERVAL.saturating_add(Duration::from_secs(10))
            ),
            Duration::ZERO
        );
        let worst_case_healthy_age = super::BACKGROUND_SYNC_INTERVAL
            .saturating_add(max_stagger)
            .saturating_add(super::BACKGROUND_WATCHDOG_TIMEOUT)
            .saturating_add(crate::POLL_INTERVAL);
        assert!(worst_case_healthy_age.as_secs() < pace_core::STALE_OBSERVATION_SECS);
    }

    #[test]
    fn extractors_fetch_reset_tokens_read_only_without_opaque_ids() {
        let claude = super::claude_extractor_body();
        assert!(claude.contains("/usage?cedar_ember=1"));
        assert!(claude.contains("cedar_ember:pickCedarEmber"));
        assert!(claude.contains("capStr(g.label,64)"));
        assert!(claude.contains("capTs(ce.cooldown_until)"));
        assert!(!claude.contains("/consume"));
        assert!(!claude.contains("/reset_rate_limits"));
        assert!(!claude.contains("g.id"));
        assert!(!claude.contains("next_grant_id"));

        let chatgpt = super::chatgpt_extractor_body();
        assert!(chatgpt.contains("/backend-api/wham/rate-limit-reset-credits"));
        assert!(chatgpt.contains("rate_limit_reset_credits:pickResetCredits"));
        assert!(chatgpt.contains("capStr(c.title,64)"));
        assert!(chatgpt.contains("capTs(c.expires_at??c.expiresAt)"));
        assert!(!chatgpt.contains("/consume"));
        assert!(!chatgpt.contains("/reset_rate_limits"));
        assert!(!chatgpt.contains("c.id"));

        let grok = super::grok_extractor_body();
        assert!(grok.contains("reset_tokens:pickGrokResets"));
        assert!(grok.contains("capStr("));
        assert!(grok.contains("capTs("));
        assert!(!grok.contains("/consume"));
        assert!(!grok.contains("/reset"));
        assert!(!grok.contains("x.id"));
        assert!(!grok.contains("token_id"));
        assert!(!grok.contains("reset_id"));
    }

    #[test]
    fn reconcile_rejects_mismatched_provider_telemetry_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let root = tmp.path();
        let telemetry_path =
            pace_providers::web_telemetry::web_telemetry_path(root, ProviderId::ClaudePro);
        if let Some(parent) = telemetry_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(
            &telemetry_path,
            serde_json::to_string(&serde_json::json!({
                "schema_version": pace_providers::web_telemetry::WEB_TELEMETRY_SCHEMA_VERSION,
                "provider": "custom:claude",
                "source": "webview",
                "plan_label": "Spoofed",
                "captured_at_unix_secs": 2_000_000_000_u64,
                "windows": []
            }))?,
        )?;
        let mut rt = super::ProviderRuntime::default();
        rt.disk.connected = true;
        rt.disk.last_sync_unix = Some(1_765_000_000);
        rt.disk.needs_attention = Some("Session expired".to_owned());
        rt.disk.needs_attention_kind = Some(super::WebAttentionKind::SessionExpired);
        rt.disk.needs_attention_at_unix = Some(1_765_000_100);

        let cleared =
            WebConnectorManager::reconcile_provider_attention(root, ProviderId::ClaudePro, &mut rt);
        assert!(!cleared);
        assert_eq!(rt.disk.needs_attention.as_deref(), Some("Session expired"));
        assert_eq!(rt.disk.last_sync_unix, Some(1_765_000_000));
        Ok(())
    }
}
