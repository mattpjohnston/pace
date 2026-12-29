use pace_core::{MenuBarLayoutRule, MenuBarToken, ProviderId};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tempfile::NamedTempFile;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(super) enum MenuBarDisplay {
    #[default]
    #[serde(rename = "icon_only")]
    IconOnly,
    #[serde(rename = "icon_percent")]
    Percent,
    #[serde(rename = "icon_full")]
    Full,
    #[serde(rename = "custom")]
    Custom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) enum TrayFocus {
    #[default]
    Auto,
    Overall,
    Provider(ProviderId),
}

impl Serialize for TrayFocus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::Overall => serializer.serialize_str("overall"),
            Self::Provider(id) => serializer.serialize_str(id.wire_id()),
        }
    }
}

impl<'de> Deserialize<'de> for TrayFocus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        match raw.as_str() {
            "auto" => Ok(Self::Auto),
            "overall" => Ok(Self::Overall),
            _ => ProviderId::from_cli_slug_or_alias(&raw)
                .map(Self::Provider)
                .ok_or_else(|| serde::de::Error::custom(format!("unknown tray focus `{raw}`"))),
        }
    }
}

impl TrayFocus {
    #[must_use]
    pub(super) const fn pinned_provider(self) -> Option<ProviderId> {
        match self {
            Self::Auto | Self::Overall => None,
            Self::Provider(id) => Some(id),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ColorScheme {
    #[default]
    Auto,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum UiPalette {
    #[default]
    Slate,
    Stone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RowDensity {
    #[default]
    Comfortable,
    Compact,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PopoverLayout {
    #[default]
    All,
    Single,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AppIconVariant {
    #[default]
    Bright,
    Twilight,
    Mono,
}

const fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct DisplayToggles {
    show_popover_spend: bool,
    show_tray_tokens: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct UiPreferences {
    pub(super) menu_bar_display: MenuBarDisplay,
    #[serde(default = "pace_core::default_menu_bar_rules")]
    pub(super) menu_bar_rules: Vec<MenuBarLayoutRule>,
    pub(super) tray_focus: TrayFocus,
    pub(super) color_scheme: ColorScheme,
    pub(super) palette: UiPalette,
    pub(super) density: RowDensity,
    pub(super) default_layout: PopoverLayout,
    pub(super) app_icon: AppIconVariant,
    #[serde(flatten)]
    display_toggles: DisplayToggles,
    #[serde(default = "default_true")]
    pub(super) notify_on_reset: bool,
}

impl Default for UiPreferences {
    fn default() -> Self {
        Self {
            menu_bar_display: MenuBarDisplay::default(),
            menu_bar_rules: pace_core::default_menu_bar_rules(),
            tray_focus: TrayFocus::default(),
            color_scheme: ColorScheme::default(),
            palette: UiPalette::default(),
            density: RowDensity::default(),
            default_layout: PopoverLayout::default(),
            app_icon: AppIconVariant::default(),
            display_toggles: DisplayToggles::default(),
            notify_on_reset: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(super) struct UiPreferencesPatch {
    pub(super) menu_bar_display: Option<MenuBarDisplay>,
    pub(super) menu_bar_rules: Option<Vec<MenuBarLayoutRule>>,
    pub(super) tray_focus: Option<TrayFocus>,
    pub(super) color_scheme: Option<ColorScheme>,
    pub(super) palette: Option<UiPalette>,
    pub(super) density: Option<RowDensity>,
    pub(super) default_layout: Option<PopoverLayout>,
    pub(super) app_icon: Option<AppIconVariant>,
    pub(super) show_popover_spend: Option<bool>,
    pub(super) show_tray_tokens: Option<bool>,
    pub(super) notify_on_reset: Option<bool>,
}

impl UiPreferencesPatch {
    pub(super) const fn affects_tray(&self) -> bool {
        self.menu_bar_display.is_some()
            || self.menu_bar_rules.is_some()
            || self.tray_focus.is_some()
            || self.show_tray_tokens.is_some()
    }

    pub(super) const fn affects_window_theme(&self) -> bool {
        self.color_scheme.is_some()
    }

    fn apply(self, target: &mut UiPreferences) {
        if let Some(v) = self.menu_bar_display {
            target.menu_bar_display = v;
        }
        if let Some(v) = self.menu_bar_rules {
            target.menu_bar_rules = pace_core::sanitize_menu_bar_rules(v);
        }
        if let Some(v) = self.tray_focus {
            target.tray_focus = v;
        }
        if let Some(v) = self.color_scheme {
            target.color_scheme = v;
        }
        if let Some(v) = self.palette {
            target.palette = v;
        }
        if let Some(v) = self.density {
            target.density = v;
        }
        if let Some(v) = self.default_layout {
            target.default_layout = v;
        }
        if let Some(v) = self.app_icon {
            target.app_icon = v;
        }
        if let Some(v) = self.show_popover_spend {
            target.display_toggles.show_popover_spend = v;
        }
        if let Some(v) = self.show_tray_tokens {
            target.display_toggles.show_tray_tokens = v;
        }
        if let Some(v) = self.notify_on_reset {
            target.notify_on_reset = v;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TrayColorMode {
    Template,
    DarkBar,
    LightBar,
}

impl TrayColorMode {
    pub(super) const fn host_default() -> Self {
        if cfg!(target_os = "macos") {
            Self::Template
        } else {
            Self::LightBar
        }
    }
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "2026-12-20: flat serialized IPC DTO carries independent UI capability and feature flags"
)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct UiAppearance {
    pub(super) app_version: &'static str,
    pub(super) host_platform: &'static str,
    pub(super) effective_theme: &'static str,
    pub(super) tray_title_supported: bool,
    pub(super) tray_color_mode: TrayColorMode,
    pub(super) menu_bar_display: MenuBarDisplay,
    pub(super) menu_bar_rules: Vec<MenuBarLayoutRule>,
    pub(super) tray_focus: TrayFocus,
    pub(super) color_scheme: ColorScheme,
    pub(super) palette: UiPalette,
    pub(super) density: RowDensity,
    pub(super) default_layout: PopoverLayout,
    pub(super) app_icon: AppIconVariant,
    pub(super) show_popover_spend: bool,
    pub(super) show_tray_tokens: bool,
    pub(super) notify_on_reset: bool,
    pub(super) revision: u64,
}

#[must_use]
pub(super) const fn host_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

#[must_use]
pub(super) const fn tray_title_supported() -> bool {
    !cfg!(target_os = "windows")
}

#[derive(Clone, Debug)]
struct UiPrefsState {
    prefs: UiPreferences,
    tray_color_mode: TrayColorMode,
    revision: u64,
}

pub(super) struct UiPrefsManager {
    path: PathBuf,
    state: Mutex<UiPrefsState>,
}

fn build_appearance(state: &UiPrefsState) -> UiAppearance {
    let host = host_platform();
    UiAppearance {
        app_version: env!("CARGO_PKG_VERSION"),
        host_platform: host,
        effective_theme: host,
        tray_title_supported: tray_title_supported(),
        tray_color_mode: state.tray_color_mode,
        menu_bar_display: state.prefs.menu_bar_display,
        menu_bar_rules: state.prefs.menu_bar_rules.clone(),
        tray_focus: state.prefs.tray_focus,
        color_scheme: state.prefs.color_scheme,
        palette: state.prefs.palette,
        density: state.prefs.density,
        default_layout: state.prefs.default_layout,
        app_icon: state.prefs.app_icon,
        show_popover_spend: state.prefs.display_toggles.show_popover_spend,
        show_tray_tokens: state.prefs.display_toggles.show_tray_tokens,
        notify_on_reset: state.prefs.notify_on_reset,
        revision: state.revision,
    }
}

fn read_prefs_from_disk(path: &Path) -> Option<UiPreferences> {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<UiPreferences>(&raw).ok())
        .map(|mut prefs| {
            prefs.menu_bar_rules = pace_core::sanitize_menu_bar_rules(prefs.menu_bar_rules);
            prefs
        })
}

impl UiPrefsManager {
    pub(super) fn load_or_default(app_data_dir: &Path) -> Self {
        let path = app_data_dir.join("ui-prefs.json");
        let prefs = read_prefs_from_disk(&path).unwrap_or_default();
        Self {
            path,
            state: Mutex::new(UiPrefsState {
                prefs,
                tray_color_mode: TrayColorMode::host_default(),
                revision: 0,
            }),
        }
    }

    pub(super) fn set_runtime_state(&self, tray_color_mode: TrayColorMode) -> UiAppearance {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.tray_color_mode != tray_color_mode {
            guard.tray_color_mode = tray_color_mode;
            guard.revision = guard.revision.saturating_add(1);
        }
        let appearance = build_appearance(&guard);
        drop(guard);
        appearance
    }

    pub(super) fn set_tray_color_mode(&self, mode: TrayColorMode) -> Option<UiAppearance> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.tray_color_mode == mode {
            return None;
        }
        guard.tray_color_mode = mode;
        guard.revision = guard.revision.saturating_add(1);
        let appearance = build_appearance(&guard);
        drop(guard);
        Some(appearance)
    }

    pub(super) fn color_scheme(&self) -> ColorScheme {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prefs
            .color_scheme
    }

    pub(super) fn menu_bar_display(&self) -> MenuBarDisplay {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prefs
            .menu_bar_display
    }

    pub(super) fn menu_bar_rules(&self) -> Vec<MenuBarLayoutRule> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prefs
            .menu_bar_rules
            .clone()
    }

    pub(super) fn tray_focus(&self) -> TrayFocus {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prefs
            .tray_focus
    }

    pub(super) fn show_tray_tokens(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prefs
            .display_toggles
            .show_tray_tokens
    }

    pub(super) fn notify_on_reset(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prefs
            .notify_on_reset
    }

    pub(super) fn needs_tray_spend(&self) -> bool {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.prefs.display_toggles.show_tray_tokens
            || (guard.prefs.menu_bar_display == MenuBarDisplay::Custom
                && guard
                    .prefs
                    .menu_bar_rules
                    .iter()
                    .any(|r| r.token == MenuBarToken::TokensSparkline))
    }

    pub(super) fn appearance(&self) -> UiAppearance {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let appearance = build_appearance(&guard);
        drop(guard);
        appearance
    }

    pub(super) fn apply_patch(&self, patch: UiPreferencesPatch) -> Result<UiAppearance, String> {
        self.update_and_persist(|prefs| patch.apply(prefs))
    }

    fn update_and_persist(
        &self,
        mutate: impl FnOnce(&mut UiPreferences),
    ) -> Result<UiAppearance, String> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| "missing ui-prefs parent directory".to_owned())?;
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create prefs directory: {err}"))?;
        let lock_path = parent.join(".ui-prefs.lock");

        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| format!("failed to open ui-prefs lock file: {err}"))?;
        lock_file
            .lock()
            .map_err(|err| format!("failed to lock ui-prefs file: {err}"))?;

        let mut next = read_prefs_from_disk(&self.path).unwrap_or_else(|| guard.prefs.clone());
        mutate(&mut next);
        persist_atomic(&self.path, parent, &next)?;
        drop(lock_file);

        guard.prefs = next;
        guard.revision = guard.revision.saturating_add(1);
        let appearance = build_appearance(&guard);
        drop(guard);
        Ok(appearance)
    }
}

fn persist_atomic(path: &Path, parent: &Path, prefs: &UiPreferences) -> Result<(), String> {
    let json = serde_json::to_string_pretty(&prefs)
        .map_err(|err| format!("failed to serialize ui preferences: {err}"))?;
    let mut tmp = NamedTempFile::new_in(parent)
        .map_err(|err| format!("failed to create temp ui-prefs file: {err}"))?;
    tmp.write_all(json.as_bytes())
        .map_err(|err| format!("failed to write ui-prefs file: {err}"))?;
    tmp.flush()
        .map_err(|err| format!("failed to flush ui-prefs file: {err}"))?;
    tmp.as_file()
        .sync_all()
        .map_err(|err| format!("failed to sync temp ui-prefs file: {err}"))?;
    tmp.persist(path)
        .map_err(|err| format!("failed to persist ui-prefs file: {err}"))?;
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        AppIconVariant, ColorScheme, MenuBarDisplay, PopoverLayout, RowDensity, TrayColorMode,
        TrayFocus, UiPalette, UiPreferencesPatch, UiPrefsManager, host_platform,
        tray_title_supported,
    };

    #[test]
    fn ui_prefs_roundtrip_persists_atomically_and_updates_runtime_state()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let mgr = UiPrefsManager::load_or_default(tmp.path());
        let initial = mgr.appearance();
        assert_eq!(initial.app_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(initial.host_platform, host_platform());
        assert_eq!(initial.effective_theme, host_platform());
        assert_eq!(initial.menu_bar_display, MenuBarDisplay::IconOnly);
        assert_eq!(initial.tray_focus, TrayFocus::Auto);
        assert_eq!(initial.color_scheme, ColorScheme::Auto);
        assert_eq!(initial.palette, UiPalette::Slate);
        assert_eq!(initial.density, RowDensity::Comfortable);
        assert_eq!(initial.default_layout, PopoverLayout::All);
        assert_eq!(initial.app_icon, AppIconVariant::Bright);
        assert!(!initial.show_popover_spend);
        assert!(!initial.show_tray_tokens);
        assert!(initial.notify_on_reset);
        assert_eq!(initial.tray_title_supported, tray_title_supported());
        assert_eq!(initial.tray_color_mode, TrayColorMode::host_default());
        assert_eq!(initial.revision, 0);

        let switched_tray = mgr.set_tray_color_mode(TrayColorMode::DarkBar);
        assert!(switched_tray.is_some());
        assert_eq!(
            switched_tray.map(|a| a.tray_color_mode),
            Some(TrayColorMode::DarkBar)
        );
        assert!(mgr.set_tray_color_mode(TrayColorMode::DarkBar).is_none());

        let updated = mgr.apply_patch(UiPreferencesPatch {
            menu_bar_display: Some(MenuBarDisplay::Percent),
            ..UiPreferencesPatch::default()
        })?;
        assert_eq!(updated.menu_bar_display, MenuBarDisplay::Percent);
        assert!(updated.revision > 1);

        let focused = mgr.apply_patch(UiPreferencesPatch {
            tray_focus: Some(TrayFocus::Provider(pace_core::ProviderId::ChatGptPlus)),
            ..UiPreferencesPatch::default()
        })?;
        assert_eq!(
            focused.tray_focus,
            TrayFocus::Provider(pace_core::ProviderId::ChatGptPlus)
        );
        assert!(focused.revision > updated.revision);

        let theme_patch = UiPreferencesPatch {
            palette: Some(UiPalette::Stone),
            density: Some(RowDensity::Compact),
            default_layout: Some(PopoverLayout::Single),
            app_icon: Some(AppIconVariant::Twilight),
            color_scheme: Some(ColorScheme::Dark),
            show_popover_spend: Some(true),
            ..UiPreferencesPatch::default()
        };
        assert!(theme_patch.affects_window_theme());
        let styled = mgr.apply_patch(theme_patch)?;
        assert_eq!(styled.palette, UiPalette::Stone);
        assert_eq!(styled.density, RowDensity::Compact);
        assert_eq!(styled.default_layout, PopoverLayout::Single);
        assert_eq!(styled.app_icon, AppIconVariant::Twilight);
        assert_eq!(styled.color_scheme, ColorScheme::Dark);
        assert!(styled.show_popover_spend);
        assert_eq!(styled.effective_theme, host_platform());

        let reloaded = UiPrefsManager::load_or_default(tmp.path());
        let snap = reloaded.appearance();
        assert_eq!(snap.menu_bar_display, MenuBarDisplay::Percent);
        assert_eq!(
            snap.tray_focus,
            TrayFocus::Provider(pace_core::ProviderId::ChatGptPlus)
        );
        assert_eq!(snap.palette, UiPalette::Stone);
        assert_eq!(snap.density, RowDensity::Compact);
        assert_eq!(snap.default_layout, PopoverLayout::Single);
        assert_eq!(snap.app_icon, AppIconVariant::Twilight);
        assert_eq!(snap.color_scheme, ColorScheme::Dark);
        assert!(snap.show_popover_spend);
        assert_eq!(snap.effective_theme, host_platform());
        Ok(())
    }

    #[test]
    fn ui_prefs_ignores_retired_legacy_keys_and_preserves_remaining_settings()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{MenuBarLayoutRule, MenuBarPredicate, MenuBarToken};

        let tmp = tempfile::TempDir::new()?;
        let legacy_json = serde_json::json!({
            "theme_override": "windows",
            "surface_material": "glass",
            "motion_speed": "natural",
            "cursor_trail": false,
            "cursor_effect": "ripple",
            "palette": "stone",
            "color_scheme": "dark",
            "density": "compact",
            "default_layout": "single",
            "app_icon": "twilight",
            "menu_bar_display": "custom",
            "menu_bar_rules": [
                {
                    "token": "pace",
                    "when": { "kind": "when_used_at_least", "min_used_percent": 75 }
                }
            ],
            "tray_focus": "claude_pro",
            "show_popover_spend": true,
            "show_tray_tokens": true,
            "notify_on_reset": false
        });
        std::fs::write(
            tmp.path().join("ui-prefs.json"),
            serde_json::to_string_pretty(&legacy_json)?,
        )?;

        let mgr = UiPrefsManager::load_or_default(tmp.path());
        let loaded = mgr.appearance();
        assert_eq!(loaded.host_platform, host_platform());
        assert_eq!(loaded.effective_theme, host_platform());
        assert_eq!(loaded.palette, UiPalette::Stone);
        assert_eq!(loaded.color_scheme, ColorScheme::Dark);
        assert_eq!(loaded.density, RowDensity::Compact);
        assert_eq!(loaded.default_layout, PopoverLayout::Single);
        assert_eq!(loaded.app_icon, AppIconVariant::Twilight);
        assert_eq!(loaded.menu_bar_display, MenuBarDisplay::Custom);
        assert_eq!(
            loaded.menu_bar_rules,
            vec![MenuBarLayoutRule {
                token: MenuBarToken::Pace,
                when: MenuBarPredicate::WhenUsedAtLeast {
                    min_used_percent: 75,
                },
            }]
        );
        assert_eq!(
            loaded.tray_focus,
            TrayFocus::Provider(pace_core::ProviderId::ClaudePro)
        );
        assert!(loaded.show_popover_spend);
        assert!(loaded.show_tray_tokens);
        assert!(!loaded.notify_on_reset);

        // Legacy IPC patches containing retired keys must also deserialize cleanly and apply active fields.
        let legacy_patch: UiPreferencesPatch = serde_json::from_str(
            r#"{
                "theme_override": "macos",
                "surface_material": "glass",
                "motion_speed": "off",
                "cursor_trail": false,
                "cursor_effect": "wake",
                "palette": "slate"
            }"#,
        )?;
        assert!(!legacy_patch.affects_window_theme());
        let patched = mgr.apply_patch(legacy_patch)?;
        assert_eq!(patched.palette, UiPalette::Slate);
        assert_eq!(patched.color_scheme, ColorScheme::Dark);
        assert_eq!(patched.density, RowDensity::Compact);
        assert_eq!(
            patched.tray_focus,
            TrayFocus::Provider(pace_core::ProviderId::ClaudePro)
        );
        assert!(patched.show_popover_spend);
        assert!(patched.show_tray_tokens);
        assert!(!patched.notify_on_reset);

        // Persisted file no longer emits retired keys while retaining every active setting.
        let persisted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(tmp.path().join("ui-prefs.json"))?)?;
        for retired_key in [
            "theme_override",
            "surface_material",
            "motion_speed",
            "cursor_trail",
            "cursor_effect",
        ] {
            assert!(
                persisted.get(retired_key).is_none(),
                "persisted ui-prefs.json should omit retired key `{retired_key}`"
            );
        }
        assert_eq!(persisted["palette"], serde_json::json!("slate"));
        assert_eq!(persisted["color_scheme"], serde_json::json!("dark"));
        Ok(())
    }

    #[test]
    fn ui_prefs_merges_concurrent_writes_and_recovers_corrupt_json()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let first = UiPrefsManager::load_or_default(tmp.path());
        let second = UiPrefsManager::load_or_default(tmp.path());
        let _ = first.apply_patch(UiPreferencesPatch {
            menu_bar_display: Some(MenuBarDisplay::Full),
            ..UiPreferencesPatch::default()
        })?;
        let _ = second.apply_patch(UiPreferencesPatch {
            palette: Some(UiPalette::Stone),
            ..UiPreferencesPatch::default()
        })?;
        let merged = first.apply_patch(UiPreferencesPatch {
            tray_focus: Some(TrayFocus::Overall),
            ..UiPreferencesPatch::default()
        })?;
        assert_eq!(merged.menu_bar_display, MenuBarDisplay::Full);
        assert_eq!(merged.palette, UiPalette::Stone);
        assert_eq!(merged.tray_focus, TrayFocus::Overall);

        // Partial legacy ui-prefs.json loads existing fields and defaults missing fields cleanly.
        std::fs::write(
            tmp.path().join("ui-prefs.json"),
            r#"{"menu_bar_display":"icon_percent","theme_override":"linux"}"#,
        )?;
        let legacy = UiPrefsManager::load_or_default(tmp.path()).appearance();
        assert_eq!(legacy.menu_bar_display, MenuBarDisplay::Percent);
        assert_eq!(legacy.effective_theme, host_platform());
        assert_eq!(legacy.tray_focus, TrayFocus::Auto);
        assert_eq!(legacy.color_scheme, ColorScheme::Auto);
        assert_eq!(legacy.palette, UiPalette::Slate);
        assert!(!legacy.show_popover_spend);
        assert!(!legacy.show_tray_tokens);

        // Corrupt JSON recovers safely to clean defaults without panicking or erroring.
        std::fs::write(tmp.path().join("ui-prefs.json"), "{not-valid-json")?;
        let recovered = UiPrefsManager::load_or_default(tmp.path()).appearance();
        assert_eq!(recovered.menu_bar_display, MenuBarDisplay::IconOnly);
        assert_eq!(recovered.effective_theme, host_platform());
        assert_eq!(recovered.tray_focus, TrayFocus::Auto);
        assert!(recovered.notify_on_reset);
        Ok(())
    }

    #[test]
    fn tray_focus_roundtrips_all_builtins_and_distinct_custom_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{CustomProviderId, ProviderId};

        let tmp = tempfile::TempDir::new()?;
        let mgr = UiPrefsManager::load_or_default(tmp.path());
        let mut ids: Vec<ProviderId> = ProviderId::BUILTIN.to_vec();
        ids.push(ProviderId::Custom(CustomProviderId::new("claude")?));
        ids.push(ProviderId::Custom(CustomProviderId::new("my-tool")?));
        ids.push(ProviderId::Custom(CustomProviderId::new("my_tool")?));

        let mut serialized = std::collections::BTreeSet::new();
        for id in ids {
            let focus = TrayFocus::Provider(id);
            let json = serde_json::to_string(&focus)?;
            assert_eq!(json, format!("\"{}\"", id.wire_id()));
            assert!(serialized.insert(json.clone()), "duplicate wire id {json}");
            assert_eq!(serde_json::from_str::<TrayFocus>(&json)?, focus);

            let _ = mgr.apply_patch(UiPreferencesPatch {
                tray_focus: Some(focus),
                ..UiPreferencesPatch::default()
            })?;
            let reloaded = UiPrefsManager::load_or_default(tmp.path());
            assert_eq!(reloaded.tray_focus(), focus);
        }
        Ok(())
    }

    #[test]
    fn ui_prefs_show_tray_tokens_defaults_off_affects_tray_and_persists()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let mgr = UiPrefsManager::load_or_default(tmp.path());
        assert!(!mgr.show_tray_tokens());
        assert!(!mgr.appearance().show_tray_tokens);

        let patch = UiPreferencesPatch {
            show_tray_tokens: Some(true),
            ..UiPreferencesPatch::default()
        };
        assert!(patch.affects_tray());
        let updated = mgr.apply_patch(patch)?;
        assert!(updated.show_tray_tokens);
        assert!(mgr.show_tray_tokens());

        let reloaded = UiPrefsManager::load_or_default(tmp.path());
        assert!(reloaded.show_tray_tokens());
        assert!(reloaded.appearance().show_tray_tokens);
        Ok(())
    }

    #[test]
    fn ui_prefs_menu_bar_rules_default_on_legacy_json_and_sanitize_on_patch_and_load()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{
            MAX_MENU_BAR_RULES, MenuBarLayoutRule, MenuBarPredicate, MenuBarSeverity, MenuBarToken,
            default_menu_bar_rules,
        };

        let tmp = tempfile::TempDir::new()?;
        // Legacy JSON missing menu_bar_rules loads defaults cleanly.
        std::fs::write(
            tmp.path().join("ui-prefs.json"),
            r#"{"menu_bar_display":"icon_only"}"#,
        )?;
        let legacy_mgr = UiPrefsManager::load_or_default(tmp.path());
        assert_eq!(legacy_mgr.menu_bar_rules(), default_menu_bar_rules());
        assert_eq!(
            legacy_mgr.appearance().menu_bar_rules,
            default_menu_bar_rules()
        );

        // Patching with > MAX_MENU_BAR_RULES and out-of-range percentage clamps and caps.
        let mut oversized = vec![
            MenuBarLayoutRule {
                token: MenuBarToken::Pace,
                when: MenuBarPredicate::WhenUsedAtLeast {
                    min_used_percent: 180,
                },
            };
            MAX_MENU_BAR_RULES + 3
        ];
        oversized[1] = MenuBarLayoutRule {
            token: MenuBarToken::TokensSparkline,
            when: MenuBarPredicate::WhenPaceAtLeast {
                min_severity: MenuBarSeverity::BurningHot,
            },
        };
        let patch = UiPreferencesPatch {
            menu_bar_display: Some(MenuBarDisplay::Custom),
            menu_bar_rules: Some(oversized),
            ..UiPreferencesPatch::default()
        };
        assert!(patch.affects_tray());
        let updated = legacy_mgr.apply_patch(patch)?;
        assert_eq!(updated.menu_bar_display, MenuBarDisplay::Custom);
        assert_eq!(updated.menu_bar_rules.len(), MAX_MENU_BAR_RULES);
        assert_eq!(
            updated.menu_bar_rules[0].when,
            MenuBarPredicate::WhenUsedAtLeast {
                min_used_percent: 100,
            }
        );
        assert!(legacy_mgr.needs_tray_spend());

        // Reloading from disk preserves sanitized rules.
        let reloaded = UiPrefsManager::load_or_default(tmp.path());
        assert_eq!(reloaded.menu_bar_display(), MenuBarDisplay::Custom);
        assert_eq!(reloaded.menu_bar_rules(), updated.menu_bar_rules);

        // Manually editing disk JSON with > 100% and > 8 rules sanitizes on load.
        let raw_disk = serde_json::json!({
            "menu_bar_display": "custom",
            "menu_bar_rules": (0..10).map(|_| serde_json::json!({
                "token": "pace",
                "when": { "kind": "when_used_at_least", "min_used_percent": 250 }
            })).collect::<Vec<_>>()
        });
        std::fs::write(
            tmp.path().join("ui-prefs.json"),
            serde_json::to_string(&raw_disk)?,
        )?;
        let sanitized_load = UiPrefsManager::load_or_default(tmp.path());
        assert_eq!(sanitized_load.menu_bar_rules().len(), MAX_MENU_BAR_RULES);
        assert_eq!(
            sanitized_load.menu_bar_rules()[0].when,
            MenuBarPredicate::WhenUsedAtLeast {
                min_used_percent: 100,
            }
        );
        Ok(())
    }

    #[test]
    fn ui_prefs_notify_on_reset_defaults_true_on_legacy_json_and_persists_false()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        std::fs::write(
            tmp.path().join("ui-prefs.json"),
            r#"{"menu_bar_display":"icon_percent","show_popover_spend":true}"#,
        )?;
        let legacy_mgr = UiPrefsManager::load_or_default(tmp.path());
        assert!(legacy_mgr.notify_on_reset());
        assert!(legacy_mgr.appearance().notify_on_reset);
        assert!(legacy_mgr.appearance().show_popover_spend);

        let patch = UiPreferencesPatch {
            notify_on_reset: Some(false),
            ..UiPreferencesPatch::default()
        };
        assert!(!patch.affects_tray());
        let updated = legacy_mgr.apply_patch(patch)?;
        assert!(!updated.notify_on_reset);
        assert!(!legacy_mgr.notify_on_reset());

        // Verify persisted JSON remains flat (no nested display_toggles wrapper).
        let raw_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(tmp.path().join("ui-prefs.json"))?)?;
        assert_eq!(raw_json["notify_on_reset"], serde_json::Value::Bool(false));
        assert_eq!(
            raw_json["show_popover_spend"],
            serde_json::Value::Bool(true)
        );
        assert!(raw_json.get("display_toggles").is_none());

        let reloaded = UiPrefsManager::load_or_default(tmp.path());
        assert!(!reloaded.notify_on_reset());
        assert!(!reloaded.appearance().notify_on_reset);
        Ok(())
    }
}
