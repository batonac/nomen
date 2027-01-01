//! The colours of desktops that have a whole colour scheme of their own.
//!
//! Slint follows the light or dark setting and the accent colour of Windows,
//! macOS and the desktop portal, which GNOME and KDE implement. Two desktops
//! offer more: KDE keeps its colour scheme in `kdeglobals`, and Noctalia writes
//! its palette for GTK and KDE applications. Noctalia's accent colour is not
//! available from the portal at all.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use i_slint_core::window::WindowInner;
use slint::language::ColorScheme;
use slint::{Color, ComponentHandle};

use super::generated::{AppWindow, Palette, SystemColors, Theme};
use crate::index::watcher::FolderWatch;

/// The least contrast for icons and large text, and for ordinary text, from
/// the Web Content Accessibility Guidelines.
const ICON_CONTRAST: f32 = 3.0;
const TEXT_CONTRAST: f32 = 4.5;

/// Where a desktop keeps its colours.
#[derive(Debug, Default, PartialEq)]
struct Source {
    /// In order of preference.
    files: Vec<PathBuf>,
    /// The files only count while this exists, because they stay behind when
    /// the user switches to another desktop.
    running: Option<PathBuf>,
}

impl Source {
    fn detect() -> Self {
        if cfg!(any(windows, target_os = "macos")) {
            return Self::default();
        }
        let var = |name| std::env::var(name).unwrap_or_default();
        let (Some(config), Some(data)) = (dirs::config_dir(), dirs::data_dir()) else {
            return Self::default();
        };
        let socket = dirs::runtime_dir()
            .map(|dir| dir.join(format!("noctalia-{}.sock", var("WAYLAND_DISPLAY"))));
        Self::of(&var("XDG_CURRENT_DESKTOP"), &config, &data, socket)
    }

    fn of(desktop: &str, config: &Path, data: &Path, noctalia: Option<PathBuf>) -> Self {
        let is = |name| desktop.split(':').any(|d| d.eq_ignore_ascii_case(name));
        if is("KDE") {
            let files = ["kdeglobals", "kdedefaults/kdeglobals"];
            Self { files: files.map(|f| config.join(f)).into(), running: None }
        } else if is("GNOME") || noctalia.is_none() {
            Self::default()
        } else {
            let files = vec![
                config.join("gtk-4.0/noctalia.css"),
                config.join("gtk-3.0/noctalia.css"),
                data.join("color-schemes/noctalia.colors"),
            ];
            Self { files, running: noctalia }
        }
    }

    fn read(&self) -> Option<SystemColors> {
        if self.running.as_ref().is_some_and(|path| !path.exists()) {
            return None;
        }
        self.files.iter().find_map(|path| {
            let text = std::fs::read_to_string(path).ok()?;
            let is_css = path.extension().is_some_and(|e| e == "css");
            let colors = if is_css { parse_gtk(&text) } else { parse_kde(&text) };
            colors.map(readable)
        })
    }

    /// The folders to watch: files are often replaced rather than changed.
    fn folders(&self) -> Vec<&Path> {
        let mut folders: Vec<_> =
            self.files.iter().chain(&self.running).filter_map(|f| f.parent()).collect();
        folders.sort_unstable();
        folders.dedup();
        folders
    }
}

/// Keeps a window in the colours of the desktop until dropped.
pub struct SystemTheme {
    _watches: Vec<FolderWatch>,
}

impl SystemTheme {
    /// Must be called from within a Tokio runtime.
    pub fn follow(window: &AppWindow) -> Self {
        let weak = window.as_weak();
        window.global::<Theme>().on_accent_changed(move || {
            if let Some(window) = weak.upgrade() {
                share_accent(&window);
            }
        });
        let source = Arc::new(Source::detect());
        apply(window, source.read());
        let watches = source.folders().into_iter().filter_map(|folder| {
            let (source, weak) = (Arc::clone(&source), window.as_weak());
            let on_change = move || {
                let colors = source.read();
                let _ = weak.upgrade_in_event_loop(move |window| apply(&window, colors));
            };
            // Without the folder there are no colours to follow either.
            FolderWatch::new(folder, on_change).ok()
        });
        Self { _watches: watches.collect() }
    }
}

/// Use these colours, or else the ones that Slint gets from the system.
fn apply(window: &AppWindow, colors: Option<SystemColors>) {
    let scheme = match &colors {
        None => ColorScheme::Unknown,
        Some(c) if luminance(c.background) < luminance(c.text) => ColorScheme::Dark,
        Some(_) => ColorScheme::Light,
    };
    window.global::<Palette>().set_color_scheme(scheme);
    let theme = window.global::<Theme>();
    theme.set_has_system_colors(colors.is_some());
    theme.set_system_colors(colors.unwrap_or_default());
    share_accent(window);
}

/// Give the stock widgets the accent colour of the colour scheme. Slint sets it
/// from the portal, whose colour is kept for when the colour scheme goes away.
fn share_accent(window: &AppWindow) {
    let theme = window.global::<Theme>();
    let context = WindowInner::from_pub(window.window()).context();
    let current = context.accent_color();
    if current != theme.get_shared_accent() {
        theme.set_portal_accent(current);
    }
    let accent = if theme.get_has_system_colors() {
        theme.get_system_colors().accent
    } else {
        theme.get_portal_accent()
    };
    theme.set_shared_accent(accent);
    context.set_accent_color(accent);
}

/// Colours defined as `@define-color name #rrggbb;`.
fn parse_gtk(css: &str) -> Option<SystemColors> {
    let colors: HashMap<_, _> = css
        .lines()
        .filter_map(|line| {
            let definition = line.trim().strip_prefix("@define-color")?;
            let (name, value) = definition.split_once(';')?.0.trim().split_once(' ')?;
            Some((name, parse_color(value)?))
        })
        .collect();
    let get = |names: &[&str]| names.iter().find_map(|name| colors.get(name).copied());
    let background = get(&["window_bg_color", "theme_bg_color"])?;
    let accent = get(&["accent_bg_color", "accent_color"])?;
    Some(SystemColors {
        background,
        surface: get(&["sidebar_bg_color", "card_bg_color", "popover_bg_color"])
            .unwrap_or(background),
        text: get(&["window_fg_color", "theme_fg_color"])?,
        accent,
        on_accent: get(&["accent_fg_color"]).unwrap_or(background),
        error: get(&["error_bg_color", "destructive_bg_color"]).unwrap_or(accent),
    })
}

/// A KDE colour scheme, which `kdeglobals` contains as well.
fn parse_kde(ini: &str) -> Option<SystemColors> {
    let mut group = "";
    let mut colors = HashMap::new();
    for line in ini.lines().map(str::trim) {
        if line.starts_with('[') {
            group = line;
        } else if let Some((key, value)) = line.split_once('=')
            && let Some(color) = parse_color(value)
        {
            colors.insert((group, key.trim()), color);
        }
    }
    let get = |group, key| colors.get(&(group, key)).copied();
    Some(SystemColors {
        background: get("[Colors:View]", "BackgroundNormal")?,
        surface: get("[Colors:Window]", "BackgroundNormal")?,
        text: get("[Colors:View]", "ForegroundNormal")?,
        accent: get("[Colors:Selection]", "BackgroundNormal")?,
        on_accent: get("[Colors:Selection]", "ForegroundNormal")?,
        error: get("[Colors:View]", "ForegroundNegative")?,
    })
}

/// `#rrggbb` or `red,green,blue`.
fn parse_color(text: &str) -> Option<Color> {
    let text = text.trim();
    if let Some(hex) = text.strip_prefix('#') {
        let value = u32::from_str_radix(hex, 16).ok().filter(|_| hex.len() == 6)?;
        return Some(Color::from_argb_encoded(0xff00_0000 | value));
    }
    let mut channels = text.split(',').map(|c| c.trim().parse::<u8>().ok());
    let mut next = || channels.next().flatten();
    Some(Color::from_rgb_u8(next()?, next()?, next()?))
}

/// The accent colour marks icons and links, and some of them are hard to see on
/// the background, so move those towards the colour of the text.
fn readable(mut colors: SystemColors) -> SystemColors {
    let chosen = colors.accent;
    for step in 1..=10_u8 {
        if contrast(colors.accent, colors.background) >= ICON_CONTRAST {
            break;
        }
        colors.accent = colors.text.mix(&chosen, f32::from(step) / 10.0);
    }
    if contrast(colors.on_accent, colors.accent) < TEXT_CONTRAST {
        let (black, white) = (Color::from_rgb_u8(0, 0, 0), Color::from_rgb_u8(255, 255, 255));
        let black_is_better = contrast(black, colors.accent) > contrast(white, colors.accent);
        colors.on_accent = if black_is_better { black } else { white };
    }
    colors
}

fn luminance(color: Color) -> f32 {
    let linear = |channel: u8| {
        let c = f32::from(channel) / 255.0;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * linear(color.red()) + 0.7152 * linear(color.green()) + 0.0722 * linear(color.blue())
}

fn contrast(a: Color, b: Color) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GTK: &str = "/* Generated by Noctalia */
        @define-color accent_color #33b1ff;
        @define-color accent_bg_color #33b1ff;
        @define-color accent_fg_color #161616;
        @define-color error_bg_color #ee5396;
        @define-color window_bg_color #161616;
        @define-color window_fg_color #f2f4f8;
        @define-color headerbar_backdrop_color @window_bg_color;
        @define-color sidebar_bg_color #262626;
        :root { --accent-color: #33b1ff; }";

    const KDE: &str = "[General]\nColorScheme=noctalia\n
        [Colors:Selection]\nBackgroundNormal=51,177,255\nForegroundNormal=22,22,22\n
        [Colors:View]\nBackgroundNormal=22,22,22\nForegroundNegative=238,83,150
        ForegroundNormal=242,244,248\n
        [Colors:Window]\nBackgroundNormal=38,38,38\nForegroundNormal=1,2,3\n";

    fn hex(text: &str) -> Color {
        parse_color(text).unwrap()
    }

    #[test]
    fn both_formats_give_the_same_colours() {
        let expected = SystemColors {
            background: hex("#161616"),
            surface: hex("#262626"),
            text: hex("#f2f4f8"),
            accent: hex("#33b1ff"),
            on_accent: hex("#161616"),
            error: hex("#ee5396"),
        };
        assert_eq!(parse_gtk(GTK), Some(expected.clone()));
        assert_eq!(parse_kde(KDE), Some(expected.clone()));
        assert_eq!(readable(expected.clone()), expected, "good colours stay as they are");
    }

    #[test]
    fn incomplete_schemes_are_not_used() {
        assert_eq!(parse_kde("[General]\nAccentColor=1,2,3\n"), None);
        assert_eq!(parse_gtk("@define-color accent_color #33b1ff;"), None);
        assert_eq!(parse_color("#12"), None);
        assert_eq!(parse_color("1,2"), None);
        assert_eq!(parse_color("#é1234"), None);
    }

    #[test]
    fn any_accent_is_readable() {
        for (background, text) in [("#ffffff", "#232629"), ("#161616", "#f2f4f8")] {
            for accent in ["#ffff00", "#ffffff", "#000000", "#0000ff", "#808080", "#33b1ff"] {
                let colors = readable(SystemColors {
                    background: hex(background),
                    text: hex(text),
                    accent: hex(accent),
                    on_accent: hex(accent),
                    ..Default::default()
                });
                assert!(contrast(colors.accent, colors.background) >= ICON_CONTRAST, "{accent}");
                assert!(contrast(colors.on_accent, colors.accent) >= TEXT_CONTRAST, "{accent}");
            }
        }
    }

    #[test]
    fn each_desktop_has_its_own_source() {
        let dir = tempfile::tempdir().unwrap();
        let (config, data) = (dir.path().join("config"), dir.path().join("data"));
        let socket = dir.path().join("noctalia.sock");
        let source = |desktop| Source::of(desktop, &config, &data, Some(socket.clone()));
        assert_eq!(source("ubuntu:GNOME"), Source::default());

        std::fs::create_dir_all(config.join("gtk-4.0")).unwrap();
        std::fs::write(config.join("gtk-4.0/noctalia.css"), GTK).unwrap();
        assert_eq!(source("niri").read(), None, "left behind by another session");
        std::fs::write(&socket, "").unwrap();
        assert_eq!(source("niri").read(), parse_gtk(GTK));

        assert_eq!(source("KDE").read(), None);
        std::fs::write(config.join("kdeglobals"), KDE).unwrap();
        assert_eq!(source("KDE").read(), parse_kde(KDE));
    }

    #[test]
    fn the_window_follows_the_desktop_and_falls_back_to_the_system() {
        i_slint_backend_testing::init_no_event_loop();
        let window = AppWindow::new().unwrap();
        let theme = window.global::<Theme>();
        let context = WindowInner::from_pub(window.window()).context();
        let system = hex("#3584e4");
        context.set_color_scheme(ColorScheme::Light);
        context.set_accent_color(system);
        apply(&window, None);
        assert!(luminance(theme.get_background()) > 0.8);
        assert!(contrast(theme.get_accent(), theme.get_background()) >= ICON_CONTRAST);
        context.set_color_scheme(ColorScheme::Dark);
        assert!(luminance(theme.get_background()) < 0.1);
        assert!(contrast(theme.get_accent(), theme.get_background()) >= ICON_CONTRAST);

        context.set_color_scheme(ColorScheme::Light);
        let colors = parse_gtk(GTK).unwrap();
        apply(&window, Some(colors.clone()));
        assert_eq!(theme.get_background(), colors.background);
        assert_eq!(theme.get_accent(), colors.accent);
        assert_eq!(context.accent_color(), colors.accent);
        assert!(luminance(window.global::<Palette>().get_background().color()) < 0.1);

        // The portal answers later.
        let changed = hex("#e66100");
        context.set_accent_color(changed);
        share_accent(&window);
        assert_eq!(context.accent_color(), colors.accent);

        apply(&window, None);
        assert_eq!(context.accent_color(), changed);
        assert!(luminance(theme.get_background()) > 0.8);
    }
}
