use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::{
    Disableable as _, Icon, IconName, Selectable as _, Sizable, StyledExt, TitleBar,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use image::{ImageBuffer, Rgba};
use smallvec::SmallVec;

use rv_core::{
    CAD_KEYSYMS, ConnectRequest, Keyboard, ScaleMode, XK_ALT_L, XK_CONTROL_L, ime_should_take_key,
    keystrokes_for_text,
};
use rv_session::{SessionEvent, SessionHandle};

use crate::actions::*;
use crate::app::AddressBookApp;
use crate::theme;

pub struct SessionOptions {
    pub scale: ScaleMode,
    pub pin_toolbar: bool,
    pub menu_key: String,
    pub hide_shots: bool,
    pub thumb_path: Option<PathBuf>,
}

/// Delay between pushing local clipboard text to the remote and injecting the
/// paste shortcut so macOS `pboard` / Extended Clipboard commits first.
const PASTE_AFTER_CLIPBOARD_SYNC: Duration = Duration::from_millis(100);

/// Pixels of scroll per RFB wheel click. One notch of a mouse wheel is one
/// line, which GPUI reports as this many pixels; trackpads accumulate.
const WHEEL_STEP: f32 = 20.0;

const BTN_LEFT: u8 = 1;
const BTN_MIDDLE: u8 = 2;
const BTN_RIGHT: u8 = 4;
const BTN_WHEEL_UP: u8 = 8;
const BTN_WHEEL_DOWN: u8 = 16;
const BTN_WHEEL_LEFT: u8 = 32;
const BTN_WHEEL_RIGHT: u8 = 64;

pub(crate) enum OpenResult {
    Started,
    AlreadyOpen,
    AlreadyConnecting,
    Reconnecting,
}

impl OpenResult {
    pub(crate) fn status(&self, title: &str) -> String {
        match self {
            Self::Started => format!("Connecting to {title}…"),
            Self::AlreadyOpen => format!("{title} is already open"),
            Self::AlreadyConnecting => format!("Already connecting to {title}…"),
            Self::Reconnecting => format!("Reconnecting to {title}…"),
        }
    }
}

/// Bring forward a live session that is already open or opening for this host
/// and port.
///
/// Returns `None` when there is no live window, including an ended session
/// window so the caller reloads the latest credentials and settings before
/// reconnecting it through [`open`].
pub(crate) fn activate_existing(host: &str, port: u16, cx: &mut App) -> Option<OpenResult> {
    let key = SessionKey::new(host, port);
    let slot = SESSIONS.with(|slots| slots.borrow().get(&key).cloned())?;
    let Some(window) = slot.window else {
        return Some(OpenResult::AlreadyConnecting);
    };
    if slot
        .view
        .as_ref()
        .and_then(WeakEntity::upgrade)
        .is_some_and(|view| view.read(cx).phase == Phase::Ended)
    {
        return None;
    }
    match window.update(cx, |_, window, _| window.activate_window()) {
        Ok(()) => Some(OpenResult::AlreadyOpen),
        Err(_) => {
            release(&key, slot.id);
            None
        }
    }
}

pub fn open(
    req: ConnectRequest,
    title: String,
    session: SessionOptions,
    book: Entity<AddressBookApp>,
    cx: &mut App,
) -> OpenResult {
    let key = SessionKey::new(&req.host, req.port);
    if let Some(slot) = SESSIONS.with(|slots| slots.borrow().get(&key).cloned()) {
        let Some(window) = slot.window else {
            return OpenResult::AlreadyConnecting;
        };
        if window
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            if let Some(view) = slot.view.as_ref().and_then(WeakEntity::upgrade)
                && view.read(cx).phase == Phase::Ended
            {
                view.update(cx, |view, cx| view.reconnect_with(req, title, session, cx));
                return OpenResult::Reconnecting;
            }
            return OpenResult::AlreadyOpen;
        }
        // The window is already gone; clear the stale record before reserving
        // a new slot.
        release(&key, slot.id);
    }

    let slot_id = reserve_slot(&key);
    // Open after the current window update finishes. Nesting `open_window`
    // inside another window's constructor tears the session window down.
    cx.spawn(async move |cx| {
        let mut window_options = TitleBar::window_options();
        window_options.window_bounds = Some(WindowBounds::Windowed(Bounds {
            origin: point(px(72.), px(64.)),
            size: size(px(1280.), px(800.)),
        }));
        window_options.window_min_size = Some(size(px(640.), px(400.)));
        window_options.titlebar = Some(TitlebarOptions {
            title: Some(title.clone().into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(9.), px(9.))),
        });
        // `open_window` returns a task. Dropping it before it runs cancels the
        // request, so the address book stays on "Connecting to…" forever.
        let opened = cx
            .open_window(window_options, move |window, cx| {
                let view = cx.new(|cx| SessionView::new(req, title, session, slot_id, window, cx));
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            })
            .await;
        match opened {
            Ok(handle) => publish(&key, slot_id, handle.into()),
            Err(error) => {
                release(&key, slot_id);
                tracing::error!("failed to open session window: {error:#}");
                book.update(cx, |app, cx| {
                    app.set_status(format!("Failed to open the session window: {error:#}"), cx);
                });
            }
        }
    })
    .detach();
    OpenResult::Started
}

/// One remote machine: a canonical host plus the RFB port.
///
/// Loopback spellings are the same machine. Other names are not resolved to
/// IP addresses: that lookup can block the UI thread, and a name is not
/// always the address the user typed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SessionKey {
    host: String,
    port: u16,
}

impl SessionKey {
    fn new(host: &str, port: u16) -> Self {
        Self {
            host: canonical_host(host),
            port,
        }
    }
}

fn canonical_host(host: &str) -> String {
    let host = host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    match host.as_str() {
        "localhost" | "127.0.0.1" | "::1" | "0:0:0:0:0:0:0:1" => "127.0.0.1".to_string(),
        other => other.to_string(),
    }
}

#[derive(Clone)]
struct Slot {
    id: u64,
    /// `None` until the window exists. A second click during that gap must
    /// not start another connection to the same machine.
    window: Option<AnyWindowHandle>,
    /// Weak so closing the OS window drops `SessionView` (and releases the
    /// slot, disconnects the RFB worker, and stops the 16 ms pump timer).
    view: Option<WeakEntity<SessionView>>,
}

thread_local! {
    static SESSIONS: RefCell<HashMap<SessionKey, Slot>> = RefCell::new(HashMap::new());
    static NEXT_SLOT: Cell<u64> = const { Cell::new(1) };
}

fn next_slot() -> u64 {
    NEXT_SLOT.with(|next| {
        let id = next.get();
        next.set(id.wrapping_add(1).max(1));
        id
    })
}

fn reserve_slot(key: &SessionKey) -> u64 {
    let id = next_slot();
    SESSIONS.with(|slots| {
        slots.borrow_mut().insert(
            key.clone(),
            Slot {
                id,
                window: None,
                view: None,
            },
        );
    });
    id
}

fn publish(key: &SessionKey, id: u64, window: AnyWindowHandle) {
    SESSIONS.with(|slots| {
        if let Some(slot) = slots.borrow_mut().get_mut(key)
            && slot.id == id
        {
            slot.window = Some(window);
        }
    });
}

fn attach_view(key: &SessionKey, id: u64, view: WeakEntity<SessionView>) {
    SESSIONS.with(|slots| {
        if let Some(slot) = slots.borrow_mut().get_mut(key)
            && slot.id == id
        {
            slot.view = Some(view);
        }
    });
}

fn release(key: &SessionKey, id: u64) {
    SESSIONS.with(|slots| {
        let mut slots = slots.borrow_mut();
        if slots.get(key).is_some_and(|slot| slot.id == id) {
            slots.remove(key);
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Connecting,
    Connected,
    /// The session is over; `error` says whether it failed.
    Ended,
}

pub struct SessionView {
    req: ConnectRequest,
    session_key: SessionKey,
    /// `0` is an untracked view (offscreen tests). A real window removes only
    /// its own slot, so a closed view cannot clear a newer session.
    slot_id: u64,
    handle: SessionHandle,
    title: SharedString,
    status: SharedString,
    phase: Phase,
    scale: ScaleMode,
    pin_toolbar: bool,
    toolbar_open: bool,
    menu_key: String,
    hide_shots: bool,
    thumb_path: Option<PathBuf>,
    /// Remote server identified itself as macOS Screen Sharing (`RFB 003.889`),
    /// so Copy/Paste shortcuts use Cmd (`XK_SUPER_L`) instead of Ctrl.
    remote_apple: bool,
    show_menu: bool,
    info_open: bool,
    buttons: u8,
    wheel_accum: Point<f32>,
    last_generation: u64,
    render_image: Option<Arc<RenderImage>>,
    fb_w: u16,
    fb_h: u16,
    error: Option<SharedString>,
    /// Where the remote picture was last painted, in window pixels. Filled
    /// in by a probe element so pointer mapping never guesses chrome sizes.
    image_box: Rc<Cell<Bounds<Pixels>>>,
    keys: Keyboard,
    /// Marked text the input method has not committed. Absent means the next
    /// key is not part of a composition.
    ime_marked: Option<String>,
    focus: FocusHandle,
    canvas_hovered: bool,
    pointer_in_window: bool,
    local_cursor: local_cursor::LocalCursor,
    _cursor_subscriptions: Vec<Subscription>,
}

impl SessionView {
    fn new(
        req: ConnectRequest,
        title: String,
        options: SessionOptions,
        slot_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let handle = SessionHandle::spawn(req.clone());
        Self::with_handle(req, title, options, handle, slot_id, window, cx)
    }

    fn with_handle(
        req: ConnectRequest,
        title: String,
        options: SessionOptions,
        handle: SessionHandle,
        slot_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let cursor_subscriptions = vec![
            cx.observe_window_activation(window, Self::update_local_cursor),
            cx.on_focus(&focus, window, Self::update_local_cursor),
            cx.on_blur(&focus, window, Self::update_local_cursor),
        ];
        let SessionOptions {
            scale,
            pin_toolbar,
            menu_key,
            hide_shots,
            thumb_path,
        } = options;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                if this.update(cx, |this, cx| this.pump(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        let session_key = SessionKey::new(&req.host, req.port);
        if slot_id != 0 {
            attach_view(&session_key, slot_id, cx.entity().downgrade());
        }
        Self {
            req,
            session_key,
            slot_id,
            handle,
            title: title.into(),
            status: "Connecting…".into(),
            phase: Phase::Connecting,
            scale,
            pin_toolbar,
            toolbar_open: pin_toolbar,
            menu_key,
            hide_shots,
            thumb_path,
            remote_apple: false,
            show_menu: false,
            info_open: false,
            buttons: 0,
            wheel_accum: point(0.0, 0.0),
            last_generation: 0,
            render_image: None,
            fb_w: 0,
            fb_h: 0,
            error: None,
            image_box: Rc::new(Cell::new(Bounds::default())),
            keys: Keyboard::new(),
            ime_marked: None,
            focus,
            canvas_hovered: false,
            pointer_in_window: true,
            local_cursor: local_cursor::LocalCursor::default(),
            _cursor_subscriptions: cursor_subscriptions,
        }
    }

    fn update_local_cursor(&mut self, window: &mut Window, _: &mut Context<Self>) {
        // A composition cannot survive losing the element or the window.
        if !self.focus.is_focused(window) || !window.is_window_active() {
            self.ime_marked = None;
        }
        // The server paints its pointer into the framebuffer. Only hide ours
        // over the live picture; letterboxing and local controls keep a cursor.
        let hidden = self.phase == Phase::Connected
            && self.render_image.is_some()
            && !self.view_only()
            && !self.show_menu
            && self.canvas_hovered
            && self.pointer_in_window
            && window.is_window_active()
            && self.focus.is_focused(window)
            && self.map_pointer(window.mouse_position()).is_some();
        self.local_cursor.set_hidden(hidden);
    }

    fn view_only(&self) -> bool {
        self.req.view_only
    }

    fn host(&self) -> String {
        format!("{}:{}", self.req.host, self.req.port)
    }

    fn pump(&mut self, cx: &mut Context<Self>) {
        // Rebuild the GPU image at most once per tick: each rebuild copies the
        // whole framebuffer on the UI thread, and this thread also delivers key
        // events. Stalling it delays key-ups, which the remote turns into
        // auto-repeat.
        let mut frame = None;
        let mut changed = false;
        for ev in self.handle.drain() {
            changed = true;
            match ev {
                SessionEvent::Status(s) => self.status = s.into(),
                SessionEvent::RemoteApple => self.remote_apple = true,
                SessionEvent::Connected { width, height } => {
                    self.fb_w = width;
                    self.fb_h = height;
                    self.phase = Phase::Connected;
                    self.status = format!("{width}×{height}").into();
                    self.error = None;
                }
                SessionEvent::FrameReady { generation } => frame = Some(generation),
                SessionEvent::Clipboard(text) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.status = "Clipboard received".into();
                }
                SessionEvent::Bell => self.status = "Bell".into(),
                SessionEvent::Error(e) => {
                    self.error = Some(e.clone().into());
                    self.status = e.into();
                }
                SessionEvent::Disconnected => {
                    self.ime_marked = None;
                    self.local_cursor.set_hidden(false);
                    if self.error.is_none() {
                        self.status = "Disconnected".into();
                    }
                    self.phase = Phase::Ended;
                    self.buttons = 0;
                    self.save_thumb();
                }
            }
        }
        if let Some(generation) = frame
            && generation != self.last_generation
        {
            self.last_generation = generation;
            self.rebuild_image(cx);
        }
        if changed {
            cx.notify();
        }
    }

    fn rebuild_image(&mut self, cx: &mut App) {
        let snapshot = {
            let Ok(fb) = self.handle.framebuffer.lock() else {
                return;
            };
            self.fb_w = fb.width;
            self.fb_h = fb.height;
            if fb.width == 0 || fb.height == 0 {
                return;
            }
            // The compositor already stores BGRA, which is what RenderImage
            // uploads, so this is a plain copy.
            (fb.width, fb.height, fb.pixels.clone())
        };
        let (width, height, pixels) = snapshot;
        let Some(buf) = ImageBuffer::<Rgba<u8>, _>::from_raw(width as u32, height as u32, pixels)
        else {
            return;
        };
        let image = Arc::new(RenderImage::new(SmallVec::from_elem(
            image::Frame::new(buf),
            1,
        )));
        if let Some(old) = self.render_image.replace(image) {
            cx.drop_image(old, None);
        }
    }

    fn save_thumb(&self) {
        if self.hide_shots {
            return;
        }
        let Some(path) = &self.thumb_path else {
            return;
        };
        if let Ok(fb) = self.handle.framebuffer.lock()
            && let Some(png) = fb.thumbnail_png(320)
        {
            let _ = std::fs::write(path, png);
        }
    }

    fn map_pointer(&self, position: Point<Pixels>) -> Option<(u16, u16)> {
        let bounds = self.image_box.get();
        let box_w = f32::from(bounds.size.width);
        let box_h = f32::from(bounds.size.height);
        let local_x = f32::from(position.x - bounds.origin.x);
        let local_y = f32::from(position.y - bounds.origin.y);
        map_to_fb(
            local_x, local_y, box_w, box_h, self.fb_w, self.fb_h, self.scale,
        )
    }

    fn send_pointer(&mut self, x: u16, y: u16) {
        if self.view_only() || self.phase != Phase::Connected {
            return;
        }
        self.handle.pointer(x, y, self.buttons);
    }

    fn pointer_at(&mut self, position: Point<Pixels>) {
        if let Some((x, y)) = self.map_pointer(position) {
            self.send_pointer(x, y);
        }
    }

    fn button(&mut self, bit: u8, down: bool, position: Point<Pixels>) {
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        self.pointer_at(position);
    }

    fn wheel(&mut self, ev: &ScrollEvent) {
        let delta = ev.delta.pixel_delta(px(WHEEL_STEP));
        self.wheel_accum.x += f32::from(delta.x);
        self.wheel_accum.y += f32::from(delta.y);
        let Some((x, y)) = self.map_pointer(ev.position) else {
            self.wheel_accum = point(0.0, 0.0);
            return;
        };
        let mut clicks: Vec<u8> = Vec::new();
        while self.wheel_accum.y <= -WHEEL_STEP {
            self.wheel_accum.y += WHEEL_STEP;
            clicks.push(BTN_WHEEL_DOWN);
        }
        while self.wheel_accum.y >= WHEEL_STEP {
            self.wheel_accum.y -= WHEEL_STEP;
            clicks.push(BTN_WHEEL_UP);
        }
        while self.wheel_accum.x <= -WHEEL_STEP {
            self.wheel_accum.x += WHEEL_STEP;
            clicks.push(BTN_WHEEL_RIGHT);
        }
        while self.wheel_accum.x >= WHEEL_STEP {
            self.wheel_accum.x -= WHEEL_STEP;
            clicks.push(BTN_WHEEL_LEFT);
        }
        for bit in clicks {
            self.buttons |= bit;
            self.send_pointer(x, y);
            self.buttons &= !bit;
            self.send_pointer(x, y);
        }
    }

    fn send_keys(&mut self, events: impl IntoIterator<Item = (u32, bool)>) {
        if self.view_only() || self.phase != Phase::Connected {
            return;
        }
        for (keysym, down) in events {
            self.handle.key(keysym, down);
        }
    }

    fn tap_key(&mut self, keysym: u32) {
        self.send_keys([(keysym, true), (keysym, false)]);
    }

    fn send_chord(&mut self, keysyms: &[u32]) {
        let down = keysyms.iter().map(|k| (*k, true));
        let up = keysyms.iter().rev().map(|k| (*k, false));
        self.send_keys(down.chain(up));
    }

    fn send_cad(&mut self) {
        self.send_chord(&CAD_KEYSYMS);
    }

    fn remote_copy_paste_modifier(&self) -> (u32, &'static str) {
        if self.remote_apple {
            (rv_core::XK_SUPER_L, "⌘")
        } else {
            (XK_CONTROL_L, "Ctrl+")
        }
    }

    fn send_remote_copy(&mut self) {
        if self.view_only() || self.phase != Phase::Connected {
            return;
        }
        let (modifier, label) = self.remote_copy_paste_modifier();
        self.send_chord(&[modifier, u32::from(b'c')]);
        self.status = format!("Sent {label}C").into();
    }

    fn send_remote_paste(&mut self, cx: &mut Context<Self>) {
        if self.view_only() || self.phase != Phase::Connected {
            return;
        }
        let (modifier, label) = self.remote_copy_paste_modifier();
        if let Some(text) = clipboard_text(cx) {
            self.handle.copy_text(text);
            self.status = format!("Pasting ({label}V)…").into();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(PASTE_AFTER_CLIPBOARD_SYNC)
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if !this.view_only() && this.phase == Phase::Connected {
                        this.send_chord(&[modifier, u32::from(b'v')]);
                        this.status = format!("Sent {label}V").into();
                        cx.notify();
                    }
                });
            })
            .detach();
        } else {
            self.send_chord(&[modifier, u32::from(b'v')]);
            self.status = format!("Sent {label}V").into();
        }
    }

    fn send_clipboard(&mut self, cx: &App) {
        if self.view_only() || self.phase != Phase::Connected {
            return;
        }
        let Some(text) = clipboard_text(cx) else {
            self.status = "Clipboard is empty".into();
            return;
        };
        self.handle.copy_text(text);
        self.status = "Clipboard sent".into();
    }

    fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.toggle_fullscreen();
        cx.notify();
    }

    fn set_scale(&mut self, scale: ScaleMode, cx: &mut Context<Self>) {
        self.scale = scale;
        cx.notify();
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        if self.phase == Phase::Ended {
            return;
        }
        self.save_thumb();
        let released = self.keys.release_all();
        self.send_keys(released);
        self.handle.close();
        self.status = "Disconnecting…".into();
        cx.notify();
    }

    fn reconnect_with(
        &mut self,
        req: ConnectRequest,
        title: String,
        options: SessionOptions,
        cx: &mut Context<Self>,
    ) {
        self.req = req;
        self.title = title.into();
        self.menu_key = options.menu_key;
        self.hide_shots = options.hide_shots;
        self.thumb_path = options.thumb_path;
        self.reconnect(cx);
    }

    fn reconnect(&mut self, cx: &mut Context<Self>) {
        self.local_cursor.set_hidden(false);
        self.handle = SessionHandle::spawn(self.req.clone());
        self.phase = Phase::Connecting;
        self.remote_apple = false;
        self.error = None;
        self.status = "Connecting…".into();
        self.buttons = 0;
        self.last_generation = 0;
        self.keys = Keyboard::new();
        self.ime_marked = None;
        if let Some(old) = self.render_image.take() {
            cx.drop_image(old, None);
        }
        cx.notify();
    }

    fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.local_cursor.set_hidden(false);
        self.disconnect(cx);
        window.remove_window();
    }

    fn consume_key(&self, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        window.prevent_default();
    }

    fn handle_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        tracing::debug!(
            key,
            key_char = ?event.keystroke.key_char,
            is_held = event.is_held,
            "key down"
        );
        if key.eq_ignore_ascii_case(&self.menu_key) {
            self.show_menu = !self.show_menu;
            cx.notify();
            self.consume_key(window, cx);
            return;
        }
        if self.show_menu && key == "escape" {
            self.show_menu = false;
            cx.notify();
            self.consume_key(window, cx);
            return;
        }
        if self.yield_key_to_ime(event, window) {
            return;
        }
        let mods = event.keystroke.modifiers;
        let mut events = self
            .keys
            .set_modifiers(mods.control, mods.alt, mods.platform);
        events.extend(self.keys.key_down(
            key,
            event.keystroke.key_char.as_deref(),
            mods.shift,
            event.is_held,
        ));
        self.send_keys(events);
        if Keyboard::recognizes(key, event.keystroke.key_char.as_deref()) {
            self.consume_key(window, cx);
        }
    }

    fn handle_key_up(&mut self, event: &KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let mut events = self.keys.key_up(key);
        events.extend(
            self.keys
                .set_modifiers(mods.control, mods.alt, mods.platform),
        );
        self.send_keys(events);
        if Keyboard::recognizes(key, event.keystroke.key_char.as_deref()) {
            self.consume_key(window, cx);
        }
    }

    fn handle_modifiers(&mut self, event: &ModifiersChangedEvent) {
        let events = self.keys.set_modifiers(
            event.modifiers.control,
            event.modifiers.alt,
            event.modifiers.platform,
        );
        self.send_keys(events);
    }

    fn render_toolbar(&self, fullscreen: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let live = self.phase == Phase::Connected && !self.view_only();
        let (_, mod_label) = self.remote_copy_paste_modifier();
        h_flex()
            .h(theme::toolbar_height())
            .w_full()
            .px_2()
            .gap_0p5()
            .items_center()
            .bg(theme::toolbar())
            .text_color(theme::toolbar_fg())
            .child(tool_btn(
                "pin",
                if self.pin_toolbar {
                    IconName::Star
                } else {
                    IconName::StarOff
                },
                if self.pin_toolbar {
                    "Unpin toolbar (auto-hide)"
                } else {
                    "Pin toolbar"
                },
                cx.listener(|this, _, window, cx| {
                    this.pin_toolbar = !this.pin_toolbar;
                    this.toolbar_open = this.pin_toolbar;
                    this.focus.focus(window, cx);
                    cx.notify();
                }),
            ))
            .child(toolbar_sep())
            .child(tool_btn(
                "full",
                if fullscreen {
                    IconName::Minimize
                } else {
                    IconName::Maximize
                },
                if fullscreen {
                    "Exit full screen (⇧⌘F)"
                } else {
                    "Full screen (⇧⌘F)"
                },
                cx.listener(|this, _, window, cx| {
                    this.toggle_fullscreen(window, cx);
                    this.focus.focus(window, cx);
                }),
            ))
            .child(
                Button::new("scale")
                    .tab_stop(false)
                    .ghost()
                    .text_color(theme::toolbar_fg())
                    .icon(IconName::ResizeCorner)
                    .label(self.scale.label())
                    .tooltip("Scaling: click to cycle")
                    .on_click(cx.listener(|this, _, window, cx| {
                        let next = this.scale.cycle();
                        this.set_scale(next, cx);
                        this.focus.focus(window, cx);
                    })),
            )
            .child(toolbar_sep())
            .child(
                tool_btn(
                    "cad",
                    IconName::SquareTerminal,
                    "Send Ctrl+Alt+Del",
                    cx.listener(|this, _, window, cx| {
                        this.send_cad();
                        this.focus.focus(window, cx);
                        cx.notify();
                    }),
                )
                .disabled(!live),
            )
            .child(key_chip(
                "Ctrl",
                cx.listener(|this, _, window, cx| {
                    this.tap_key(XK_CONTROL_L);
                    this.focus.focus(window, cx);
                }),
            ))
            .child(key_chip(
                "Alt",
                cx.listener(|this, _, window, cx| {
                    this.tap_key(XK_ALT_L);
                    this.focus.focus(window, cx);
                }),
            ))
            .child(key_chip(
                "Win",
                cx.listener(|this, _, window, cx| {
                    this.tap_key(rv_core::XK_SUPER_L);
                    this.focus.focus(window, cx);
                }),
            ))
            .child(key_chip(
                "Tab",
                cx.listener(|this, _, window, cx| {
                    this.tap_key(rv_core::XK_TAB);
                    this.focus.focus(window, cx);
                }),
            ))
            .child(key_chip(
                "Esc",
                cx.listener(|this, _, window, cx| {
                    this.tap_key(rv_core::XK_ESCAPE);
                    this.focus.focus(window, cx);
                }),
            ))
            .child(key_chip(
                "Caps",
                cx.listener(|this, _, window, cx| {
                    this.tap_key(rv_core::XK_CAPS_LOCK);
                    this.focus.focus(window, cx);
                }),
            ))
            .child(toolbar_sep())
            .child(
                tool_btn(
                    "copy",
                    gpui_kit_assets::IconName::ClipboardCopy,
                    format!("Copy on remote ({mod_label}C)"),
                    cx.listener(|this, _, window, cx| {
                        this.send_remote_copy();
                        this.focus.focus(window, cx);
                        cx.notify();
                    }),
                )
                .debug_selector(|| "remote-copy".into())
                .disabled(!live),
            )
            .child(
                tool_btn(
                    "paste",
                    gpui_kit_assets::IconName::ClipboardPaste,
                    format!("Paste on remote ({mod_label}V)"),
                    cx.listener(|this, _, window, cx| {
                        this.send_remote_paste(cx);
                        this.focus.focus(window, cx);
                        cx.notify();
                    }),
                )
                .debug_selector(|| "remote-paste".into())
                .disabled(!live),
            )
            .child(
                tool_btn(
                    "clip",
                    gpui_kit_assets::IconName::Clipboard,
                    "Send clipboard to remote",
                    cx.listener(|this, _, window, cx| {
                        this.send_clipboard(cx);
                        this.focus.focus(window, cx);
                        cx.notify();
                    }),
                )
                .debug_selector(|| "send-clipboard".into())
                .disabled(!live),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(theme::toolbar_muted())
                    .text_ellipsis()
                    .max_w(px(260.))
                    .child(self.status.clone()),
            )
            .child(
                Button::new("info")
                    .tab_stop(false)
                    .ghost()
                    .text_color(theme::toolbar_fg())
                    .icon(IconName::Info)
                    .selected(self.info_open)
                    .tooltip("Connection info")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.info_open = !this.info_open;
                        this.focus.focus(window, cx);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("disc")
                    .tab_stop(false)
                    .ghost()
                    .icon(IconName::WindowClose)
                    .text_color(theme::danger(cx))
                    .tooltip("Disconnect")
                    .disabled(self.phase == Phase::Ended)
                    .on_click(cx.listener(|this, _, _, cx| this.disconnect(cx))),
            )
    }

    /// Auto-hide toolbar: a small handle at the top edge that grows into the
    /// full toolbar while hovered.
    fn render_floating_toolbar(
        &self,
        fullscreen: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                div()
                    .id("float-tb")
                    .occlude()
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        this.toolbar_open = *hovered;
                        cx.notify();
                    }))
                    .child(if self.toolbar_open {
                        div()
                            .rounded_b_lg()
                            .shadow_lg()
                            .overflow_hidden()
                            .child(self.render_toolbar(fullscreen, cx))
                            .into_any_element()
                    } else {
                        div()
                            .px_6()
                            .py_1()
                            .rounded_b_md()
                            .bg(theme::toolbar())
                            .text_color(theme::toolbar_muted())
                            .cursor_pointer()
                            .child(
                                Icon::new(IconName::ChevronDown)
                                    .small()
                                    .text_color(theme::toolbar_muted()),
                            )
                            .into_any_element()
                    }),
            )
    }

    fn render_menu(&self, fullscreen: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let live = self.phase == Phase::Connected && !self.view_only();
        let scale = self.scale;
        let (_, mod_label) = self.remote_copy_paste_modifier();
        div()
            .absolute()
            .top_3()
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                v_flex()
                    .id("session-menu")
                    .occlude()
                    .w(px(280.))
                    .p_1()
                    .gap_0p5()
                    .rounded_lg()
                    .bg(theme::toolbar())
                    .border_1()
                    .border_color(theme::toolbar_line())
                    .shadow_lg()
                    .text_color(theme::toolbar_fg())
                    .child(
                        h_flex()
                            .px_2()
                            .py_1()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::toolbar_muted())
                                    .child(format!("{} menu", self.menu_key.to_ascii_uppercase())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::toolbar_muted())
                                    .child("Esc to close"),
                            ),
                    )
                    .child(menu_item(
                        "m-full",
                        if fullscreen {
                            IconName::Minimize
                        } else {
                            IconName::Maximize
                        },
                        if fullscreen {
                            "Exit full screen"
                        } else {
                            "Full screen"
                        },
                        cx.listener(|this, _, window, cx| {
                            this.show_menu = false;
                            this.toggle_fullscreen(window, cx);
                        }),
                    ))
                    .child(
                        h_flex()
                            .px_2()
                            .py_1()
                            .gap_1()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .w(px(64.))
                                    .text_color(theme::toolbar_muted())
                                    .child("Scaling"),
                            )
                            .children([ScaleMode::Fit, ScaleMode::Actual, ScaleMode::Stretch].map(
                                |mode| {
                                    Button::new(SharedString::from(format!("m-scale-{mode:?}")))
                                        .tab_stop(false)
                                        .xsmall()
                                        .when(scale == mode, |b| b.primary())
                                        .when(scale != mode, |b| {
                                            b.ghost().text_color(theme::toolbar_fg())
                                        })
                                        .label(mode.label())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.set_scale(mode, cx);
                                        }))
                                },
                            )),
                    )
                    .child(
                        menu_item(
                            "m-cad",
                            IconName::SquareTerminal,
                            "Send Ctrl+Alt+Del",
                            cx.listener(|this, _, _, cx| {
                                this.show_menu = false;
                                this.send_cad();
                                cx.notify();
                            }),
                        )
                        .disabled(!live),
                    )
                    .child(
                        menu_item(
                            "m-copy",
                            gpui_kit_assets::IconName::ClipboardCopy,
                            format!("Copy ({mod_label}C)"),
                            cx.listener(|this, _, window, cx| {
                                this.show_menu = false;
                                this.send_remote_copy();
                                this.focus.focus(window, cx);
                                cx.notify();
                            }),
                        )
                        .disabled(!live),
                    )
                    .child(
                        menu_item(
                            "m-paste",
                            gpui_kit_assets::IconName::ClipboardPaste,
                            format!("Paste ({mod_label}V)"),
                            cx.listener(|this, _, window, cx| {
                                this.show_menu = false;
                                this.send_remote_paste(cx);
                                this.focus.focus(window, cx);
                                cx.notify();
                            }),
                        )
                        .disabled(!live),
                    )
                    .child(
                        menu_item(
                            "m-clip",
                            gpui_kit_assets::IconName::Clipboard,
                            "Send clipboard",
                            cx.listener(|this, _, window, cx| {
                                this.show_menu = false;
                                this.send_clipboard(cx);
                                this.focus.focus(window, cx);
                                cx.notify();
                            }),
                        )
                        .disabled(!live),
                    )
                    .child(menu_item(
                        "m-info",
                        IconName::Info,
                        if self.info_open {
                            "Hide connection info"
                        } else {
                            "Connection info"
                        },
                        cx.listener(|this, _, _, cx| {
                            this.show_menu = false;
                            this.info_open = !this.info_open;
                            cx.notify();
                        }),
                    ))
                    .child(menu_item(
                        "m-pin",
                        if self.pin_toolbar {
                            IconName::StarOff
                        } else {
                            IconName::Star
                        },
                        if self.pin_toolbar {
                            "Auto-hide toolbar"
                        } else {
                            "Pin toolbar"
                        },
                        cx.listener(|this, _, _, cx| {
                            this.show_menu = false;
                            this.pin_toolbar = !this.pin_toolbar;
                            this.toolbar_open = this.pin_toolbar;
                            cx.notify();
                        }),
                    ))
                    .child(div().h(px(1.)).my_1().bg(theme::toolbar_line()))
                    .child(if self.phase == Phase::Ended {
                        menu_item(
                            "m-close",
                            IconName::WindowClose,
                            "Close window",
                            cx.listener(|this, _, window, cx| this.close_window(window, cx)),
                        )
                    } else {
                        menu_item(
                            "m-disc",
                            IconName::WindowClose,
                            "Disconnect",
                            cx.listener(|this, _, _, cx| {
                                this.show_menu = false;
                                this.disconnect(cx);
                            }),
                        )
                        .text_color(theme::danger(cx))
                    }),
            )
    }

    fn render_info(&self) -> impl IntoElement {
        let rows: Vec<(&str, String)> = vec![
            ("Server", self.host()),
            (
                "Desktop",
                if self.fb_w > 0 {
                    format!("{}×{}", self.fb_w, self.fb_h)
                } else {
                    "—".into()
                },
            ),
            ("Scaling", self.scale.label().into()),
            ("Encryption", self.req.encryption.label().into()),
            ("Quality", self.req.quality.label().into()),
            (
                "Access",
                if self.view_only() {
                    "View only".into()
                } else {
                    "Full control".into()
                },
            ),
        ];
        v_flex()
            .id("session-info")
            .occlude()
            .absolute()
            .top_3()
            .right_3()
            .p_3()
            .gap_1()
            .rounded_md()
            .bg(theme::toolbar())
            .border_1()
            .border_color(theme::toolbar_line())
            .shadow_lg()
            .text_color(theme::toolbar_fg())
            .children(rows.into_iter().map(|(k, v)| {
                h_flex()
                    .gap_3()
                    .text_xs()
                    .child(div().w(px(70.)).text_color(theme::toolbar_muted()).child(k))
                    .child(div().child(v))
            }))
            .child(
                div()
                    .text_xs()
                    .text_color(theme::toolbar_muted())
                    .mt_1()
                    .child(format!(
                        "{} for the session menu",
                        self.menu_key.to_ascii_uppercase()
                    )),
            )
    }

    fn render_ended(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let failed = self.error.is_some();
        div()
            .id("session-ended")
            .occlude()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme::scrim())
            .child(
                v_flex()
                    .w(px(380.))
                    .gap_3()
                    .p_5()
                    .rounded_lg()
                    .bg(theme::card(cx))
                    .border_1()
                    .border_color(theme::line(cx))
                    .shadow_lg()
                    .text_color(theme::ink(cx))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(if failed {
                                    IconName::TriangleAlert
                                } else {
                                    IconName::CircleCheck
                                })
                                .text_color(if failed {
                                    theme::danger(cx)
                                } else {
                                    theme::muted(cx)
                                }),
                            )
                            .child(div().text_lg().font_semibold().child(if failed {
                                "Connection failed"
                            } else {
                                "Disconnected"
                            })),
                    )
                    .child(div().text_sm().text_color(theme::muted(cx)).child(
                        self.error.clone().unwrap_or_else(|| {
                            format!("The session with {} has ended.", self.host()).into()
                        }),
                    ))
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .mt_1()
                            .child(Button::new("ended-close").label("Close").on_click(
                                cx.listener(|this, _, window, cx| this.close_window(window, cx)),
                            ))
                            .child(
                                Button::new("ended-retry")
                                    .primary()
                                    .icon(IconName::Replace)
                                    .label("Reconnect")
                                    .on_click(cx.listener(|this, _, _, cx| this.reconnect(cx))),
                            ),
                    ),
            )
    }

    fn render_picture(&self, cx: &Context<Self>) -> AnyElement {
        let Some(image) = self.render_image.clone() else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    Icon::new(IconName::Loader)
                        .size_10()
                        .text_color(theme::toolbar_muted()),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(theme::toolbar_muted())
                        .child(self.status.clone()),
                )
                .into_any_element();
        };
        let probe = {
            let cell = self.image_box.clone();
            let update_cursor = cx.listener(|this, hovered: &bool, window, cx| {
                this.canvas_hovered = *hovered;
                this.update_local_cursor(window, cx);
            });
            let on_move = cx.listener(|this, hovered: &bool, window, cx| {
                this.pointer_in_window = true;
                this.canvas_hovered = *hovered;
                this.update_local_cursor(window, cx);
            });
            let on_exit = cx.listener(|this, _: &MouseExitEvent, window, cx| {
                // MouseExited can retain the last in-window coordinates. Keep
                // subsequent video frames from hiding the cursor again.
                this.pointer_in_window = false;
                this.update_local_cursor(window, cx);
            });
            canvas(
                move |bounds, window, _| {
                    cell.set(bounds);
                    window.insert_hitbox(bounds, HitboxBehavior::Normal)
                },
                move |_, hitbox, window, cx| {
                    // Track the actual picture hitbox, including occluding UI.
                    // Div::on_hover suppresses hover during dragging/typing,
                    // which would bring the duplicate cursor back mid-session.
                    let move_hitbox = hitbox.clone();
                    window.on_mouse_event(move |_: &MouseMoveEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture {
                            on_move(&move_hitbox.should_handle_scroll(window), window, cx);
                        }
                    });
                    window.on_mouse_event(move |event: &MouseExitEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture {
                            on_exit(event, window, cx);
                        }
                    });
                    let hitbox = hitbox.clone();
                    window.defer(cx, move |window, cx| {
                        update_cursor(&hitbox.should_handle_scroll(window), window, cx);
                    });
                },
            )
            .absolute()
            .inset_0()
        };
        match self.scale {
            ScaleMode::Fit | ScaleMode::Stretch => div()
                .relative()
                .size_full()
                .child(img(image).id("fb").size_full().object_fit(
                    if self.scale == ScaleMode::Fit {
                        ObjectFit::Contain
                    } else {
                        ObjectFit::Fill
                    },
                ))
                .child(probe)
                .into_any_element(),
            ScaleMode::Actual => div()
                .id("fb-scroll")
                .size_full()
                .overflow_scroll()
                .child(
                    // Centered when smaller than the viewport, scrollable when larger.
                    div()
                        .min_w_full()
                        .min_h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .relative()
                                .flex_shrink_0()
                                .w(px(f32::from(self.fb_w)))
                                .h(px(f32::from(self.fb_h)))
                                .child(img(image).id("fb").size_full().object_fit(ObjectFit::Fill))
                                .child(probe),
                        ),
                )
                .into_any_element(),
        }
    }
}

impl Focusable for SessionView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for SessionView {
    fn drop(&mut self) {
        if self.slot_id != 0 {
            release(&self.session_key, self.slot_id);
        }
        // Window closed mid-session: keep the last picture as the preview.
        if self.phase == Phase::Connected {
            self.save_thumb();
        }
    }
}

impl Render for SessionView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_local_cursor(window, cx);
        let fullscreen = window.is_fullscreen();
        let show_pinned = self.pin_toolbar;

        v_flex()
            .size_full()
            .bg(theme::desktop())
            .text_color(theme::toolbar_fg())
            .key_context("Session")
            .track_focus(&self.focus)
            .child({
                let focus = self.focus.clone();
                let view = cx.entity().downgrade();
                canvas(
                    |bounds, _, _| bounds,
                    move |bounds, _, window, cx| {
                        window.handle_input(
                            &focus,
                            SessionInputHandler {
                                view: view.clone(),
                                bounds,
                            },
                            cx,
                        );
                    },
                )
                .w(px(0.))
                .h(px(0.))
            })
            .on_key_down(cx.listener(|this, ev, window, cx| this.handle_key(ev, window, cx)))
            .on_key_up(cx.listener(|this, ev, window, cx| this.handle_key_up(ev, window, cx)))
            .on_modifiers_changed(cx.listener(|this, ev, _, _| this.handle_modifiers(ev)))
            .on_action(cx.listener(|this, _: &SessionFullscreen, window, cx| {
                this.toggle_fullscreen(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SessionDisconnect, _, cx| this.disconnect(cx)))
            .on_action(cx.listener(|this, _: &SessionClose, window, cx| {
                this.close_window(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SessionCad, _, cx| {
                this.send_cad();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &SessionScaleCycle, _, cx| {
                let next = this.scale.cycle();
                this.set_scale(next, cx);
            }))
            .on_action(cx.listener(|this, _: &SessionToggleToolbar, _, cx| {
                this.pin_toolbar = !this.pin_toolbar;
                this.toolbar_open = this.pin_toolbar;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &SessionMenu, _, cx| {
                this.show_menu = !this.show_menu;
                cx.notify();
            }))
            .when(!fullscreen, |this| {
                this.child(
                    TitleBar::new().child(
                        h_flex()
                            .w_full()
                            .pr_2()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .text_color(theme::ink(cx))
                                    .text_ellipsis()
                                    .child(self.title.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::muted(cx))
                                    .child(self.host()),
                            ),
                    ),
                )
            })
            .when(show_pinned, |this| {
                this.child(self.render_toolbar(fullscreen, cx))
            })
            .child(
                div()
                    .id("stage")
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("vnc-canvas")
                            .size_full()
                            .bg(theme::desktop())
                            .cursor(CursorStyle::Arrow)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                                    this.focus.focus(window, cx);
                                    if this.show_menu {
                                        this.show_menu = false;
                                        cx.notify();
                                    }
                                    this.button(BTN_LEFT, true, ev.position);
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, ev: &MouseUpEvent, _, _| {
                                    this.button(BTN_LEFT, false, ev.position);
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Middle,
                                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                                    this.focus.focus(window, cx);
                                    this.button(BTN_MIDDLE, true, ev.position);
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Middle,
                                cx.listener(|this, ev: &MouseUpEvent, _, _| {
                                    this.button(BTN_MIDDLE, false, ev.position);
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                                    this.focus.focus(window, cx);
                                    this.button(BTN_RIGHT, true, ev.position);
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Right,
                                cx.listener(|this, ev: &MouseUpEvent, _, _| {
                                    this.button(BTN_RIGHT, false, ev.position);
                                }),
                            )
                            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, _| {
                                this.pointer_at(ev.position);
                            }))
                            .on_scroll(cx.listener(|this, ev: &ScrollEvent, _, _| {
                                this.wheel(ev);
                            }))
                            .child(self.render_picture(cx)),
                    )
                    .when(!show_pinned && self.phase != Phase::Ended, |this| {
                        this.child(self.render_floating_toolbar(fullscreen, cx))
                    })
                    .when(self.info_open, |this| this.child(self.render_info()))
                    .when(self.show_menu, |this| {
                        this.child(self.render_menu(fullscreen, cx))
                    })
                    .when(self.phase == Phase::Ended, |this| {
                        this.child(self.render_ended(cx))
                    }),
            )
    }
}

/// Map a point inside the picture box to framebuffer coordinates.
///
/// `box_w`/`box_h` is the element the picture is drawn in; for Fit the image
/// is letterboxed inside it, for Stretch and 1:1 it fills it.
fn map_to_fb(
    local_x: f32,
    local_y: f32,
    box_w: f32,
    box_h: f32,
    fb_w: u16,
    fb_h: u16,
    mode: ScaleMode,
) -> Option<(u16, u16)> {
    if fb_w == 0 || fb_h == 0 || box_w < 1.0 || box_h < 1.0 {
        return None;
    }
    let (dx, dy, dw, dh) = dest_rect(box_w, box_h, fb_w, fb_h, mode);
    if local_x < dx || local_y < dy || local_x >= dx + dw || local_y >= dy + dh {
        return None;
    }
    let fx = (local_x - dx) / dw * fb_w as f32;
    let fy = (local_y - dy) / dh * fb_h as f32;
    Some((
        fx.clamp(0.0, (fb_w as f32 - 1.0).max(0.0)) as u16,
        fy.clamp(0.0, (fb_h as f32 - 1.0).max(0.0)) as u16,
    ))
}

fn dest_rect(
    box_w: f32,
    box_h: f32,
    fb_w: u16,
    fb_h: u16,
    mode: ScaleMode,
) -> (f32, f32, f32, f32) {
    match mode {
        // Stretch fills the box; in 1:1 mode the box *is* the picture.
        ScaleMode::Stretch | ScaleMode::Actual => (0.0, 0.0, box_w, box_h),
        ScaleMode::Fit => {
            let scale = (box_w / fb_w as f32).min(box_h / fb_h as f32);
            let dw = fb_w as f32 * scale;
            let dh = fb_h as f32 * scale;
            ((box_w - dw) * 0.5, (box_h - dh) * 0.5, dw, dh)
        }
    }
}

/// Text on the system clipboard.
///
/// GPUI's Windows reader walks every clipboard format and gives up when none
/// of them is one it knows. A plain `CF_UNICODETEXT` request still succeeds
/// in that case, including when Windows has to synthesize it from `CF_TEXT`.
fn clipboard_text(cx: &App) -> Option<String> {
    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
        && !text.is_empty()
    {
        return Some(text);
    }
    #[cfg(all(windows, not(test)))]
    if let Some(text) = read_windows_clipboard_text()
        && !text.is_empty()
    {
        return Some(text);
    }
    None
}

#[cfg(all(windows, not(test)))]
fn read_windows_clipboard_text() -> Option<String> {
    use std::time::Duration;

    use windows::Win32::System::DataExchange::{CloseClipboard, OpenClipboard};

    // `CF_UNICODETEXT`. Requesting it also yields text Windows synthesized
    // from `CF_TEXT`, which an enumeration of the owner's formats can miss.
    const CF_UNICODETEXT: u32 = 13;

    let mut opened = false;
    for _ in 0..10 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            opened = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    if !opened {
        tracing::warn!("clipboard: OpenClipboard failed");
        return None;
    }

    struct CloseGuard;
    impl Drop for CloseGuard {
        fn drop(&mut self) {
            let _ = unsafe { CloseClipboard() };
        }
    }
    let _close = CloseGuard;
    unsafe { clipboard_unicode_text(CF_UNICODETEXT) }
}

#[cfg(all(windows, not(test)))]
unsafe fn clipboard_unicode_text(format: u32) -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::GetClipboardData;
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    let handle = unsafe { GetClipboardData(format) }.ok()?;
    if handle.0.is_null() {
        return None;
    }
    let global = HGLOBAL(handle.0);
    let ptr = unsafe { GlobalLock(global) };
    if ptr.is_null() {
        return None;
    }
    struct Unlock(HGLOBAL);
    impl Drop for Unlock {
        fn drop(&mut self) {
            unsafe {
                let _ = GlobalUnlock(self.0);
            }
        }
    }
    let _unlock = Unlock(global);
    let words = unsafe { GlobalSize(global) } / 2;
    let slice = unsafe { std::slice::from_raw_parts(ptr as *const u16, words) };
    let end = slice.iter().position(|unit| *unit == 0).unwrap_or(words);
    let text = String::from_utf16_lossy(&slice[..end]).replace("\r\n", "\n");
    if text.is_empty() { None } else { Some(text) }
}

fn toolbar_sep() -> impl IntoElement {
    div().w(px(1.)).h(px(18.)).mx_1().bg(theme::toolbar_line())
}

fn tool_btn(
    id: &'static str,
    icon: impl Into<Icon>,
    tip: impl Into<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    Button::new(id)
        .tab_stop(false)
        .ghost()
        .icon(icon)
        // The toolbar is always dark; the ghost variant would otherwise use
        // the theme foreground, which is near-black in light mode.
        .text_color(theme::toolbar_fg())
        .tooltip(tip)
        .on_click(on_click)
}

fn key_chip(
    label: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    Button::new(label)
        .tab_stop(false)
        .xsmall()
        .ghost()
        .text_color(theme::toolbar_fg())
        .label(label)
        .tooltip(format!("Send {label}"))
        .on_click(on_click)
}

fn menu_item(
    id: &'static str,
    icon: impl Into<Icon>,
    label: impl Into<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    Button::new(id)
        .tab_stop(false)
        .ghost()
        .small()
        .w_full()
        .justify_start()
        .text_color(theme::toolbar_fg())
        .icon(icon)
        .label(label)
        .on_click(on_click)
}

fn accepts_typing(phase: Phase, view_only: bool) -> bool {
    phase == Phase::Connected && !view_only
}

impl SessionView {
    fn accepts_typing(&self) -> bool {
        accepts_typing(self.phase, self.view_only())
    }

    /// Leave this key for the input method. Not consuming it matters on
    /// Windows: a handled key skips `TranslateMessage`, and the IME never
    /// sees the letter.
    fn yield_key_to_ime(&self, event: &KeyDownEvent, window: &Window) -> bool {
        if !self.accepts_typing() {
            return false;
        }
        let mods = &event.keystroke.modifiers;
        let printable = event
            .keystroke
            .key_char
            .as_ref()
            .is_some_and(|text| !text.is_empty() && text.chars().all(|ch| !ch.is_control()));
        ime_should_take_key(
            self.ime_marked.is_some(),
            mods.control,
            mods.alt,
            mods.platform,
            printable,
            ime_native_mode(window),
        )
    }

    fn type_committed_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.send_keys(keystrokes_for_text(text));
    }

    fn caret_origin(&self, window: &Window) -> Point<Pixels> {
        let mouse = window.mouse_position();
        let picture = self.image_box.get();
        if picture.contains(&mouse) {
            mouse
        } else if picture.size.width > px(0.) && picture.size.height > px(0.) {
            picture.center()
        } else {
            mouse
        }
    }
}

/// Bridges GPUI's `InputHandler` to `SessionView` via a weak handle so the
/// platform window's input handler cannot keep a closed session alive, and
/// disables macOS press-and-hold so holding a key auto-repeats instead of
/// opening the accent picker.
struct SessionInputHandler {
    view: WeakEntity<SessionView>,
    bounds: Bounds<Pixels>,
}

impl InputHandler for SessionInputHandler {
    fn selected_text_range(
        &mut self,
        ignore_disabled_input: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        self.view
            .update(cx, |view, cx| {
                view.selected_text_range(ignore_disabled_input, window, cx)
            })
            .ok()
            .flatten()
    }

    fn marked_text_range(&mut self, window: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        self.view
            .update(cx, |view, cx| view.marked_text_range(window, cx))
            .ok()
            .flatten()
    }

    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        self.view
            .update(cx, |view, cx| {
                view.text_for_range(range_utf16, adjusted_range, window, cx)
            })
            .ok()
            .flatten()
    }

    fn replace_text_in_range(
        &mut self,
        replacement_range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        let _ = self.view.update(cx, |view, cx| {
            view.replace_text_in_range(replacement_range, text, window, cx)
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let _ = self.view.update(cx, |view, cx| {
            view.replace_and_mark_text_in_range(
                range_utf16,
                new_text,
                new_selected_range,
                window,
                cx,
            )
        });
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut App) {
        let _ = self
            .view
            .update(cx, |view, cx| view.unmark_text(window, cx));
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let bounds = self.bounds;
        self.view
            .update(cx, |view, cx| {
                view.bounds_for_range(range_utf16, bounds, window, cx)
            })
            .ok()
            .flatten()
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<usize> {
        self.view
            .update(cx, |view, cx| {
                view.character_index_for_point(point, window, cx)
            })
            .ok()
            .flatten()
    }

    fn element_bounds(&mut self, _: &mut Window, _: &mut App) -> Option<Bounds<Pixels>> {
        Some(self.bounds)
    }

    fn accepts_text_input(&mut self, window: &mut Window, cx: &mut App) -> bool {
        self.view
            .update(cx, |view, cx| view.accepts_text_input(window, cx))
            .unwrap_or(false)
    }

    fn prefers_ime_for_printable_keys(&mut self, window: &mut Window, cx: &mut App) -> bool {
        self.accepts_text_input(window, cx)
    }

    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }
}

impl EntityInputHandler for SessionView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let marked = self.ime_marked.as_deref()?;
        utf16_slice(marked, range)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let len = self.ime_marked.as_deref().map(utf16_len).unwrap_or(0);
        Some(UTF16Selection {
            range: len..len,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let marked = self.ime_marked.as_deref()?;
        Some(0..utf16_len(marked))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.ime_marked = None;
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.ime_marked = None;
        self.type_committed_text(text);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        new_text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.ime_marked = if new_text.is_empty() {
            None
        } else {
            Some(new_text.to_string())
        };
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(Bounds {
            origin: self.caret_origin(window),
            size: size(px(1.), px(20.)),
        })
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(0)
    }

    fn accepts_text_input(&self, _: &mut Window, _: &mut Context<Self>) -> bool {
        self.accepts_typing()
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn utf16_slice(text: &str, range: Range<usize>) -> Option<String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    if range.start > range.end || range.end > units.len() {
        return None;
    }
    String::from_utf16(&units[range]).ok()
}

/// `true` when the Windows IME is open in its native (Chinese) mode.
/// Tests never ask the system IME: a machine left in that mode would swallow
/// the letter the keyboard test expects to forward.
#[cfg(all(windows, not(test)))]
fn ime_native_mode(window: &Window) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::Ime::{
        IME_CMODE_NATIVE, IME_CONVERSION_MODE, ImmGetContext, ImmGetConversionStatus,
        ImmGetOpenStatus, ImmReleaseContext,
    };

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return false;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return false;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut _);
    unsafe {
        let ctx = ImmGetContext(hwnd);
        if ctx.is_invalid() {
            return false;
        }
        let open = ImmGetOpenStatus(ctx).as_bool();
        let mut mode = IME_CONVERSION_MODE::default();
        let known = ImmGetConversionStatus(ctx, Some(&mut mode), None).as_bool();
        let _ = ImmReleaseContext(hwnd, ctx);
        open && known && mode.contains(IME_CMODE_NATIVE)
    }
}

#[cfg(any(not(windows), test))]
fn ime_native_mode(_: &Window) -> bool {
    false
}

mod local_cursor {
    /// Owns exactly one balanced hide/unhide pair, even if the window is closed
    /// while the pointer is hidden. Repaints and mouse moves must not stack hides.
    #[derive(Default)]
    pub struct LocalCursor {
        hidden: bool,
    }

    impl LocalCursor {
        #[cfg(test)]
        pub(super) fn is_hidden(&self) -> bool {
            self.hidden
        }

        pub fn set_hidden(&mut self, hidden: bool) {
            if self.hidden != hidden {
                set_platform_hidden(hidden);
                self.hidden = hidden;
            }
        }
    }

    impl Drop for LocalCursor {
        fn drop(&mut self) {
            self.set_hidden(false);
        }
    }

    #[cfg(all(target_os = "macos", not(test)))]
    fn set_platform_hidden(hidden: bool) {
        use objc2_app_kit::NSCursor;

        if hidden {
            NSCursor::hide();
        } else {
            NSCursor::unhide();
        }
    }

    #[cfg(all(not(target_os = "macos"), not(test)))]
    fn set_platform_hidden(_: bool) {}

    #[cfg(test)]
    std::thread_local! {
        static TRANSITIONS: std::cell::RefCell<Vec<bool>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    #[cfg(test)]
    fn set_platform_hidden(hidden: bool) {
        TRANSITIONS.with_borrow_mut(|transitions| transitions.push(hidden));
    }

    #[test]
    fn repeated_updates_and_window_close_balance_cursor_hiding() {
        TRANSITIONS.with_borrow_mut(Vec::clear);
        {
            let mut cursor = LocalCursor::default();
            cursor.set_hidden(false);
            cursor.set_hidden(true);
            cursor.set_hidden(true); // Mouse moves and frame updates.
            cursor.set_hidden(false); // Leave the picture or lose focus.
            cursor.set_hidden(false);
            cursor.set_hidden(true); // Return to the remote desktop.
        } // Closing the window must restore the cursor.
        TRANSITIONS.with_borrow(|transitions| {
            assert_eq!(transitions, &[true, false, true, false]);
        });
        drop(LocalCursor::default());
        TRANSITIONS.with_borrow(|transitions| assert_eq!(transitions.len(), 4));
    }
}

#[cfg(test)]
mod ui_tests;

#[cfg(test)]
mod session_registry {
    use super::{SESSIONS, SessionKey, release, reserve_slot};

    fn reset(key: &SessionKey) {
        SESSIONS.with(|slots| {
            slots.borrow_mut().remove(key);
        });
    }

    fn has_slot(key: &SessionKey) -> bool {
        SESSIONS.with(|slots| slots.borrow().contains_key(key))
    }

    #[test]
    fn reserving_and_releasing_slots_is_scoped_by_canonical_machine_and_port() {
        let key = SessionKey::new("Mac.local", 5900);
        let other_port = SessionKey::new("mac.local", 5901);
        reset(&key);
        reset(&other_port);

        let id = reserve_slot(&key);
        assert!(has_slot(&SessionKey::new("MAC.LOCAL", 5900)));
        assert!(!has_slot(&other_port));
        let other = reserve_slot(&other_port);

        // Stale release with an old id must not remove a newer slot.
        release(&key, id.wrapping_add(1));
        assert!(has_slot(&key));

        release(&key, id);
        assert!(!has_slot(&key));
        release(&other_port, other);
    }

    #[test]
    fn loopback_spellings_are_one_machine() {
        assert_eq!(
            SessionKey::new("LocalHost.", 5900),
            SessionKey::new("[::1]", 5900)
        );
        assert_eq!(
            SessionKey::new("127.0.0.1", 5901),
            SessionKey::new("localhost", 5901)
        );
        assert_ne!(
            SessionKey::new("mac.local", 5900),
            SessionKey::new("10.0.0.8", 5900)
        );
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the `gpui::*` glob would shadow `#[test]`.
    use super::{ScaleMode, map_to_fb};

    #[test]
    fn fit_letterboxes_and_maps_corners() {
        // 200×100 picture in a 400×400 box scales ×2: drawn at y 100..300, x 0..400.
        assert_eq!(
            map_to_fb(0.0, 100.0, 400.0, 400.0, 200, 100, ScaleMode::Fit),
            Some((0, 0))
        );
        assert_eq!(
            map_to_fb(399.0, 299.0, 400.0, 400.0, 200, 100, ScaleMode::Fit),
            Some((199, 99))
        );
        assert_eq!(
            map_to_fb(200.0, 200.0, 400.0, 400.0, 200, 100, ScaleMode::Fit),
            Some((100, 50))
        );
        assert_eq!(
            map_to_fb(10.0, 10.0, 400.0, 400.0, 200, 100, ScaleMode::Fit),
            None
        );
    }

    #[test]
    fn actual_maps_one_to_one() {
        assert_eq!(
            map_to_fb(17.0, 23.0, 200.0, 100.0, 200, 100, ScaleMode::Actual),
            Some((17, 23))
        );
        assert_eq!(
            map_to_fb(200.0, 0.0, 200.0, 100.0, 200, 100, ScaleMode::Actual),
            None
        );
    }

    #[test]
    fn stretch_scales_each_axis() {
        assert_eq!(
            map_to_fb(200.0, 200.0, 400.0, 400.0, 200, 100, ScaleMode::Stretch),
            Some((100, 50))
        );
    }

    #[test]
    fn empty_framebuffer_maps_nothing() {
        assert_eq!(
            map_to_fb(1.0, 1.0, 100.0, 100.0, 0, 0, ScaleMode::Fit),
            None
        );
    }
}
