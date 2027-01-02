//! The menu of files, and choosing the program to open them with.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use tokio::sync::mpsc;
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use super::Controller;
use super::generated::{AppData, Drag, Openers};
use crate::apps::{App, Apps, Suitable, Target};

/// How long the menu may wait for the programs and for their icons. It can't
/// be changed any more once it is shown.
const APPS_DELAY: Duration = Duration::from_millis(400);
const ICONS_DELAY: Duration = Duration::from_millis(120);

pub struct OpenersState {
    apps: RefCell<Arc<Apps>>,
    icons: RefCell<HashMap<String, Image>>,
    /// Identifies the latest menu that was asked for.
    menu: Cell<u64>,
    choice: RefCell<Choice>,
}

/// What the dialog is about.
#[derive(Default)]
struct Choice {
    targets: Vec<Target>,
    /// Those that are made for these files come first.
    apps: Vec<App>,
    suitable: usize,
    /// Which files the default could be changed for.
    alike: Option<String>,
}

impl Default for OpenersState {
    fn default() -> Self {
        Self {
            apps: RefCell::new(Arc::new(Apps::nothing())),
            icons: RefCell::default(),
            menu: Cell::default(),
            choice: RefCell::default(),
        }
    }
}

fn to_image(icon: &image::RgbaImage) -> Image {
    let (width, height) = icon.dimensions();
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(icon, width, height))
}

impl Controller {
    /// Open files with the programs of the system.
    pub fn use_apps(self: &Rc<Self>, apps: Apps) {
        let apps = Arc::new(apps);
        *self.openers.apps.borrow_mut() = Arc::clone(&apps);
        // Looked up ahead, so that the first menu doesn't have to wait.
        drop(spawn_blocking(move || apps.suitable(&[])));
    }

    fn apps(&self) -> Arc<Apps> {
        Arc::clone(&self.openers.apps.borrow())
    }

    /// The selected files, or else the current one.
    fn targets(&self) -> Vec<Target> {
        let state = self.state.borrow();
        let rows = state.rows.borrow();
        let selected = rows.iter().filter(|r| state.selection.contains(&r.path));
        let target = |r: &super::FileRow| Target { path: (&r.path).into(), folder: r.is_folder() };
        let targets: Vec<Target> = selected.map(target).collect();
        drop(rows);
        drop(state);
        if targets.is_empty() { self.current().iter().map(target).collect() } else { targets }
    }

    /// Show the menu where the pointer is: for the selected files, or for the
    /// open folder if the pointer is beside them.
    pub(super) fn show_menu(self: &Rc<Self>, for_files: bool) {
        let drag = self.window.global::<Drag>();
        let (x, y) = (drag.get_x(), drag.get_y());
        let request = self.openers.menu.get() + 1;
        self.openers.menu.set(request);

        let targets = if for_files { self.targets() } else { Vec::new() };
        let apps = self.apps();
        let (sender, mut found) = mpsc::unbounded_channel();
        drop(spawn_blocking(move || {
            let suitable =
                if targets.is_empty() { Suitable::default() } else { apps.suitable(&targets) };
            let ids: Vec<String> = suitable.apps.iter().map(|a| a.id.clone()).collect();
            let _ = sender.send((suitable, Vec::new()));
            let icons = ids.into_iter().filter_map(|id| Some((apps.icon(&id)?, id))).collect();
            let _ = sender.send((Suitable::default(), icons));
        }));
        let work = async move {
            let suitable = timeout(APPS_DELAY, found.recv()).await.ok().flatten();
            let icons = match suitable {
                Some(_) => timeout(ICONS_DELAY, found.recv()).await.ok().flatten(),
                None => None,
            };
            let icons: Vec<(image::RgbaImage, String)> = icons.map(|(_, i)| i).unwrap_or_default();
            (suitable.map(|(s, _)| s).unwrap_or_default(), icons)
        };
        self.spawn(work, move |this, (suitable, icons)| {
            if this.openers.menu.get() != request {
                return;
            }
            let icons = icons.iter().map(|(icon, id)| (id.clone(), to_image(icon)));
            this.openers.icons.borrow_mut().extend(icons);
            let mut apps: Vec<AppData> = suitable.apps.iter().map(|a| this.app_data(a)).collect();
            if let Some(first) = apps.first_mut().filter(|_| suitable.has_default) {
                first.name = format!("{} (default)", first.name).into();
            }
            this.window.global::<Openers>().set_suitable(ModelRc::new(VecModel::from(apps)));
            this.window.set_menu_for_files(for_files);
            this.window.invoke_show_files_menu(x, y);
        });
    }

    fn app_data(&self, app: &App) -> AppData {
        AppData {
            id: app.id.as_str().into(),
            name: app.name.as_str().into(),
            icon: self.openers.icons.borrow().get(&app.id).cloned().unwrap_or_default(),
            heading: slint::SharedString::default(),
        }
    }

    /// Open a file with the default program, or ask if there is none.
    pub(super) fn open_file(self: &Rc<Self>, path: PathBuf) {
        let apps = self.apps();
        let target = Target { path, folder: false };
        let work = spawn_blocking(move || (apps.open(&target), target));
        self.attempt(work, |this, (result, target)| match result {
            Ok(true) => {}
            Ok(false) => this.choose_app(vec![target]),
            Err(e) => this.fail(e),
        });
    }

    pub(super) fn open_with(self: &Rc<Self>, id: String) {
        self.start_app(id, self.targets(), false);
    }

    fn start_app(self: &Rc<Self>, id: String, targets: Vec<Target>, always: bool) {
        let apps = self.apps();
        let work = spawn_blocking(move || {
            // It should open even if it can't become the default.
            let changed = if always { apps.set_default(&id, &targets) } else { Ok(()) };
            apps.open_with(&id, &targets).and(changed)
        });
        self.attempt(work, |this, result| {
            if let Err(e) = result {
                this.fail(e);
            }
        });
    }

    /// Let the user choose from all programs.
    pub(super) fn ask_for_app(self: &Rc<Self>) {
        let targets = self.targets();
        if targets.is_empty() {
            return;
        }
        // The dialog of the system takes only one.
        let current = self.current().map(|r| PathBuf::from(r.path));
        let current = current.filter(|c| targets.iter().any(|t| t.path == *c));
        let path = current.unwrap_or_else(|| targets[0].path.clone());
        let apps = self.apps();
        self.attempt(spawn_blocking(move || apps.ask(&path)), move |this, result| match result {
            Ok(true) => {}
            Ok(false) => this.choose_app(targets),
            Err(e) => this.fail(e),
        });
    }

    fn choose_app(self: &Rc<Self>, targets: Vec<Target>) {
        let apps = self.apps();
        let work = spawn_blocking(move || {
            let mut list = apps.suitable(&targets).apps;
            let suitable = list.len();
            let others = apps.all().into_iter().filter(|a| list.iter().all(|s| s.id != a.id));
            let others: Vec<App> = others.collect();
            list.extend(others);
            let alike = apps.alike(&targets);
            Choice { targets, apps: list, suitable, alike }
        });
        self.attempt(work, |this, choice| {
            let title = match choice.targets.as_slice() {
                [one] => {
                    let name = one.path.file_name().unwrap_or_default().to_string_lossy();
                    format!("Open “{name}” with")
                }
                many => format!("Open {} items with", many.len()),
            };
            let openers = this.window.global::<Openers>();
            openers.set_title(title.into());
            let always = choice.alike.as_ref();
            let always = always.map(|files| format!("Always open {files} with this program"));
            openers.set_always_text(always.unwrap_or_default().into());
            openers.set_always(false);
            let ids: Vec<String> = choice.apps.iter().map(|a| a.id.clone()).collect();
            *this.openers.choice.borrow_mut() = choice;
            this.search_apps("");
            openers.set_choosing(true);
            this.load_icons(ids);
        });
    }

    /// Show the icons in the dialog as they arrive.
    fn load_icons(self: &Rc<Self>, mut ids: Vec<String>) {
        ids.retain(|id| !self.openers.icons.borrow().contains_key(id));
        let apps = self.apps();
        let (sender, mut icons) = mpsc::unbounded_channel();
        drop(spawn_blocking(move || {
            for id in ids {
                if let Some(icon) = apps.icon(&id)
                    && sender.send((id, icon)).is_err()
                {
                    return;
                }
            }
        }));
        let weak = Rc::downgrade(self);
        let result = slint::spawn_local(async move {
            while let Some((id, icon)) = icons.recv().await {
                let Some(this) = weak.upgrade() else { return };
                let icon = to_image(&icon);
                let found = this.window.global::<Openers>().get_found();
                let row = found.iter().position(|app| app.id == id);
                if let Some((row, app)) = row.and_then(|row| Some((row, found.row_data(row)?))) {
                    found.set_row_data(row, AppData { icon: icon.clone(), ..app });
                }
                this.openers.icons.borrow_mut().insert(id, icon);
            }
        });
        // Only fails when the event loop has ended, and the window with it.
        let _ = result;
    }

    pub(super) fn search_apps(&self, query: &str) {
        let query = query.trim().to_lowercase();
        let choice = self.openers.choice.borrow();
        let mut found = Vec::new();
        for (i, app) in choice.apps.iter().enumerate() {
            if !app.name.to_lowercase().contains(&query) {
                continue;
            }
            let mut data = self.app_data(app);
            if query.is_empty() && i == 0 && choice.suitable > 0 {
                data.heading = "Recommended".into();
            } else if query.is_empty() && i == choice.suitable {
                data.heading = "All Programs".into();
            }
            found.push(data);
        }
        let openers = self.window.global::<Openers>();
        openers.set_found(ModelRc::new(VecModel::from(found)));
        openers.set_current(0);
    }

    pub(super) fn choose_found(self: &Rc<Self>) {
        let openers = self.window.global::<Openers>();
        let row = usize::try_from(openers.get_current()).ok();
        let Some(app) = row.and_then(|row| openers.get_found().row_data(row)) else { return };
        let targets = std::mem::take(&mut self.openers.choice.borrow_mut().targets);
        let always = openers.get_always() && !openers.get_always_text().is_empty();
        self.close_chooser();
        self.start_app(app.id.into(), targets, always);
    }

    pub(super) fn close_chooser(&self) {
        self.window.global::<Openers>().set_choosing(false);
        self.window.invoke_focus_grid();
    }
}
