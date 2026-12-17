//! Notification-area icon for the Windows build.
//!
//! The icon is resource 1, the same one GPUI uses for the taskbar button.
//! A click brings the front window forward. The menu can do that or close
//! every window, which quits the process on Windows.

use std::sync::mpsc;
use std::thread::JoinHandle;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, TRUE, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BringWindowToTop, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, EnumWindows, GetClassNameW, GetCursorPos, GetForegroundWindow,
    GetMessageW, GetWindowThreadProcessId, HICON, HMENU, IMAGE_ICON, IsIconic, LR_SHARED,
    LoadImageW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow, TPM_BOTTOMALIGN, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};

const WM_TRAY: u32 = WM_APP + 1;
const CMD_SHOW: usize = 1;
const CMD_QUIT: usize = 2;
const ICON_ID: u32 = 1;

pub struct Tray {
    hwnd: Option<HWND>,
    thread: Option<JoinHandle<()>>,
}

pub fn install() -> Tray {
    let (ready, started) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("rv-tray".into())
        .spawn(move || unsafe { run(ready) })
        .expect("spawn tray thread");
    // `recv` returns once the icon is up, or when the thread drops the sender
    // because startup failed. Drop can then close a live window, or join a
    // thread that has already exited. The handle is sent as an integer:
    // `HWND` is not `Send`, and `PostMessageW` is safe across threads.
    let hwnd = started.recv().ok().flatten().map(|raw| HWND(raw as *mut _));
    Tray {
        hwnd,
        thread: Some(thread),
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if let Some(hwnd) = self.hwnd {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

unsafe fn run(ready: mpsc::Sender<Option<isize>>) {
    let hwnd = unsafe { setup() };
    let _ = ready.send(hwnd.map(|window| window.0 as isize));
    if hwnd.is_some() {
        pump();
    }
}

unsafe fn setup() -> Option<HWND> {
    let class_name = windows::core::w!("RV::Tray");
    let instance = unsafe { GetModuleHandleW(None) }.ok()?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: instance.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        tracing::error!("tray: failed to register window class");
        return None;
    }
    // Hidden, and kept off the taskbar. It must still be allowed to activate:
    // the menu only takes focus when its owner can become the foreground window.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name,
            windows::core::w!("RV"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .ok()?;
    let Some(icon) = load_icon(instance) else {
        tracing::error!("tray: icon resource 1 is missing");
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return None;
    };
    if !add_icon(hwnd, icon) {
        tracing::error!("tray: Shell_NotifyIcon failed");
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return None;
    }
    tracing::info!("system tray icon added");
    Some(hwnd)
}

fn pump() {
    let mut message = MSG::default();
    loop {
        // Positive means a message. 0 is WM_QUIT, and -1 is an error.
        let status = unsafe { GetMessageW(&mut message, None, 0, 0) }.0;
        if status <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            match lparam.0 as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => show_front_window(),
                WM_RBUTTONUP => show_menu(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        WM_COMMAND => {
            match wparam.0 & 0xffff {
                CMD_SHOW => show_front_window(),
                CMD_QUIT => close_windows(),
                _ => {}
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            remove_icon(hwnd);
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn load_icon(module: windows::Win32::Foundation::HMODULE) -> Option<HICON> {
    let handle = unsafe {
        LoadImageW(
            Some(module.into()),
            windows::core::PCWSTR(ICON_ID as usize as *const u16),
            IMAGE_ICON,
            0,
            0,
            LR_SHARED,
        )
        .ok()?
    };
    Some(HICON(handle.0))
}

fn add_icon(hwnd: HWND, icon: HICON) -> bool {
    let data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        szTip: wide_tip("RV"),
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &raw const data);
        Shell_NotifyIconW(NIM_ADD, &raw const data).as_bool()
    }
}

fn remove_icon(hwnd: HWND) {
    let data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &raw const data);
    }
}

fn wide_tip(text: &str) -> [u16; 128] {
    let mut tip = [0u16; 128];
    for (slot, unit) in tip[..127].iter_mut().zip(text.encode_utf16()) {
        *slot = unit;
    }
    tip
}

fn show_menu(owner: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        append(menu, MF_STRING, CMD_SHOW, windows::core::w!("Show RV"));
        append(menu, MF_SEPARATOR, 0, windows::core::PCWSTR::null());
        append(menu, MF_STRING, CMD_QUIT, windows::core::w!("Quit"));
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let _ = SetForegroundWindow(owner);
        let _ = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            cursor.x,
            cursor.y,
            None,
            owner,
            None,
        );
        // Lets the menu dismiss when the click lands outside it.
        let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
    }
}

fn append(
    menu: HMENU,
    flags: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS,
    id: usize,
    label: windows::core::PCWSTR,
) {
    unsafe {
        let _ = AppendMenuW(menu, flags, id, label);
    }
}

fn show_front_window() {
    let Some(hwnd) = app_windows().into_iter().next() else {
        return;
    };
    activate(hwnd);
}

/// The tray click is user input, but this thread does not own the foreground
/// queue, so `SetForegroundWindow` alone often only flashes the taskbar button.
fn activate(hwnd: HWND) {
    unsafe {
        let foreground = GetForegroundWindow();
        let our_thread = GetCurrentThreadId();
        let fg_thread = if foreground.is_invalid() {
            0
        } else {
            GetWindowThreadProcessId(foreground, None)
        };
        let attached = fg_thread != 0
            && fg_thread != our_thread
            && AttachThreadInput(fg_thread, our_thread, true).as_bool();
        let command = if IsIconic(hwnd).as_bool() {
            SW_RESTORE
        } else {
            SW_SHOW
        };
        let _ = ShowWindow(hwnd, command);
        let _ = SetForegroundWindow(hwnd);
        let _ = BringWindowToTop(hwnd);
        if attached {
            let _ = AttachThreadInput(fg_thread, our_thread, false);
        }
    }
}

fn close_windows() {
    for hwnd in app_windows() {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn app_windows() -> Vec<HWND> {
    let mut search = Search {
        pid: std::process::id(),
        hits: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(
            Some(collect_windows),
            LPARAM(&mut search as *mut Search as isize),
        );
    }
    search.hits
}

struct Search {
    pid: u32,
    hits: Vec<HWND>,
}

unsafe extern "system" fn collect_windows(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    let search = unsafe { &mut *(lparam.0 as *mut Search) };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == search.pid && window_class(hwnd) == "Zed::Window" {
        search.hits.push(hwnd);
    }
    TRUE
}

fn window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}
