//! The part of the [`Controller`] that deals with the sidebar of places.

use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

use slint::{ComponentHandle, ModelRc, VecModel};
use tokio::sync::mpsc;
use tokio::task::spawn_blocking;

use super::Controller;
use super::generated::{PlaceData, PlaceList};
use super::views::PLACES_WIDTHS;
use crate::places::{Group, Kind, Place, Places, Watch};

const GROUPS: [(Group, &str); 2] =
    [(Group::Favorites, "Favorites"), (Group::Locations, "Locations")];

#[derive(Default)]
pub struct PlacesState {
    source: Option<Arc<Places>>,
    watch: Option<Watch>,
    all: Vec<Place>,
    /// Those that are not pins, and so can't be removed, by path.
    pub hidden: BTreeSet<String>,
    /// The names of groups.
    pub collapsed: BTreeSet<String>,
    /// What each row of the sidebar shows; nothing for a heading.
    rows: Vec<Option<Place>>,
}

fn icon(kind: Kind) -> &'static str {
    match kind {
        Kind::Folder => "folder",
        Kind::Home => "home",
        Kind::Desktop => "desktop",
        Kind::Documents => "documents",
        Kind::Downloads => "downloads",
        Kind::Music => "music",
        Kind::Pictures => "pictures",
        Kind::Videos => "videos",
        Kind::Computer => "computer",
        Kind::Drive => "drive",
        Kind::Network => "network",
    }
}

impl Controller {
    /// Show these places, and keep them up to date.
    pub fn follow_places(self: &Rc<Self>, places: Places) {
        let places = Arc::new(places);
        let (changed, mut changes) = mpsc::unbounded_channel();
        let watch = places.watch(move || {
            let _ = changed.send(());
        });
        self.window.set_can_pin(places.can_pin());
        {
            let mut state = self.places.borrow_mut();
            state.source = Some(places);
            state.watch = Some(watch);
        }
        self.load_places();
        let weak = Rc::downgrade(self);
        let _ = slint::spawn_local(async move {
            while changes.recv().await.is_some() {
                while changes.try_recv().is_ok() {}
                let Some(this) = weak.upgrade() else { return };
                this.load_places();
            }
        });
    }

    fn load_places(self: &Rc<Self>) {
        let Some(source) = self.places.borrow().source.clone() else { return };
        let request = self.places_request.get() + 1;
        self.places_request.set(request);
        self.attempt(spawn_blocking(move || source.load()), move |this, places| {
            if this.places_request.get() == request && this.places.borrow().all != places {
                this.places.borrow_mut().all = places;
                this.sync_places();
            }
        });
    }

    pub(super) fn sync_places(&self) {
        let list = self.window.global::<PlaceList>();
        let mut state = self.places.borrow_mut();
        let mut rows = Vec::new();
        let mut data = Vec::new();
        for (group, title) in GROUPS {
            let shown = |p: &&Place| p.group == group && !state.hidden.contains(&p.path);
            let places: Vec<_> = state.all.iter().filter(shown).cloned().collect();
            // The heading stays if all are hidden, as it leads back to them.
            if !state.all.iter().any(|p| p.group == group) {
                continue;
            }
            let collapsed = state.collapsed.contains(title);
            rows.push(None);
            data.push(PlaceData {
                header: true,
                collapsed,
                name: title.into(),
                ..Default::default()
            });
            for place in places.into_iter().filter(|_| !collapsed) {
                data.push(PlaceData {
                    name: place.name.as_str().into(),
                    path: place.path.as_str().into(),
                    kind: icon(place.kind).into(),
                    pinned: place.pinned,
                    ..Default::default()
                });
                rows.push(Some(place));
            }
        }
        list.set_has_hidden(state.all.iter().any(|p| state.hidden.contains(&p.path)));
        state.rows = rows;
        drop(state);
        list.set_places(ModelRc::new(VecModel::from(data)));
    }

    fn place_at(&self, index: i32) -> Option<Place> {
        let index = usize::try_from(index).ok()?;
        self.places.borrow().rows.get(index).cloned().flatten()
    }

    pub(super) fn open_place(self: &Rc<Self>, index: i32) {
        let Some(place) = self.place_at(index) else { return };
        // Without checking that it is there, since a drive may have to be
        // mounted first, for which the window must not wait.
        self.navigate(place.path, None);
        self.window.set_activity(format!("Opening {}…", place.name).into());
        self.window.invoke_focus_grid();
    }

    pub(super) fn toggle_group(self: &Rc<Self>, index: i32) {
        let list = self.window.global::<PlaceList>().get_places();
        let Some(row) = usize::try_from(index).ok().and_then(|i| slint::Model::row_data(&list, i))
        else {
            return;
        };
        let name = row.name.to_string();
        {
            let mut state = self.places.borrow_mut();
            if !state.collapsed.remove(&name) {
                state.collapsed.insert(name);
            }
        }
        self.sync_places();
        self.save_view_settings_soon();
    }

    /// Unpin a folder, or hide what isn't the user's to remove.
    pub(super) fn remove_place(self: &Rc<Self>, index: i32) {
        let Some(place) = self.place_at(index) else { return };
        if place.pinned {
            self.change_pins(move |places| places.unpin(&place.path));
        } else {
            self.places.borrow_mut().hidden.insert(place.path);
            self.sync_places();
            self.save_view_settings_soon();
        }
    }

    pub(super) fn show_hidden_places(self: &Rc<Self>) {
        self.places.borrow_mut().hidden.clear();
        self.sync_places();
        self.save_view_settings_soon();
    }

    /// Drop a pin in front of the row at `to`.
    pub(super) fn move_place(self: &Rc<Self>, index: i32, to: i32) {
        let Some(place) = self.place_at(index).filter(|p| p.pinned) else { return };
        let to = usize::try_from(to).unwrap_or(0);
        let rows = self.places.borrow();
        // Pins stay together, so what counts is the next one.
        let before = rows.rows.iter().skip(to).flatten().find(|p| p.pinned).map(|p| p.path.clone());
        drop(rows);
        if before.as_ref() != Some(&place.path) {
            self.change_pins(move |places| places.move_pin(&place.path, before.as_deref()));
        }
    }

    /// From the menu, which is about the selection.
    pub(super) fn pin_selected(self: &Rc<Self>) {
        let only_files = {
            let state = self.state.borrow();
            let rows = state.rows.borrow();
            let mut chosen = rows.iter().filter(|r| state.selection.contains(&r.path)).peekable();
            chosen.peek().is_some() && !chosen.any(|r| r.is_folder())
        };
        if only_files {
            self.fail("Only folders can be added to the sidebar".into());
        } else {
            self.pin_folders();
        }
    }

    /// Pin the selected folders, or else the open one.
    pub(super) fn pin_folders(self: &Rc<Self>) {
        if !self.window.get_can_pin() {
            return;
        }
        let mut folders: Vec<String> = {
            let state = self.state.borrow();
            let rows = state.rows.borrow();
            let chosen = rows.iter().filter(|r| state.selection.contains(&r.path));
            chosen.filter(|r| r.is_folder()).map(|r| r.path.clone()).collect()
        };
        if folders.is_empty() {
            folders.push(self.state.borrow().folder.clone());
        }
        let mut state = self.places.borrow_mut();
        // It may be one that was hidden.
        folders.iter().for_each(|f| {
            state.hidden.remove(f);
        });
        drop(state);
        self.sync_places();
        self.save_view_settings_soon();
        self.change_pins(move |places| folders.iter().try_for_each(|f| places.pin(f)));
    }

    fn change_pins(
        self: &Rc<Self>,
        change: impl FnOnce(&Places) -> Result<(), String> + Send + 'static,
    ) {
        let Some(source) = self.places.borrow().source.clone() else { return };
        let work = async move {
            let result = spawn_blocking(move || change(&source)).await?;
            result.map_err(anyhow::Error::msg)
        };
        // Without waiting for the change to be noticed.
        self.attempt(work, |this, ()| this.load_places());
    }

    pub(super) fn toggle_places(self: &Rc<Self>) {
        let open = !self.window.get_places_open();
        self.window.set_places_open(open);
        self.window.invoke_focus_grid();
        self.save_view_settings_soon();
    }

    pub(super) fn resize_places(self: &Rc<Self>, width: f32) {
        self.window.set_places_width(super::views::clamp(width.round(), &PLACES_WIDTHS));
        self.save_view_settings_soon();
    }
}
