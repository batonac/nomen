//! Copying and moving files: by the clipboard, by dragging, and by choosing a
//! folder.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use anyhow::Context;
use slint::platform::{PointerEventButton, WindowEvent};
use slint::winit_030::winit::event::{ElementState, MouseButton, WindowEvent as SystemEvent};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, LogicalPosition, SharedString, TimerMode};
use tokio::sync::mpsc;

use super::generated::Drag;
use super::rows::format_size;
use super::{Controller, Question};
use crate::engine::{Clash, Transfer, Transferred};
use crate::exchange::{Clip, DragEvent, Exchange};

/// How long to wait for the next one of several files that are dropped.
const DROP_DELAY: Duration = Duration::from_millis(60);

/// Files to be put into a folder.
#[derive(Clone)]
pub struct Request {
    pub paths: Vec<String>,
    pub folder: String,
    pub how: Transfer,
    /// Whether they are on the clipboard, and no longer once they are moved.
    pub cut: bool,
}

fn texts(paths: &[PathBuf]) -> Vec<String> {
    paths.iter().filter_map(|p| Some(p.to_str()?.to_owned())).collect()
}

fn items(count: usize) -> String {
    if count == 1 { "1 item".to_owned() } else { format!("{count} items") }
}

impl Controller {
    /// Connect to the clipboard and to what is dragged, once there is a window.
    pub(super) fn connect_system(self: &Rc<Self>) {
        let (sender, mut drags) = mpsc::unbounded_channel();
        let weak = Rc::downgrade(self);
        let task = slint::spawn_local(async move {
            while let Some(event) = drags.recv().await {
                let Some(this) = weak.upgrade() else { return };
                this.handle_drag(event);
            }
        });
        // Only fails when there is no event loop, and no drags either.
        let _ = task;

        let weak = Rc::downgrade(self);
        let mut sender = Some(sender);
        self.window.window().on_winit_window_event(move |window, event| {
            let Some(this) = weak.upgrade() else { return EventResult::Propagate };
            if let Some(sender) = sender.take() {
                *this.exchange.borrow_mut() = Exchange::connect(window, sender);
            }
            this.see(window, event);
            EventResult::Propagate
        });
    }

    /// Where the system has no part in dragging, its events are the ones of the
    /// pointer.
    fn see(self: &Rc<Self>, window: &slint::Window, event: &SystemEvent) {
        match event {
            SystemEvent::CursorMoved { position, .. } => {
                let position = position.to_logical::<f32>(f64::from(window.scale_factor()));
                let drag = self.window.global::<Drag>();
                drag.set_x(position.x);
                drag.set_y(position.y);
            }
            SystemEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } if self.is_dragging() => self.drop_own(),
            SystemEvent::ModifiersChanged(modifiers) => {
                let keys = modifiers.state();
                // Finder's key for copies is Option.
                let copy = keys.control_key() || (cfg!(target_os = "macos") && keys.alt_key());
                self.held.set((copy, keys.shift_key()));
            }
            // One for each file.
            SystemEvent::DroppedFile(path) => {
                self.dropped.borrow_mut().push(path.clone());
                let weak = Rc::downgrade(self);
                self.drop_timer.start(TimerMode::SingleShot, DROP_DELAY, move || {
                    let Some(this) = weak.upgrade() else { return };
                    let paths = this.dropped.take();
                    let folder = this.state.borrow().folder.clone();
                    this.start_transfer(texts(&paths), folder, Transfer::Copy);
                });
            }
            _ => {}
        }
    }

    // ─── Clipboard ──────────────────────────────────────────────────────────

    pub(super) fn copy_files(&self, cut: bool) {
        let paths: Vec<PathBuf> = self.selected().iter().map(PathBuf::from).collect();
        if paths.is_empty() {
            return;
        }
        let count = items(paths.len());
        match self.exchange.borrow().offer(Clip { paths, cut }) {
            Ok(()) if cut => self.window.set_activity(format!("{count} to be moved").into()),
            Ok(()) => self.window.set_activity(format!("{count} copied").into()),
            Err(e) => self.fail(e),
        }
    }

    pub(super) fn paste(self: &Rc<Self>) {
        let Some(folder) = self.folder_for_files() else { return };
        let read = self.exchange.borrow().read();
        self.attempt(tokio::task::spawn_blocking(read), move |this, clip| {
            let Some(clip) = clip else {
                this.window.set_activity("There are no files to paste".into());
                return;
            };
            let how = if clip.cut { Transfer::Move } else { Transfer::Copy };
            let paths = texts(&clip.paths);
            this.transfer(Request { paths, folder, how, cut: clip.cut }, Clash::Ask);
        });
    }

    pub(super) fn duplicate(self: &Rc<Self>) {
        // Each next to its original, which can be anywhere in search results.
        let mut folders: Vec<(String, Vec<String>)> = Vec::new();
        for path in self.selected() {
            let folder = crate::db::split_path(&path).0.to_owned();
            match folders.iter_mut().find(|(f, _)| *f == folder) {
                Some((_, paths)) => paths.push(path),
                None => folders.push((folder, vec![path])),
            }
        }
        for (folder, paths) in folders {
            self.start_transfer(paths, folder, Transfer::Copy);
        }
    }

    /// The open folder, unless search results are shown instead.
    fn folder_for_files(&self) -> Option<String> {
        let state = self.state.borrow();
        if state.searching {
            drop(state);
            self.fail("Open a folder first".to_owned());
            return None;
        }
        Some(state.folder.clone())
    }

    // ─── Dragging ───────────────────────────────────────────────────────────

    pub(super) fn is_dragging(&self) -> bool {
        self.window.global::<Drag>().get_active()
    }

    /// Drag the selection, which the file in `row` is a part of.
    pub(super) fn begin_drag(self: &Rc<Self>, row: i32) {
        let row = usize::try_from(row).ok().and_then(|row| self.path_at(row));
        let paths = self.selected();
        if self.window.get_editing() || !row.is_some_and(|row| paths.contains(&row)) {
            return;
        }
        let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        self.show_drag(&items(paths.len()));
        let by_system = self.exchange.borrow().drag(&paths);
        *self.dragged.borrow_mut() = paths;

        // The system keeps the release of the button to itself. Without it,
        // Slint would take the file to be pressed for good, and where it
        // doesn't, no other one would notice the pointer.
        let weak = Rc::downgrade(self);
        slint::Timer::single_shot(Duration::ZERO, move || {
            let Some(this) = weak.upgrade() else { return };
            let drag = this.window.global::<Drag>();
            let position = LogicalPosition::new(drag.get_x(), drag.get_y());
            let button = PointerEventButton::Left;
            this.tell_window(WindowEvent::PointerReleased { position, button });
            if by_system {
                this.tell_window(WindowEvent::PointerExited);
            }
        });
    }

    fn tell_window(&self, event: WindowEvent) {
        let _ = self.window.window().dispatch_event_with_result(event);
    }

    fn show_drag(&self, label: &str) {
        let drag = self.window.global::<Drag>();
        drag.set_label(label.into());
        drag.set_active(true);
    }

    pub(super) fn end_drag(&self) {
        let drag = self.window.global::<Drag>();
        drag.set_active(false);
        drag.set_label(SharedString::new());
        self.dragged.borrow_mut().clear();
    }

    fn handle_drag(self: &Rc<Self>, event: DragEvent) {
        match event {
            DragEvent::Over { x, y } => {
                let drag = self.window.global::<Drag>();
                drag.set_x(x);
                drag.set_y(y);
                if !self.is_dragging() {
                    let count = self.dragged.borrow().len();
                    self.show_drag(&if count == 0 { String::new() } else { items(count) });
                }
                // So that what is below it lights up.
                let position = LogicalPosition::new(x, y);
                self.tell_window(WindowEvent::PointerMoved { position });
            }
            DragEvent::Left => {
                // It can come back.
                self.window.global::<Drag>().set_active(false);
                self.tell_window(WindowEvent::PointerExited);
            }
            DragEvent::Dropped { paths, own, copy, shift } => {
                let how = match (copy, shift) {
                    (true, _) => Transfer::Copy,
                    (_, true) => Transfer::Move,
                    _ if own => Transfer::Usual,
                    _ => Transfer::Copy,
                };
                self.drop_files(paths, how);
            }
            DragEvent::Ended => self.end_drag(),
        }
    }

    /// Files from here were dropped, and the system has no part in it.
    pub(super) fn drop_own(self: &Rc<Self>) {
        let paths = self.dragged.borrow().clone();
        if !paths.is_empty() {
            let (copy, shift) = self.held.get();
            self.handle_drag(DragEvent::Dropped { paths, own: true, copy, shift });
        }
    }

    fn drop_files(self: &Rc<Self>, paths: Vec<PathBuf>, how: Transfer) {
        // What is below the pointer is noted with a small delay.
        let weak = Rc::downgrade(self);
        slint::Timer::single_shot(Duration::from_millis(20), move || {
            let Some(this) = weak.upgrade() else { return };
            let target = this.drop_target();
            this.end_drag();
            if let Some(folder) = target {
                // A folder that is let go above itself after a tiny move.
                let paths = texts(&paths).into_iter().filter(|p| *p != folder).collect();
                this.start_transfer(paths, folder, how);
            }
        });
    }

    /// The folder that the pointer is above.
    fn drop_target(&self) -> Option<String> {
        let drag = self.window.global::<Drag>();
        let path = drag.get_path();
        if !path.is_empty() {
            return Some(path.into());
        }
        let state = self.state.borrow();
        let row = usize::try_from(drag.get_row()).ok();
        let row = row.and_then(|row| state.rows.borrow().get(row).cloned());
        if let Some(row) = row.filter(crate::model::FileRow::is_folder) {
            return Some(row.path);
        }
        (self.window.get_over_files() && !state.searching).then(|| state.folder.clone())
    }

    // ─── All of them ────────────────────────────────────────────────────────

    pub(super) fn transfer_elsewhere(self: &Rc<Self>, how: Transfer) {
        let (paths, here) = (self.selected(), self.state.borrow().folder.clone());
        if paths.is_empty() {
            return;
        }
        let title = if how == Transfer::Copy { "Copy to" } else { "Move to" };
        let choose = async move {
            let dialog = rfd::AsyncFileDialog::new().set_title(title).set_directory(here);
            let Some(folder) = dialog.pick_folder().await else { return Ok(None) };
            let folder = folder.path().to_str().context("That folder's name is not valid text")?;
            Ok::<_, anyhow::Error>(Some(folder.to_owned()))
        };
        self.attempt(choose, move |this, folder| {
            if let Some(folder) = folder {
                this.start_transfer(paths, folder, how);
            }
        });
    }

    fn start_transfer(self: &Rc<Self>, paths: Vec<String>, folder: String, how: Transfer) {
        if !paths.is_empty() {
            self.transfer(Request { paths, folder, how, cut: false }, Clash::Ask);
        }
    }

    pub(super) fn transfer(self: &Rc<Self>, request: Request, clash: Clash) {
        self.copies.set(self.copies.get() + 1);
        let (engine, wanted) = (self.engine.clone(), request.clone());
        // On its own, so that even a crash is reported back here. Meanwhile
        // the window goes on as usual, as this can take long.
        let task = tokio::spawn(async move {
            let Request { paths, folder, how, .. } = wanted;
            engine.transfer(&paths, &folder, how, clash).await
        });
        let work = async move { task.await.unwrap_or_else(|e| Err(e.into())) };
        self.spawn(work, move |this, result| {
            this.edits.set(this.edits.get() + 1);
            this.copies.set(this.copies.get() - 1);
            if this.copies.get() == 0 {
                this.window.set_copying(false);
                this.window.set_activity(SharedString::new());
            }
            match result {
                Ok(done) if !done.clashes.is_empty() => {
                    this.ask(Question::Replace(request, done.clashes.len()));
                }
                Ok(done) => this.show_result(&request, &done),
                Err(e) => this.fail(format!("{e:#}")),
            }
            this.refresh_soon();
            this.inspect_soon();
        });
    }

    fn show_result(self: &Rc<Self>, request: &Request, done: &Transferred) {
        let count = done.paths.len();
        if request.cut && done.error.is_none() {
            let moved: Vec<PathBuf> = request.paths.iter().map(PathBuf::from).collect();
            self.exchange.borrow().clear(&moved);
        }
        if count > 0 {
            let name = crate::db::split_path(&request.folder).1;
            let name = if name.is_empty() { "/" } else { name };
            self.window.set_activity(format!("{} now in {name}", items(count)).into());
            let state = self.state.borrow();
            if !state.searching && Path::new(&state.folder) == Path::new(&request.folder) {
                drop(state);
                *self.arriving.borrow_mut() = done.paths.iter().cloned().collect();
            }
        }
        if let Some(error) = &done.error {
            self.fail(error.clone());
        } else if done.fields_lost {
            self.fail(
                "Copied, but that drive has no room for the fields that are kept in extended \
                 attributes"
                    .to_owned(),
            );
        }
    }

    pub(super) fn show_progress(&self, bytes: u64) {
        if self.copies.get() > 0 && bytes > 0 {
            self.window.set_copying(true);
            let copied = format_size(i64::try_from(bytes).unwrap_or(i64::MAX));
            self.window.set_activity(format!("Copying: {copied}").into());
        }
    }
}
