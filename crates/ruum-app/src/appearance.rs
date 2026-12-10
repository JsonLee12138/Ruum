//! Light, dark, or system-following theme appearance across macOS, Linux, and
//! Windows.
//!
//! On Omarchy Linux when [`ThemeMode::System`] is selected and Omarchy theme
//! files exist, `gpui-omarchy` follows the desktop's theme files. Otherwise
//! `ThemeMode::System` tracks the OS light/dark preference, while
//! [`ThemeMode::Light`] and [`ThemeMode::Dark`] override the palette (and
//! macOS `NSApplication.appearance`) immediately at runtime without restart.

use std::fmt;
use std::path::Path;

use gpui_kit::{App, Global, Window, WindowAppearance};
use gpui_omarchy::Theme;
use ruum_core::storage::ThemeMode;

/// Operating system family for native window appearance integration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppearanceOs {
    MacOs,
    Linux,
    Windows,
}

/// Adapter interface encapsulating OS-level appearance overrides.
pub trait AppearanceAdapter: Send + Sync + fmt::Debug {
    #[cfg(test)]
    fn os_kind(&self) -> AppearanceOs;

    /// Apply or clear the native OS window chrome appearance for `mode`.
    fn apply_native_appearance(&self, mode: ThemeMode);
}

/// macOS `NSApplication::setAppearance` adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MacOsAppearanceAdapter;

impl AppearanceAdapter for MacOsAppearanceAdapter {
    #[cfg(test)]
    fn os_kind(&self) -> AppearanceOs {
        AppearanceOs::MacOs
    }

    fn apply_native_appearance(&self, mode: ThemeMode) {
        #[cfg(target_os = "macos")]
        if !cfg!(test)
            && let Some(mtm) = objc2::MainThreadMarker::new()
        {
            let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
            match mode {
                ThemeMode::System => app.setAppearance(None),
                ThemeMode::Light => {
                    let name =
                        objc2_foundation::ns_string!("NSAppearanceNameAqua");
                    let appearance =
                        objc2_app_kit::NSAppearance::appearanceNamed(name);
                    app.setAppearance(appearance.as_deref());
                }
                ThemeMode::Dark => {
                    let name = objc2_foundation::ns_string!(
                        "NSAppearanceNameDarkAqua"
                    );
                    let appearance =
                        objc2_app_kit::NSAppearance::appearanceNamed(name);
                    app.setAppearance(appearance.as_deref());
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = mode;
    }
}

/// Linux appearance adapter (CSD titlebar & content repaint live via GPUI).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinuxAppearanceAdapter;

impl AppearanceAdapter for LinuxAppearanceAdapter {
    #[cfg(test)]
    fn os_kind(&self) -> AppearanceOs {
        AppearanceOs::Linux
    }

    fn apply_native_appearance(&self, _mode: ThemeMode) {}
}

/// Windows appearance adapter (content repaints live via GPUI).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowsAppearanceAdapter;

impl AppearanceAdapter for WindowsAppearanceAdapter {
    #[cfg(test)]
    fn os_kind(&self) -> AppearanceOs {
        AppearanceOs::Windows
    }

    fn apply_native_appearance(&self, _mode: ThemeMode) {}
}

/// Factory selecting the [`AppearanceAdapter`] for the host or a requested OS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppearanceFactory;

impl AppearanceFactory {
    /// Detect the current operating system family.
    #[must_use]
    pub const fn current_os() -> AppearanceOs {
        if cfg!(target_os = "macos") {
            AppearanceOs::MacOs
        } else if cfg!(windows) {
            AppearanceOs::Windows
        } else {
            AppearanceOs::Linux
        }
    }

    /// Instantiate the adapter for a specific target OS.
    #[must_use]
    pub fn create_for(os: AppearanceOs) -> Box<dyn AppearanceAdapter> {
        match os {
            AppearanceOs::MacOs => Box::new(MacOsAppearanceAdapter),
            AppearanceOs::Linux => Box::new(LinuxAppearanceAdapter),
            AppearanceOs::Windows => Box::new(WindowsAppearanceAdapter),
        }
    }

    /// Instantiate the adapter for the current host OS.
    #[must_use]
    pub fn create() -> Box<dyn AppearanceAdapter> {
        Self::create_for(Self::current_os())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ActiveThemeMode(ThemeMode);

impl Global for ActiveThemeMode {}

/// Currently active [`ThemeMode`] stored in GPUI global state.
#[must_use]
pub fn current_theme_mode(cx: &App) -> ThemeMode {
    cx.try_global::<ActiveThemeMode>()
        .map_or(ThemeMode::System, |state| state.0)
}

/// Whether the system appearance, rather than an Omarchy theme, decides the
/// colours: unless an Omarchy theme is installed, on macOS and Windows, and
/// on a Linux desktop that states a preference.
pub fn follows_system(home: Option<&Path>) -> bool {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    states_a_preference(&desktop)
        && !home.is_some_and(|home| {
            [".local/state/omarchy/current", ".config/omarchy/current"]
                .iter()
                .any(|theme| home.join(theme).exists())
        })
}

/// Whether the system has a light or dark setting to follow. macOS and
/// Windows always do. On Linux GPUI asks the desktop portal, which reads "no
/// preference" as light: a window manager that never sets one would turn
/// the app light, so only GNOME and KDE, whose settings do, are followed.
fn states_a_preference(desktop: &str) -> bool {
    cfg!(any(target_os = "macos", windows))
        || desktop.split(':').any(|name| {
            ["gnome", "kde", "ubuntu", "unity", "pantheon", "cinnamon"]
                .contains(&name.to_ascii_lowercase().as_str())
        })
}

/// Apply the palette for `appearance`. Applying an explicit theme also stops
/// gpui-omarchy watching for theme files that are not there.
pub fn apply(appearance: WindowAppearance, cx: &mut App) {
    let theme = match appearance {
        WindowAppearance::Light | WindowAppearance::VibrantLight => {
            Theme::flexoki_light()
        }
        WindowAppearance::Dark | WindowAppearance::VibrantDark => {
            Theme::tokyo_night()
        }
    };
    theme.apply(cx);
}

/// Apply `mode` immediately across native chrome and all open GPUI windows.
pub fn apply_theme_mode(
    mode: ThemeMode,
    system_appearance: WindowAppearance,
    cx: &mut App,
) {
    cx.set_global(ActiveThemeMode(mode));
    // Reset or override native application appearance before reading
    // `cx.window_appearance()` so switching back to `System` resolves the OS
    // appearance rather than the previous override.
    AppearanceFactory::create().apply_native_appearance(mode);
    match mode {
        ThemeMode::Light => {
            Theme::flexoki_light().apply(cx);
        }
        ThemeMode::Dark => {
            Theme::tokyo_night().apply(cx);
        }
        ThemeMode::System => {
            let eff = if cfg!(target_os = "macos") && !cfg!(test) {
                cx.window_appearance()
            } else {
                system_appearance
            };
            if cfg!(test) || follows_system(std::env::home_dir().as_deref()) {
                apply(eff, cx);
            } else {
                Theme::follow_system(cx);
            }
        }
    }
}

/// Follow `window`'s appearance whenever [`ThemeMode::System`] is active.
pub fn follow(window: &Window) {
    window
        .observe_window_appearance(|window, cx| {
            if current_theme_mode(cx) == ThemeMode::System
                && (cfg!(test)
                    || follows_system(std::env::home_dir().as_deref()))
            {
                apply(window.appearance(), cx);
            }
            crate::refresh_tray_status(cx);
        })
        .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::base::ThemeAppearance;
    use gpui_omarchy::ActiveTheme as _;

    #[test]
    fn a_linux_desktop_is_followed_only_if_it_states_a_preference() {
        let native = cfg!(any(target_os = "macos", windows));
        assert!(states_a_preference("ubuntu:GNOME"));
        assert!(states_a_preference("KDE"));
        assert_eq!(states_a_preference("Hyprland"), native);
        assert_eq!(states_a_preference(""), native);
    }

    #[test]
    fn appearance_factory_covers_all_three_platforms() {
        for (os, expected) in [
            (AppearanceOs::MacOs, AppearanceOs::MacOs),
            (AppearanceOs::Linux, AppearanceOs::Linux),
            (AppearanceOs::Windows, AppearanceOs::Windows),
        ] {
            let adapter = AppearanceFactory::create_for(os);
            assert_eq!(adapter.os_kind(), expected);
            for mode in ThemeMode::ALL {
                adapter.apply_native_appearance(mode);
            }
        }
    }

    #[gpui_kit::test]
    #[allow(
        clippy::needless_pass_by_ref_mut,
        reason = "gpui_kit::test passes &mut TestAppContext"
    )]
    fn apply_theme_mode_switches_live_between_system_light_and_dark(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_omarchy::init(cx);
            apply_theme_mode(ThemeMode::Light, WindowAppearance::Dark, cx);
            assert_eq!(current_theme_mode(cx), ThemeMode::Light);
            assert_eq!(cx.omarchy().appearance, ThemeAppearance::Light);

            apply_theme_mode(ThemeMode::Dark, WindowAppearance::Light, cx);
            assert_eq!(current_theme_mode(cx), ThemeMode::Dark);
            assert_eq!(cx.omarchy().appearance, ThemeAppearance::Dark);

            apply_theme_mode(ThemeMode::System, WindowAppearance::Light, cx);
            assert_eq!(current_theme_mode(cx), ThemeMode::System);
            assert_eq!(cx.omarchy().appearance, ThemeAppearance::Light);

            apply_theme_mode(ThemeMode::System, WindowAppearance::Dark, cx);
            assert_eq!(cx.omarchy().appearance, ThemeAppearance::Dark);
        });
    }
}
