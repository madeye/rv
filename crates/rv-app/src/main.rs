#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod actions;
mod app;
mod session_window;
mod theme;

#[cfg(windows)]
mod tray;

use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;

use gpui::*;
use gpui_component::{Root, TitleBar};

use crate::actions::*;
use crate::app::AddressBookApp;

gpui_kit_assets::icon_assets!(ExtraIcons, [Clipboard, ClipboardCopy, ClipboardPaste]);

/// Default GPUI Component icon bundle plus the clipboard icons used in the
/// session toolbar and menu.
struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut items = gpui_kit_assets::Assets.list(path)?;
        items.extend(ExtraIcons.list(path)?);
        Ok(items)
    }
}

/// GPUI Kit probes for an installed monospace font at start-up by resolving
/// a family that cannot exist, and the Windows text system warns for every
/// font it fails to load, although the fallback it then uses is by design.
/// Keep those warnings out of the default output; `RUST_LOG` overrides this.
const DEFAULT_LOG_FILTER: &str = "info,gpui::text_system=error";

fn main() {
    // Windows gives the process main thread 1 MiB of stack. GPUI lays views out
    // by recursion, so opening the new-connection form or a session window
    // overflows it and the process exits (0xc000041d). macOS and Linux main
    // threads are already 8 MiB, which is enough.
    #[cfg(windows)]
    {
        std::thread::Builder::new()
            .name("rv-ui".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(run)
            .expect("spawn ui thread")
            .join()
            .expect("ui thread panicked");
    }
    #[cfg(not(windows))]
    run();
}

fn run() {
    // A windows-subsystem process does not open a console when double-clicked.
    // If a terminal launched us, attach to it so logs still show up there.
    #[cfg(windows)]
    attach_parent_console();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(DEFAULT_LOG_FILTER)),
        )
        .init();

    let app = gpui_platform::application().with_assets(AppAssets);
    // The guard removes the notification-area icon after the GPUI loop returns.
    #[cfg(windows)]
    let _tray = tray::install();
    app.run(move |cx| {
        #[cfg(target_os = "macos")]
        macos_dock_icon::set();

        cx.set_app_identity("io.github.madeye.rv", "RV");
        gpui_component::init(cx);
        bind_keys(cx);

        let bounds = Bounds::centered(None, size(px(1100.), px(720.)), cx);
        let mut options = TitleBar::window_options();
        options.window_bounds = Some(WindowBounds::Windowed(bounds));
        options.window_min_size = Some(size(px(800.), px(520.)));
        options.app_id = Some("io.github.madeye.rv".into());
        if let Some(titlebar) = options.titlebar.as_mut() {
            titlebar.title.get_or_insert_with(|| "RV".into());
        }

        let connect_to = connect_target(std::env::args().skip(1));

        cx.spawn(async move |cx| {
            let slot: Rc<RefCell<Option<Entity<AddressBookApp>>>> = Rc::default();
            let handle = cx
                .open_window(options, {
                    let slot = slot.clone();
                    move |window, cx| {
                        let book = cx.new(|cx| AddressBookApp::new(window, cx));
                        *slot.borrow_mut() = Some(book.clone());
                        cx.new(|cx| Root::new(book, window, cx))
                    }
                })
                .await
                .expect("open address book");
            // Connect only after the window has painted: loading the saved
            // password may pop a modal Keychain prompt, and the user should
            // see the address book behind it rather than nothing.
            let book = slot.borrow().clone();
            if let (Some(target), Some(book)) = (connect_to, book) {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(150))
                    .await;
                let _ = handle.update(cx, |_, window, cx| {
                    book.update(cx, |app, cx| app.connect_target(&target, window, cx));
                });
            }
        })
        .detach();
    });
}

fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-n", NewConnection, Some("AddressBook")),
        KeyBinding::new("ctrl-n", NewConnection, Some("AddressBook")),
        KeyBinding::new("cmd-f", FocusSearch, Some("AddressBook")),
        KeyBinding::new("ctrl-f", FocusSearch, Some("AddressBook")),
        KeyBinding::new("cmd-l", ToggleViewMode, Some("AddressBook")),
        KeyBinding::new("ctrl-l", ToggleViewMode, Some("AddressBook")),
        KeyBinding::new("cmd-i", OpenProperties, Some("AddressBook")),
        KeyBinding::new("ctrl-i", OpenProperties, Some("AddressBook")),
        KeyBinding::new("cmd-d", DuplicateSelected, Some("AddressBook")),
        KeyBinding::new("ctrl-d", DuplicateSelected, Some("AddressBook")),
        KeyBinding::new("cmd-b", ToggleSidebar, Some("AddressBook")),
        KeyBinding::new("ctrl-b", ToggleSidebar, Some("AddressBook")),
        KeyBinding::new("cmd-,", OpenPreferences, Some("AddressBook")),
        KeyBinding::new("ctrl-,", OpenPreferences, Some("AddressBook")),
        KeyBinding::new("enter", ConnectSelected, Some("AddressBook")),
        KeyBinding::new("escape", CloseModal, Some("AddressBook")),
        KeyBinding::new("delete", DeleteSelected, Some("AddressBook")),
        KeyBinding::new("cmd-backspace", DeleteSelected, Some("AddressBook")),
        KeyBinding::new("cmd-q", QuitApp, None),
        KeyBinding::new("cmd-shift-f", SessionFullscreen, Some("Session")),
        KeyBinding::new("cmd-w", SessionClose, Some("Session")),
        KeyBinding::new("f8", SessionMenu, Some("Session")),
        // Suppress Root's focus-navigation, local copy, and context-menu
        // bindings while a VNC session has focus so Tab / Shift+Tab / etc. go
        // straight to the remote desktop.
        KeyBinding::new("tab", NoAction, Some("Session")),
        KeyBinding::new("shift-tab", NoAction, Some("Session")),
        KeyBinding::new("shift-f10", NoAction, Some("Session")),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-c", NoAction, Some("Session")),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-c", NoAction, Some("Session")),
    ]);
}

#[cfg(target_os = "macos")]
mod macos_dock_icon {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    const PNG: &[u8] = include_bytes!("../../../assets/app-icon.png");

    pub fn set() {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let data = NSData::with_bytes(PNG);
        let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        unsafe {
            app.setApplicationIconImage(Some(&image));
        }
    }
}

/// Attach to the parent terminal, if there is one, and point unredirected
/// stdout/stderr there.
///
/// `AttachConsole` does not redirect the standard handles. A GUI-subsystem
/// process starts with null handles unless output was redirected by the caller,
/// so logs would otherwise be discarded when `cargo run` launches the process.
#[cfg(windows)]
fn attach_parent_console() {
    use std::os::windows::io::AsRawHandle;

    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
        fn GetStdHandle(std_handle: u32) -> isize;
        fn SetStdHandle(std_handle: u32, handle: isize) -> i32;
    }

    let needs_redirect = |std_handle: u32| -> bool {
        let current = unsafe { GetStdHandle(std_handle) };
        current == 0 || current == INVALID_HANDLE_VALUE
    };
    let redirect_out = needs_redirect(STD_OUTPUT_HANDLE);
    let redirect_err = needs_redirect(STD_ERROR_HANDLE);
    if !redirect_out && !redirect_err {
        return;
    }
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
    }
    let Ok(console) = std::fs::OpenOptions::new().write(true).open("CONOUT$") else {
        return;
    };
    let handle = console.as_raw_handle() as isize;
    unsafe {
        if redirect_out {
            SetStdHandle(STD_OUTPUT_HANDLE, handle);
        }
        if redirect_err {
            SetStdHandle(STD_ERROR_HANDLE, handle);
        }
    }
    std::mem::forget(console);
}

/// `rv host[:display]` or `rv --connect host[:display]`.
fn connect_target(mut args: impl Iterator<Item = String>) -> Option<String> {
    while let Some(arg) = args.next() {
        if arg == "--connect" {
            return args.next();
        }
        if !arg.starts_with('-') {
            return Some(arg);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the `gpui::*` glob would shadow `#[test]`.
    use super::DEFAULT_LOG_FILTER;
    use tracing::{
        Callsite, Level, Metadata, Subscriber, callsite::Identifier, field::FieldSet,
        metadata::Kind,
    };
    use tracing_subscriber::{EnvFilter, layer::SubscriberExt};

    /// A field set needs a callsite identity; the filter never reads the
    /// callsite's metadata, only the pointer.
    struct TestCallsite;

    impl Callsite for TestCallsite {
        fn set_interest(&self, _: tracing::subscriber::Interest) {}

        fn metadata(&self) -> &Metadata<'_> {
            unreachable!("the filter only reads the callsite identity")
        }
    }

    fn enabled(target: &'static str, level: Level) -> bool {
        static CALLSITE: TestCallsite = TestCallsite;
        let subscriber = tracing_subscriber::registry().with(EnvFilter::new(DEFAULT_LOG_FILTER));
        let metadata = Metadata::new(
            "event",
            target,
            level,
            Some("main.rs"),
            Some(1),
            None,
            FieldSet::new(&[], Identifier(&CALLSITE)),
            Kind::EVENT,
        );
        subscriber.enabled(&metadata)
    }

    #[test]
    fn default_log_filter_silences_font_probe_warning_only() {
        assert!(!enabled("gpui::text_system", Level::WARN));
        assert!(enabled("gpui_component::theme::mono_font", Level::WARN));
        assert!(enabled("rv_session::session", Level::INFO));
        assert!(enabled("gpui::text_system", Level::ERROR));
    }

    #[test]
    fn app_assets_load_default_and_clipboard_icons() {
        use gpui::AssetSource as _;
        for icon in [
            gpui_kit_assets::IconName::Copy,
            gpui_kit_assets::IconName::Clipboard,
            gpui_kit_assets::IconName::ClipboardCopy,
            gpui_kit_assets::IconName::ClipboardPaste,
        ] {
            let path = icon.path();
            assert!(
                super::AppAssets.load(&path).unwrap().is_some(),
                "missing bundled icon asset: {path}"
            );
        }
    }
}
