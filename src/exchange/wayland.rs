//! Clipboard and dragging on Wayland, as its core protocol has them.
//!
//! The compositor wants proof that the user asked for it: the number of the
//! key press or click that it was for. Hence this listens to the keyboard and
//! the pointer as well, on the same connection as the window but in a queue
//! and a thread of its own.

use std::collections::HashMap;
use std::ffi::c_void;
use std::io::{Read as _, Write as _};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{
    Connection as Client, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};

use super::{Clip, DragEvent, Read, URI_LIST, decode, encode};

/// How long a program may take to hand over a list of files.
const PATIENCE: Duration = Duration::from_secs(5);
const MAX_BYTES: u64 = 16 * 1024 * 1024;

pub struct Connection {
    client: Client,
    queue: QueueHandle<State>,
    shared: Arc<Mutex<Shared>>,
    surface: WlSurface,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct Shared {
    manager: Option<WlDataDeviceManager>,
    seat: Option<WlSeat>,
    device: Option<WlDataDevice>,
    keyboard: Option<WlKeyboard>,
    pointer: Option<WlPointer>,
    /// Numbers of the last key press or click, and of the last click.
    input: u32,
    click: u32,
    control: bool,
    shift: bool,

    offers: HashMap<ObjectId, Offer>,
    selection: Option<WlDataOffer>,
    /// What we have put on the clipboard, while it is still there.
    own: Option<(WlDataSource, Clip)>,
    /// What is above the window.
    over: Option<(WlDataOffer, u32)>,
    dragged: Option<(WlDataSource, Vec<PathBuf>)>,
}

#[derive(Clone, Default)]
struct Offer {
    formats: Vec<String>,
    action: Option<DndAction>,
}

struct State {
    shared: Arc<Mutex<Shared>>,
    drags: UnboundedSender<DragEvent>,
    client: Client,
}

/// The contents of a source in all formats.
struct Contents(Vec<(&'static str, Arc<[u8]>)>);

impl Connection {
    /// # Safety
    /// Both have to belong together, the display has to outlive the result, and
    /// the surface has to be there whenever a drag starts.
    pub unsafe fn new(
        display: NonNull<c_void>,
        surface: NonNull<c_void>,
        drags: UnboundedSender<DragEvent>,
    ) -> Option<Self> {
        // SAFETY: promised by the caller.
        let backend = unsafe { Backend::from_foreign_display(display.as_ptr().cast()) };
        let client = Client::from_backend(backend);
        // SAFETY: promised by the caller.
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.as_ptr().cast()) };
        let surface = WlSurface::from_id(&client, id.ok()?).ok()?;

        let shared = Arc::<Mutex<Shared>>::default();
        let mut events = client.new_event_queue::<State>();
        let queue = events.handle();
        client.display().get_registry(&queue, ());
        let mut state = State { shared: Arc::clone(&shared), drags, client: client.clone() };
        // First for the list of what there is, then for the seat.
        events.roundtrip(&mut state).ok()?;
        events.roundtrip(&mut state).ok()?;
        shared.lock().unwrap().device.as_ref()?;

        let stop = Arc::<AtomicBool>::default();
        let stopped = Arc::clone(&stop);
        let thread = std::thread::Builder::new().name("clipboard".into()).spawn(move || {
            while !stopped.load(Ordering::Relaxed) && events.blocking_dispatch(&mut state).is_ok() {
            }
        });
        Some(Self { client, queue, shared, surface, stop, thread: Some(thread.ok()?) })
    }

    fn source(&self, manager: &WlDataDeviceManager, clip: &Clip) -> WlDataSource {
        let contents = encode(clip).into_iter().map(|(f, bytes)| (f, bytes.into())).collect();
        let contents = Contents(contents);
        let formats: Vec<_> = contents.0.iter().map(|(format, _)| *format).collect();
        let source = manager.create_data_source(&self.queue, contents);
        for format in formats {
            source.offer(format.to_owned());
        }
        source
    }

    pub fn offer(&self, clip: &Clip) -> Result<(), String> {
        let mut shared = self.shared.lock().unwrap();
        let (Some(manager), Some(device)) = (&shared.manager, &shared.device) else {
            return Err("There is no clipboard".to_owned());
        };
        let source = self.source(manager, clip);
        device.set_selection(Some(&source), shared.input);
        // The old one is told that it is no longer needed, and then goes.
        shared.own = Some((source, clip.clone()));
        drop(shared);
        self.client.flush().map_err(|e| format!("Cannot copy to the clipboard: {e}"))
    }

    pub fn clear(&self) {
        let mut shared = self.shared.lock().unwrap();
        if let Some((source, _)) = shared.own.take() {
            if let Some(device) = &shared.device {
                device.set_selection(None, shared.input);
            }
            source.destroy();
        }
        drop(shared);
        let _ = self.client.flush();
    }

    pub fn read(&self) -> Read {
        let shared = self.shared.lock().unwrap();
        if let Some((_, clip)) = &shared.own {
            let clip = clip.clone();
            return Box::new(|| Some(clip));
        }
        let offer = shared.selection.clone();
        let formats = offer.as_ref().and_then(|o| shared.offers.get(&o.id())).cloned();
        let client = self.client.clone();
        Box::new(move || {
            decode(&formats?.formats, |format| receive(&client, offer.as_ref()?, format))
        })
    }

    /// Returns `false` if there is no click to start from.
    pub fn drag(&self, paths: &[PathBuf]) -> bool {
        let mut shared = self.shared.lock().unwrap();
        let (Some(manager), Some(device)) = (&shared.manager, &shared.device) else {
            return false;
        };
        if shared.click == 0 || manager.version() < 3 {
            return false;
        }
        let source = self.source(manager, &Clip { paths: paths.to_vec(), cut: false });
        source.set_actions(DndAction::Copy | DndAction::Move);
        device.start_drag(Some(&source), &self.surface, None, shared.click);
        shared.dragged = Some((source, paths.to_vec()));
        drop(shared);
        self.client.flush().is_ok()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // The answer wakes the thread.
        self.client.display().sync(&self.queue, ());
        let _ = self.client.flush();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Ask another program for its data. Must not be called from our thread, which
/// has to go on meanwhile.
fn receive(client: &Client, offer: &WlDataOffer, format: &str) -> Option<Vec<u8>> {
    let (reader, writer) = std::io::pipe().ok()?;
    offer.receive(format.to_owned(), writer.as_fd());
    client.flush().ok()?;
    // Or the end would never come.
    drop(writer);
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut data = Vec::new();
        if reader.take(MAX_BYTES).read_to_end(&mut data).is_ok() {
            let _ = sender.send(data);
        }
    });
    receiver.recv_timeout(PATIENCE).ok()
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Client,
        queue: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global { name, interface, version } = event else { return };
        let mut shared = state.shared.lock().unwrap();
        if interface == WlDataDeviceManager::interface().name && shared.manager.is_none() {
            shared.manager = Some(registry.bind(name, version.min(3), queue, ()));
        } else if interface == WlSeat::interface().name && shared.seat.is_none() {
            shared.seat = Some(registry.bind(name, version.min(5), queue, ()));
        }
        if shared.device.is_none()
            && let (Some(manager), Some(seat)) = (&shared.manager, &shared.seat)
        {
            shared.device = Some(manager.get_data_device(seat, queue, ()));
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Client,
        queue: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities { capabilities: WEnum::Value(has) } = event else {
            return;
        };
        let mut shared = state.shared.lock().unwrap();
        // They come and go along with the devices.
        if !has.contains(wl_seat::Capability::Keyboard) {
            if let Some(keyboard) = shared.keyboard.take().filter(|k| k.version() >= 3) {
                keyboard.release();
            }
        } else if shared.keyboard.is_none() {
            shared.keyboard = Some(seat.get_keyboard(queue, ()));
        }
        if !has.contains(wl_seat::Capability::Pointer) {
            if let Some(pointer) = shared.pointer.take().filter(|p| p.version() >= 3) {
                pointer.release();
            }
        } else if shared.pointer.is_none() {
            shared.pointer = Some(seat.get_pointer(queue, ()));
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _: &Client,
        _: &QueueHandle<Self>,
    ) {
        let mut shared = state.shared.lock().unwrap();
        match event {
            wl_keyboard::Event::Key { serial, .. } => shared.input = serial,
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                // The same in every layout.
                shared.shift = mods_depressed & 1 != 0;
                shared.control = mods_depressed & 4 != 0;
            }
            _ => {}
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        (): &(),
        _: &Client,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Button { serial, state: pressed, .. } = event {
            let mut shared = state.shared.lock().unwrap();
            shared.input = serial;
            let pressed = pressed == WEnum::Value(wl_pointer::ButtonState::Pressed);
            shared.click = if pressed { serial } else { 0 };
        }
    }
}

impl Dispatch<WlDataSource, Contents> for State {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        contents: &Contents,
        _: &Client,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                let Some((_, bytes)) = contents.0.iter().find(|(f, _)| *f == mime_type) else {
                    return;
                };
                let bytes = Arc::clone(bytes);
                // The other program may be slow to read.
                std::thread::spawn(move || std::fs::File::from(fd).write_all(&bytes));
            }
            wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished => {
                let mut shared = state.shared.lock().unwrap();
                if shared.own.as_ref().is_some_and(|(own, _)| own == source) {
                    shared.own = None;
                }
                if shared.dragged.as_ref().is_some_and(|(dragged, _)| dragged == source) {
                    shared.dragged = None;
                    let _ = state.drags.send(DragEvent::Ended);
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataOffer, ()> for State {
    fn event(
        state: &mut Self,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        (): &(),
        _: &Client,
        _: &QueueHandle<Self>,
    ) {
        let mut shared = state.shared.lock().unwrap();
        let entry = shared.offers.entry(offer.id()).or_default();
        match event {
            wl_data_offer::Event::Offer { mime_type } => entry.formats.push(mime_type),
            wl_data_offer::Event::Action { dnd_action: WEnum::Value(action) } => {
                entry.action = Some(action);
            }
            _ => {}
        }
    }
}

impl Shared {
    fn forget(&mut self, offer: &WlDataOffer) {
        self.offers.remove(&offer.id());
        offer.destroy();
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        (): &(),
        _: &Client,
        _: &QueueHandle<Self>,
    ) {
        let mut shared = state.shared.lock().unwrap();
        #[allow(clippy::cast_possible_truncation, reason = "no window is that large")]
        let over = |x: f64, y: f64| DragEvent::Over { x: x as f32, y: y as f32 };
        match event {
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = shared.selection.take() {
                    shared.forget(&old);
                }
                shared.selection = id;
            }
            wl_data_device::Event::Enter { serial, x, y, id: Some(offer), .. } => {
                let known = shared.offers.get(&offer.id()).cloned().unwrap_or_default();
                let has_files = known.formats.iter().any(|f| f == URI_LIST);
                offer.accept(serial, has_files.then(|| URI_LIST.to_owned()));
                if !has_files {
                    return;
                }
                if offer.version() >= 3 {
                    // For files of others the safe choice comes first.
                    let first =
                        if shared.dragged.is_some() { DndAction::Move } else { DndAction::Copy };
                    offer.set_actions(DndAction::Copy | DndAction::Move, first);
                }
                shared.over = Some((offer, serial));
                let _ = state.drags.send(over(x, y));
            }
            wl_data_device::Event::Motion { x, y, .. } if shared.over.is_some() => {
                let _ = state.drags.send(over(x, y));
            }
            wl_data_device::Event::Leave => {
                if let Some((offer, _)) = shared.over.take() {
                    shared.forget(&offer);
                    let _ = state.drags.send(DragEvent::Left);
                }
            }
            wl_data_device::Event::Drop => {
                let Some((offer, _)) = shared.over.take() else { return };
                let known = shared.offers.remove(&offer.id()).unwrap_or_default();
                let action = known.action.unwrap_or(DndAction::empty());
                let (control, shift) = (shared.control, shared.shift);
                let finish = move |client: &Client, offer: &WlDataOffer| {
                    if offer.version() >= 3 && !action.is_empty() {
                        offer.finish();
                    }
                    offer.destroy();
                    let _ = client.flush();
                };
                if let Some((_, paths)) = &shared.dragged {
                    let copy = control || action == DndAction::Copy;
                    let paths = paths.clone();
                    let _ = state.drags.send(DragEvent::Dropped { paths, own: true, copy, shift });
                    finish(&state.client, &offer);
                    return;
                }
                let (client, drags) = (state.client.clone(), state.drags.clone());
                std::thread::spawn(move || {
                    let clip = decode(&[URI_LIST.to_owned()], |f| receive(&client, &offer, f));
                    finish(&client, &offer);
                    let copy = action != DndAction::Move;
                    let _ = drags.send(match clip {
                        Some(Clip { paths, .. }) => {
                            DragEvent::Dropped { paths, own: false, copy, shift: !copy }
                        }
                        None => DragEvent::Left,
                    });
                });
            }
            _ => {}
        }
    }

    event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

delegate_noop!(State: ignore WlDataDeviceManager);
delegate_noop!(State: ignore wayland_client::protocol::wl_callback::WlCallback);
