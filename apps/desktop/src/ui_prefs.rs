use pace_core::ProviderId;
use serde::{Deserialize, Serialize};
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PlatformTheme {
    #[default]
    Auto,
    Macos,
    Windows,
    Linux,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TrayFocus {
    #[default]
    Auto,
    Overall,
    ClaudePro,
    GoogleUltra,
    ChatGptPlus,
    OpenCodeGo,
    GrokUltra,
}

impl TrayFocus {
    #[must_use]
    pub(super) const fn pinned_provider(self) -> Option<ProviderId> {
        match self {
            Self::Auto | Self::Overall => None,
            Self::ClaudePro => Some(ProviderId::ClaudePro),
            Self::GoogleUltra => Some(ProviderId::GoogleUltra),
            Self::ChatGptPlus => Some(ProviderId::ChatGptPlus),
            Self::OpenCodeGo => Some(ProviderId::OpenCodeGo),
            Self::GrokUltra => Some(ProviderId::GrokUltra),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct UiPreferences {
    pub(super) menu_bar_display: MenuBarDisplay,
    pub(super) theme_override: PlatformTheme,
    pub(super) tray_focus: TrayFocus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) struct UiAppearance {
    pub(super) host_platform: &'static str,
    pub(super) effective_theme: &'static str,
    pub(super) vibrancy: bool,
    pub(super) tray_title_supported: bool,
    pub(super) menu_bar_display: MenuBarDisplay,
    pub(super) theme_override: PlatformTheme,
    pub(super) tray_focus: TrayFocus,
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

#[must_use]
pub(super) const fn resolve_effective_theme(
    host: &'static str,
    override_theme: PlatformTheme,
) -> &'static str {
    match override_theme {
        PlatformTheme::Auto => host,
        PlatformTheme::Macos => "macos",
        PlatformTheme::Windows => "windows",
        PlatformTheme::Linux => "linux",
    }
}

#[derive(Clone, Copy, Debug)]
struct UiPrefsState {
    prefs: UiPreferences,
    hardware_vibrancy: bool,
    revision: u64,
}

pub(super) struct UiPrefsManager {
    path: PathBuf,
    state: Mutex<UiPrefsState>,
}

fn build_appearance(state: UiPrefsState) -> UiAppearance {
    let host = host_platform();
    let effective_theme = resolve_effective_theme(host, state.prefs.theme_override);
    UiAppearance {
        host_platform: host,
        effective_theme,
        vibrancy: state.hardware_vibrancy && effective_theme == host,
        tray_title_supported: tray_title_supported(),
        menu_bar_display: state.prefs.menu_bar_display,
        theme_override: state.prefs.theme_override,
        tray_focus: state.prefs.tray_focus,
        revision: state.revision,
    }
}

fn read_prefs_from_disk(path: &Path) -> Option<UiPreferences> {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<UiPreferences>(&raw).ok())
}

impl UiPrefsManager {
    pub(super) fn load_or_default(app_data_dir: &Path) -> Self {
        let path = app_data_dir.join("ui-prefs.json");
        let prefs = read_prefs_from_disk(&path).unwrap_or_default();
        Self {
            path,
            state: Mutex::new(UiPrefsState {
                prefs,
                hardware_vibrancy: false,
                revision: 0,
            }),
        }
    }

    pub(super) fn set_vibrancy(&self, active: bool) -> UiAppearance {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.hardware_vibrancy != active {
            guard.hardware_vibrancy = active;
            guard.revision = guard.revision.saturating_add(1);
        }
        build_appearance(*guard)
    }

    pub(super) fn effective_theme(&self) -> &'static str {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        resolve_effective_theme(host_platform(), guard.prefs.theme_override)
    }

    pub(super) fn menu_bar_display(&self) -> MenuBarDisplay {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prefs
            .menu_bar_display
    }

    pub(super) fn tray_focus(&self) -> TrayFocus {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prefs
            .tray_focus
    }

    pub(super) fn appearance(&self) -> UiAppearance {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        build_appearance(*guard)
    }

    pub(super) fn set_menu_bar_display(
        &self,
        display: MenuBarDisplay,
    ) -> Result<UiAppearance, String> {
        self.update_and_persist(|prefs| prefs.menu_bar_display = display)
    }

    pub(super) fn set_platform_theme(&self, theme: PlatformTheme) -> Result<UiAppearance, String> {
        self.update_and_persist(|prefs| prefs.theme_override = theme)
    }

    pub(super) fn set_tray_focus(&self, focus: TrayFocus) -> Result<UiAppearance, String> {
        self.update_and_persist(|prefs| prefs.tray_focus = focus)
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

        let mut next = read_prefs_from_disk(&self.path).unwrap_or(guard.prefs);
        mutate(&mut next);
        persist_atomic(&self.path, parent, next)?;
        drop(lock_file);

        guard.prefs = next;
        guard.revision = guard.revision.saturating_add(1);
        Ok(build_appearance(*guard))
    }
}

fn persist_atomic(path: &Path, parent: &Path, prefs: UiPreferences) -> Result<(), String> {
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
        MenuBarDisplay, PlatformTheme, TrayFocus, UiPrefsManager, host_platform,
        resolve_effective_theme, tray_title_supported,
    };

    #[test]
    fn ui_prefs_roundtrip_persists_atomically_and_handles_corrupt_and_legacy_json()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let mgr = UiPrefsManager::load_or_default(tmp.path());
        let initial = mgr.appearance();
        assert_eq!(initial.host_platform, host_platform());
        assert_eq!(initial.effective_theme, host_platform());
        assert_eq!(initial.menu_bar_display, MenuBarDisplay::IconOnly);
        assert_eq!(initial.theme_override, PlatformTheme::Auto);
        assert_eq!(initial.tray_focus, TrayFocus::Auto);
        assert_eq!(initial.tray_title_supported, tray_title_supported());
        assert_eq!(initial.revision, 0);
        assert!(!initial.vibrancy);

        let after_vib = mgr.set_vibrancy(true);
        assert!(after_vib.revision > initial.revision);
        let updated = mgr.set_menu_bar_display(MenuBarDisplay::Percent)?;
        assert_eq!(updated.menu_bar_display, MenuBarDisplay::Percent);
        assert!(updated.vibrancy);
        assert!(updated.revision > after_vib.revision);

        let focused = mgr.set_tray_focus(TrayFocus::ChatGptPlus)?;
        assert_eq!(focused.tray_focus, TrayFocus::ChatGptPlus);
        assert!(focused.revision > updated.revision);

        // Cross-OS preview disables translucent vibrancy while preserving hardware vibrancy on Auto.
        let cross_os = if host_platform() == "windows" {
            PlatformTheme::Macos
        } else {
            PlatformTheme::Windows
        };
        let expected_cross_name = resolve_effective_theme(host_platform(), cross_os);
        let themed = mgr.set_platform_theme(cross_os)?;
        let synced_cross = mgr.set_vibrancy(false);
        assert_eq!(synced_cross.effective_theme, expected_cross_name);
        assert_eq!(synced_cross.theme_override, cross_os);
        assert!(!synced_cross.vibrancy);
        assert!(synced_cross.revision > themed.revision);

        let auto_persisted = mgr.set_platform_theme(PlatformTheme::Auto)?;
        let back_auto = mgr.set_vibrancy(true);
        assert_eq!(back_auto.effective_theme, host_platform());
        assert!(back_auto.vibrancy);
        assert!(back_auto.revision > auto_persisted.revision);

        let reloaded = UiPrefsManager::load_or_default(tmp.path());
        let snap = reloaded.appearance();
        assert_eq!(snap.menu_bar_display, MenuBarDisplay::Percent);
        assert_eq!(snap.theme_override, PlatformTheme::Auto);
        assert_eq!(snap.tray_focus, TrayFocus::ChatGptPlus);
        assert_eq!(snap.effective_theme, host_platform());

        // Two managers in the same directory merge orthogonal field writes instead of clobbering.
        let second = UiPrefsManager::load_or_default(tmp.path());
        let _ = reloaded.set_menu_bar_display(MenuBarDisplay::Full)?;
        let _ = second.set_platform_theme(cross_os)?;
        let merged = reloaded.set_tray_focus(TrayFocus::Overall)?;
        assert_eq!(merged.menu_bar_display, MenuBarDisplay::Full);
        assert_eq!(merged.theme_override, cross_os);
        assert_eq!(merged.tray_focus, TrayFocus::Overall);

        // Legacy ui-prefs.json without `tray_focus` loads existing fields and defaults `tray_focus` to Auto.
        std::fs::write(
            tmp.path().join("ui-prefs.json"),
            r#"{"menu_bar_display":"icon_percent","theme_override":"linux"}"#,
        )?;
        let legacy = UiPrefsManager::load_or_default(tmp.path()).appearance();
        assert_eq!(legacy.menu_bar_display, MenuBarDisplay::Percent);
        assert_eq!(legacy.theme_override, PlatformTheme::Linux);
        assert_eq!(legacy.tray_focus, TrayFocus::Auto);

        // Corrupt JSON recovers safely to clean defaults without panicking or erroring.
        std::fs::write(tmp.path().join("ui-prefs.json"), "{not-valid-json")?;
        let recovered = UiPrefsManager::load_or_default(tmp.path()).appearance();
        assert_eq!(recovered.menu_bar_display, MenuBarDisplay::IconOnly);
        assert_eq!(recovered.theme_override, PlatformTheme::Auto);
        assert_eq!(recovered.tray_focus, TrayFocus::Auto);

        assert_eq!(
            resolve_effective_theme("linux", PlatformTheme::Auto),
            "linux"
        );
        assert_eq!(
            resolve_effective_theme("linux", PlatformTheme::Macos),
            "macos"
        );
        Ok(())
    }
}
