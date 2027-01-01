//! The frame of the window. Nomen's toolbar takes the place of a title bar, so
//! it also has the buttons for the window, arranged as the desktop has them:
//! GNOME and others tell through the desktop portal, KDE keeps the order in
//! `kwinrc`, and Windows always has the same. macOS draws its own on top.

use std::path::Path;
use std::time::Duration;

use slint::platform::{PointerEventButton, WindowEvent};
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::dpi::LogicalPosition;
use slint::{ComponentHandle, ModelRc, PlatformError};

use super::generated::{AppWindow, Frame, WindowButton};
#[cfg(not(any(windows, target_os = "macos")))]
use crate::index::watcher::FolderWatch;

/// Up to the end of the last of the three buttons, and a gap.
#[cfg(target_os = "macos")]
const ROOM_FOR_BUTTONS: f32 = 78.0;

/// The buttons at the left and the right, from left to right.
#[cfg_attr(target_os = "macos", allow(dead_code))]
#[derive(Clone, Debug, Default, PartialEq)]
struct Buttons {
    left: Vec<WindowButton>,
    right: Vec<WindowButton>,
}

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
impl Buttons {
    fn usual() -> Self {
        let right = vec![WindowButton::Minimize, WindowButton::Maximize, WindowButton::Close];
        Self { left: Vec::new(), right }
    }

    /// Such as `appmenu:minimize,maximize,close`.
    fn from_gnome(layout: &str) -> Self {
        let side = |names: &str| {
            let button = |name: &str| match name.trim() {
                "minimize" => Some(WindowButton::Minimize),
                "maximize" => Some(WindowButton::Maximize),
                "close" => Some(WindowButton::Close),
                _ => None,
            };
            names.split(',').filter_map(button).collect()
        };
        let (left, right) = layout.split_once(':').unwrap_or((layout, ""));
        Self { left: side(left), right: side(right) }
    }

    /// From the contents of `kwinrc`, which has one letter for each button.
    fn from_kde(ini: &str) -> Self {
        let (mut left, mut right) = ("MS", "HIAX");
        let mut in_group = false;
        for line in ini.lines().map(str::trim) {
            if line.starts_with('[') {
                in_group = line == "[org.kde.kdecoration2]";
            } else if in_group && let Some((key, value)) = line.split_once('=') {
                match key.trim() {
                    "ButtonsOnLeft" => left = value.trim(),
                    "ButtonsOnRight" => right = value.trim(),
                    _ => {}
                }
            }
        }
        let side = |letters: &str| {
            let button = |letter| match letter {
                'I' => Some(WindowButton::Minimize),
                'A' => Some(WindowButton::Maximize),
                'X' => Some(WindowButton::Close),
                _ => None,
            };
            letters.chars().filter_map(button).collect()
        };
        Self { left: side(left), right: side(right) }
    }

    fn read_kde(config: &Path) -> Self {
        Self::from_kde(&std::fs::read_to_string(config.join("kwinrc")).unwrap_or_default())
    }

    fn apply(self, window: &AppWindow) {
        let frame = window.global::<Frame>();
        frame.set_left(ModelRc::from(self.left.as_slice()));
        frame.set_right(ModelRc::from(self.right.as_slice()));
    }
}

/// To be called before there is any window.
pub fn prepare() -> Result<(), PlatformError> {
    #[cfg(target_os = "macos")]
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(|attributes| {
            use slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;
            attributes
                .with_titlebar_transparent(true)
                .with_title_hidden(true)
                .with_fullsize_content_view(true)
        })
        .select()?;
    #[cfg(windows)]
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(|attributes| {
            use slint::winit_030::winit::platform::windows::{
                CornerPreference, WindowAttributesExtWindows,
            };
            attributes.with_undecorated_shadow(true).with_corner_preference(CornerPreference::Round)
        })
        .select()?;
    Ok(())
}

/// Keeps the buttons as the desktop has them until dropped.
#[derive(Default)]
pub struct WindowFrame {
    #[cfg(not(any(windows, target_os = "macos")))]
    _watch: Option<FolderWatch>,
}

impl WindowFrame {
    /// Must be called from within a Tokio runtime.
    pub fn follow(window: &AppWindow) -> Self {
        connect(window);
        #[cfg(target_os = "macos")]
        {
            let frame = window.global::<Frame>();
            frame.set_own(false);
            frame.set_room_for_buttons(ROOM_FOR_BUTTONS);
            Self::default()
        }
        #[cfg(windows)]
        {
            window.global::<Frame>().set_windows_style(true);
            Buttons::usual().apply(window);
            Self::default()
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
            let is_kde = desktop.split(':').any(|d| d.eq_ignore_ascii_case("KDE"));
            let weak = window.as_weak();
            if is_kde && let Some(config) = dirs::config_dir() {
                Buttons::read_kde(&config).apply(window);
                let folder = config.clone();
                let on_change = move || {
                    let buttons = Buttons::read_kde(&config);
                    let _ = weak.upgrade_in_event_loop(move |window| buttons.apply(&window));
                };
                return Self { _watch: FolderWatch::new(&folder, on_change).ok() };
            }
            // Every desktop has this one, so it can be there from the start.
            Buttons { left: Vec::new(), right: vec![WindowButton::Close] }.apply(window);
            tokio::spawn(async move {
                let show = |buttons: Buttons| {
                    let _ = weak.upgrade_in_event_loop(move |window| buttons.apply(&window));
                };
                if portal::follow(|layout| show(Buttons::from_gnome(layout))).await.is_err() {
                    show(Buttons::usual());
                }
            });
            Self::default()
        }
    }
}

fn connect(window: &AppWindow) {
    let frame = window.global::<Frame>();
    let weak = window.as_weak();
    frame.on_minimize(move || {
        let Some(window) = weak.upgrade() else { return };
        // Not through Slint, which would take the window to be minimized for
        // good, as Wayland doesn't tell when it no longer is.
        window.window().with_winit_window(|w| w.set_minimized(true));
    });
    let weak = window.as_weak();
    frame.on_toggle_maximized(move || {
        let Some(window) = weak.upgrade() else { return };
        // Not through Slint either: desktops are free to ignore it.
        let window = window.window();
        if window.with_winit_window(|w| w.set_maximized(!w.is_maximized())).is_none() {
            window.set_maximized(!window.is_maximized());
        }
    });
    let weak = window.as_weak();
    frame.on_show_menu(move |x, y| {
        let Some(window) = weak.upgrade() else { return };
        window.window().with_winit_window(|w| w.show_window_menu(LogicalPosition::new(x, y)));
        // The menu takes the release of the button, and until Slint sees one it
        // would give the next click to the title bar.
        let weak = window.as_weak();
        slint::Timer::single_shot(Duration::ZERO, move || {
            let Some(window) = weak.upgrade() else { return };
            let position = slint::LogicalPosition::new(x, y);
            let button = PointerEventButton::Right;
            let release = WindowEvent::PointerReleased { position, button };
            let _ = window.window().dispatch_event_with_result(release);
        });
    });
}

#[cfg(not(any(windows, target_os = "macos")))]
mod portal {
    use zbus::export::ordered_stream::OrderedStreamExt;
    use zbus::zvariant::{OwnedValue, Value};

    const NAMESPACE: &str = "org.gnome.desktop.wm.preferences";
    const KEY: &str = "button-layout";

    /// Calls `show` with the order of the buttons, now and when it changes.
    /// Fails if the desktop has none.
    pub async fn follow(show: impl Fn(&str)) -> zbus::Result<()> {
        let connection = zbus::Connection::session().await?;
        let settings = zbus::Proxy::new(
            &connection,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Settings",
        )
        .await?;
        // Before asking, so as not to miss a change.
        let mut changes = settings.receive_signal("SettingChanged").await?;
        let value: OwnedValue = settings.call("ReadOne", &(NAMESPACE, KEY)).await?;
        show(value.downcast_ref::<&str>()?);
        while let Some(message) = changes.next().await {
            let body = message.body();
            let Ok((namespace, key, value)) = body.deserialize::<(&str, &str, Value<'_>)>() else {
                continue;
            };
            if (namespace, key) == (NAMESPACE, KEY)
                && let Ok(layout) = value.downcast_ref::<&str>()
            {
                show(layout);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use WindowButton::{Close, Maximize, Minimize};

    use super::*;

    #[test]
    fn the_order_of_buttons_is_understood() {
        let gnome = Buttons::from_gnome;
        assert_eq!(gnome("appmenu:minimize,maximize,close"), Buttons::usual());
        assert_eq!(
            gnome("close, minimize:icon"),
            Buttons { left: vec![Close, Minimize], right: vec![] }
        );
        assert_eq!(gnome(""), Buttons::default());

        assert_eq!(Buttons::from_kde(""), Buttons::usual());
        let kwin =
            "[Other]\nButtonsOnLeft=X\n[org.kde.kdecoration2]\nButtonsOnLeft=XA\nButtonsOnRight=\n";
        assert_eq!(Buttons::from_kde(kwin), Buttons { left: vec![Close, Maximize], right: vec![] });
    }

    #[test]
    fn the_buttons_control_the_window() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        app.show().unwrap();
        let window = app.window();
        window.set_size(slint::LogicalSize::new(1000.0, 600.0));
        // The first button is the last one on the right.
        let press_at = |x: f32| {
            let position = slint::LogicalPosition::new(x, 20.0);
            let button = PointerEventButton::Left;
            for event in [
                WindowEvent::PointerMoved { position },
                WindowEvent::PointerPressed { position, button },
                WindowEvent::PointerReleased { position, button },
            ] {
                window.dispatch_event_with_result(event).unwrap();
            }
        };
        let press = |button: u8| press_at(980.0 - 28.0 * f32::from(button));
        connect(&app);
        Buttons::usual().apply(&app);
        press(1);
        assert!(window.is_maximized());
        press(1);
        assert!(!window.is_maximized());

        // What is free of the toolbar works like a title bar.
        press_at(200.0);
        press_at(200.0);
        assert!(window.is_maximized());
        window.set_maximized(false);

        app.global::<Frame>().set_own(false);
        press(0);
        assert!(window.is_visible(), "the system has its own buttons");
        app.global::<Frame>().set_own(true);
        Buttons::from_gnome(":close").apply(&app);
        press(1);
        assert!(!window.is_maximized());
        press(0);
        assert!(!window.is_visible());
    }
}
