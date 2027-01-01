//! The thumbnails that are on screen or were recently. They are made in the
//! background once a view asks for them, the latest request first, because
//! what was scrolled past no longer matters.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use crate::engine::Engine;
use crate::model::*;
use crate::preview::{Picture, Size};

/// At 256 KB each this stays within 128 MB.
const MAX_KEPT: usize = 512;
const MAX_WAITING: usize = 400;

pub struct Thumbnails {
    engine: Engine,
    store: RefCell<Store>,
    at_once: usize,
    /// Told the path of each file whose thumbnail has arrived.
    on_ready: Box<dyn Fn(&str)>,
}

#[derive(Default)]
struct Store {
    entries: HashMap<String, Entry>,
    /// The next one to make is the last.
    waiting: Vec<(String, FileKind)>,
    running: usize,
    clock: u64,
}

struct Entry {
    /// Of the file, when the thumbnail was asked for.
    mtime: i64,
    used: u64,
    /// `None` while there is none, which may be for good.
    image: Option<Image>,
}

impl Thumbnails {
    pub fn new(engine: Engine, on_ready: impl Fn(&str) + 'static) -> Rc<Self> {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        Rc::new(Self {
            engine,
            store: RefCell::default(),
            at_once: (cores / 2).clamp(1, 4),
            on_ready: Box::new(on_ready),
        })
    }

    /// The thumbnail of a file if it is there already; otherwise it follows.
    pub fn get(self: &Rc<Self>, path: &str, kind: FileKind, mtime: i64) -> Option<Image> {
        if kind == FileKind::Folder {
            return None;
        }
        let image = {
            let mut store = self.store.borrow_mut();
            store.clock += 1;
            let clock = store.clock;
            if let Some(entry) = store.entries.get_mut(path) {
                entry.used = clock;
                if entry.mtime == mtime {
                    return entry.image.clone();
                }
                // The old one will do until the new one is there.
                entry.mtime = mtime;
            } else {
                let entry = Entry { mtime, used: clock, image: None };
                store.entries.insert(path.to_owned(), entry);
            }
            store.waiting.push((path.to_owned(), kind));
            if store.waiting.len() > MAX_WAITING {
                // Forgotten, to be asked for again when it is back in view.
                let (dropped, _) = store.waiting.remove(0);
                store.entries.remove(&dropped);
            }
            store.entries.get(path).and_then(|e| e.image.clone())
        };
        self.work();
        image
    }

    fn work(self: &Rc<Self>) {
        loop {
            let (path, kind) = {
                let mut store = self.store.borrow_mut();
                if store.running >= self.at_once {
                    return;
                }
                let Some(next) = store.waiting.pop() else { return };
                store.running += 1;
                next
            };
            let engine = self.engine.clone();
            let task = tokio::spawn(async move {
                let picture = engine.picture(&path, kind, Size::Thumbnail).await;
                (path, picture)
            });
            let this: Weak<Self> = Rc::downgrade(self);
            let _ = slint::spawn_local(async move {
                let result = task.await;
                let Some(this) = this.upgrade() else { return };
                this.store.borrow_mut().running -= 1;
                if let Ok((path, Some(picture))) = result {
                    this.keep(&path, &picture);
                    (this.on_ready)(&path);
                }
                this.work();
            });
        }
    }

    fn keep(&self, path: &str, picture: &Picture) {
        let mut store = self.store.borrow_mut();
        if let Some(entry) = store.entries.get_mut(path) {
            entry.image = Some(to_image(picture));
        }
        if store.entries.len() > MAX_KEPT {
            let mut used: Vec<u64> = store.entries.values().map(|e| e.used).collect();
            used.sort_unstable();
            let oldest = used[used.len() - MAX_KEPT * 3 / 4];
            let Store { entries, waiting, .. } = &mut *store;
            entries.retain(|_, e| e.used >= oldest);
            waiting.retain(|(path, _)| entries.contains_key(path));
        }
    }
}

pub fn to_image(picture: &Picture) -> Image {
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &picture.pixels,
        picture.width,
        picture.height,
    ))
}
