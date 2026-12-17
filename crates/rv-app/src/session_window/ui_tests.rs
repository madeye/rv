use super::{Phase, SessionOptions, SessionView};
use crate::actions::*;
use gpui::{
    AppContext, Bounds, ClipboardItem, Entity, EntityInputHandler as _, Modifiers, MouseButton,
    MouseExitEvent, Pixels, TestAppContext, VisualContext as _, VisualTestContext, point, px, size,
};
use rv_core::{ConnectRequest, ScaleMode};
use rv_session::{SessionCommand, SessionEvent, SessionHandle, SessionTestPeer};

fn setup(
    cx: &mut TestAppContext,
    view_only: bool,
) -> (Entity<SessionView>, &mut VisualTestContext, SessionTestPeer) {
    cx.update(|cx| {
        gpui_component::init(cx);
        crate::bind_keys(cx);
    });
    let mut connection = rv_core::Connection::new("Offscreen desktop", "example.test", 5900);
    connection.view_only = view_only;
    let request = ConnectRequest::from_connection(&connection, None);
    let (handle, peer) = SessionHandle::test_pair();
    handle.framebuffer.lock().unwrap().resize(800, 400);
    peer.events
        .send(SessionEvent::Connected {
            width: 800,
            height: 400,
        })
        .unwrap();
    peer.events
        .send(SessionEvent::FrameReady { generation: 1 })
        .unwrap();
    let mut entity = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            let mut view = SessionView::with_handle(
                request,
                "Offscreen desktop".into(),
                SessionOptions {
                    scale: ScaleMode::Fit,
                    pin_toolbar: true,
                    menu_key: "f8".into(),
                    hide_shots: true,
                    thumb_path: None,
                },
                handle,
                0,
                window,
                cx,
            );
            view.pump(cx);
            view
        });
        entity = Some(view.clone());
        gpui_component::Root::new(view, window, cx)
    });
    cx.simulate_resize(size(px(1000.), px(800.)));
    cx.update(|window, cx| {
        window.activate_window();
        window.draw(cx).clear(cx);
    });
    cx.run_until_parked();
    (entity.unwrap(), cx, peer)
}

fn picture(view: &Entity<SessionView>, cx: &VisualTestContext) -> Bounds<Pixels> {
    view.read_with(cx, |view, _| view.image_box.get())
}

fn hidden(view: &Entity<SessionView>, cx: &VisualTestContext) -> bool {
    view.read_with(cx, |view, _| view.local_cursor.is_hidden())
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let bounds = cx.debug_bounds(selector).expect("button must be rendered");
    assert!(bounds.size.width > px(0.) && bounds.size.height > px(0.));
    cx.simulate_mouse_move(bounds.center(), None, Modifiers::default());
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.run_until_parked();
}

fn commands(peer: &mut SessionTestPeer) -> Vec<SessionCommand> {
    let mut commands = vec![];
    while let Ok(command) = peer.commands.try_recv() {
        commands.push(command);
    }
    commands
}

fn typed_keys(peer: &mut SessionTestPeer) -> Vec<(u32, bool)> {
    commands(peer)
        .into_iter()
        .map(|command| {
            let SessionCommand::Key { keysym, down } = command else {
                panic!("unexpected command: {command:?}");
            };
            (keysym, down)
        })
        .collect()
}

/// The focused input handler receives committed or marked text from the
/// platform: `WM_CHAR` on Windows, `insertText:` on macOS.
fn deliver_text_input(view: &Entity<SessionView>, cx: &mut VisualTestContext, text: &str) {
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.replace_text_in_range(None, text, window, cx)
        });
    });
    cx.run_until_parked();
}

fn mark_composition(view: &Entity<SessionView>, cx: &mut VisualTestContext, text: &str) {
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.replace_and_mark_text_in_range(None, text, None, window, cx)
        });
    });
    cx.run_until_parked();
}

/// A real input method consumes the key, so the platform sends no text for it.
/// GPUI's typing helper feeds the character back instead, which would make a
/// composition look like committed text.
fn press_key(cx: &mut VisualTestContext, key: &'static str) {
    cx.simulate_event(gpui::KeyDownEvent {
        keystroke: gpui::Keystroke::parse(key).unwrap(),
        is_held: false,
        prefer_character_input: false,
    });
}

#[gpui::test]
fn offscreen_pointer_maps_to_framebuffer_and_releases_buttons(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, false);
    let center = picture(&view, cx).center();
    cx.simulate_mouse_move(center, None, Modifiers::default());
    cx.simulate_mouse_down(center, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(center, MouseButton::Left, Modifiers::default());
    let pointers: Vec<_> = commands(&mut peer)
        .into_iter()
        .map(|command| {
            let SessionCommand::Pointer { x, y, buttons } = command else {
                panic!("unexpected command: {command:?}");
            };
            (x, y, buttons)
        })
        .collect();
    assert_eq!(pointers, [(400, 200, 0), (400, 200, 1), (400, 200, 0)]);
    view.read_with(cx, |view, _| {
        assert_eq!(view.map_pointer(center), Some((400, 200)));
        assert_eq!(view.buttons, 0);
    });
    assert!(hidden(&view, cx));
}

#[gpui::test]
fn offscreen_letterbox_and_local_menu_restore_cursor(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, false);
    let bounds = picture(&view, cx);
    cx.simulate_mouse_move(bounds.center(), None, Modifiers::default());
    assert!(hidden(&view, cx));
    commands(&mut peer);
    cx.simulate_mouse_move(
        bounds.origin + point(px(2.), px(2.)),
        None,
        Modifiers::default(),
    );
    assert!(!hidden(&view, cx));
    assert!(commands(&mut peer).is_empty());
    cx.simulate_mouse_move(bounds.center(), None, Modifiers::default());
    cx.simulate_keystrokes("f8");
    view.read_with(cx, |view, _| assert!(view.show_menu));
    assert!(!hidden(&view, cx));
}

#[gpui::test]
fn offscreen_mouse_exit_and_focus_loss_survive_frame_redraw(cx: &mut TestAppContext) {
    let (view, cx, peer) = setup(cx, false);
    let center = picture(&view, cx).center();
    cx.simulate_mouse_move(center, None, Modifiers::default());
    assert!(hidden(&view, cx));
    cx.simulate_event(MouseExitEvent {
        position: center,
        pressed_button: None,
        modifiers: Modifiers::default(),
    });
    assert!(!hidden(&view, cx));
    peer.events
        .send(SessionEvent::FrameReady { generation: 2 })
        .unwrap();
    view.update(cx, |view, cx| view.pump(cx));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
    assert!(!hidden(&view, cx));
    cx.simulate_mouse_move(center, None, Modifiers::default());
    assert!(hidden(&view, cx));
    cx.deactivate_window();
    assert!(!hidden(&view, cx));
}

#[gpui::test]
fn offscreen_view_only_blocks_remote_input_and_keeps_cursor(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, true);
    let center = picture(&view, cx).center();
    cx.simulate_mouse_move(center, None, Modifiers::default());
    cx.simulate_click(center, Modifiers::default());
    cx.simulate_keystrokes("a");
    assert!(commands(&mut peer).is_empty());
    assert!(!hidden(&view, cx));
}

#[gpui::test]
fn offscreen_disconnect_restores_cursor_and_stops_pointer_input(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, false);
    let center = picture(&view, cx).center();
    cx.simulate_mouse_move(center, None, Modifiers::default());
    assert!(hidden(&view, cx));
    commands(&mut peer);
    peer.events.send(SessionEvent::Disconnected).unwrap();
    view.update(cx, |view, cx| view.pump(cx));
    cx.run_until_parked();
    cx.simulate_mouse_move(center, None, Modifiers::default());
    assert!(!hidden(&view, cx));
    assert!(commands(&mut peer).is_empty());
    view.read_with(cx, |view, _| assert_eq!(view.phase, Phase::Ended));
}

#[gpui::test]
fn offscreen_close_restores_cursor_and_closes_session(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, false);
    cx.simulate_mouse_move(picture(&view, cx).center(), None, Modifiers::default());
    assert!(hidden(&view, cx));
    commands(&mut peer);
    cx.dispatch_action(SessionClose);
    assert!(!hidden(&view, cx));
    assert!(matches!(
        peer.commands.try_recv(),
        Ok(SessionCommand::Close)
    ));
}

#[gpui::test]
fn offscreen_keyboard_forwards_pairs_and_consumes_menu_shortcuts(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, false);
    for key in ["a", "f8", "escape"] {
        cx.simulate_keystrokes(key);
        // GPUI's typing helper sends key-down only; release explicitly to
        // verify the remote cannot be left with a stuck key.
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse(key).unwrap(),
        });
    }
    let keys: Vec<_> = commands(&mut peer)
        .into_iter()
        .map(|command| {
            let SessionCommand::Key { keysym, down } = command else {
                panic!("unexpected command: {command:?}");
            };
            (keysym, down)
        })
        .collect();
    assert_eq!(keys, [(u32::from(b'a'), true), (u32::from(b'a'), false)]);
    view.read_with(cx, |view, _| assert!(!view.show_menu));
}

#[gpui::test]
fn offscreen_sending_clipboard_forwards_text_that_is_not_latin1(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, false);
    let _ = commands(&mut peer);
    cx.write_to_clipboard(ClipboardItem::new_string("你好 café".into()));
    click(cx, "send-clipboard");
    let copied: Vec<_> = commands(&mut peer)
        .into_iter()
        .filter_map(|command| match command {
            SessionCommand::CopyText(text) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(copied, ["你好 café".to_string()]);
    view.read_with(cx, |view, _| {
        assert_eq!(view.status.as_ref(), "Clipboard sent")
    });
}

#[gpui::test]
fn offscreen_empty_clipboard_does_not_send(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, false);
    let _ = commands(&mut peer);
    view.update(cx, |view, cx| view.send_clipboard(cx));
    assert!(commands(&mut peer).is_empty());
    view.read_with(cx, |view, _| {
        assert_eq!(view.status.as_ref(), "Clipboard is empty");
    });
}

#[gpui::test]
fn offscreen_composing_keys_stay_local_until_the_commit(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, false);
    let _ = commands(&mut peer);
    press_key(cx, "a");
    cx.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse("a").unwrap(),
    });
    assert_eq!(
        typed_keys(&mut peer),
        [(u32::from(b'a'), true), (u32::from(b'a'), false)],
        "a plain key must reach the remote"
    );
    mark_composition(&view, cx, "ni");
    press_key(cx, "a");
    assert!(
        commands(&mut peer).is_empty(),
        "pinyin must not be typed on the remote"
    );
    deliver_text_input(&view, cx, "你好");
    let ni = rv_core::keysym_for_codepoint('你' as u32);
    let hao = rv_core::keysym_for_codepoint('好' as u32);
    assert_eq!(
        typed_keys(&mut peer),
        [(ni, true), (ni, false), (hao, true), (hao, false)]
    );
}

#[gpui::test]
fn offscreen_platform_text_is_typed_as_keysyms(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, false);
    let _ = commands(&mut peer);
    deliver_text_input(&view, cx, "é");
    assert_eq!(typed_keys(&mut peer), [(0xE9, true), (0xE9, false)]);
}

#[gpui::test]
fn offscreen_losing_window_activation_clears_the_composition(cx: &mut TestAppContext) {
    let (view, cx, _) = setup(cx, false);
    mark_composition(&view, cx, "ni");
    cx.deactivate_window();
    view.read_with(cx, |view, _| assert!(view.ime_marked.is_none()));
}

#[gpui::test]
fn offscreen_a_view_only_session_does_not_type_committed_text(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, true);
    let _ = commands(&mut peer);
    deliver_text_input(&view, cx, "你好");
    assert!(commands(&mut peer).is_empty());
}

#[gpui::test]
fn offscreen_a_dead_session_window_does_not_stick_the_machine(cx: &mut TestAppContext) {
    let (view, cx, _peer) = setup(cx, false);
    let key = super::SessionKey::new("example.test", 5900);
    view.update(cx, |view, cx| {
        let id = super::reserve_slot(&key);
        view.slot_id = id;
        super::attach_view(&key, id, cx.entity().downgrade());
        let bogus = gpui::WindowHandle::<SessionView>::new(gpui::WindowId::from(u64::MAX)).into();
        super::publish(&key, id, bogus);
    });
    cx.update(|_, app| {
        assert!(super::activate_existing("example.test", 5900, app).is_none());
    });
    super::SESSIONS.with(|slots| {
        assert!(
            !slots.borrow().contains_key(&key),
            "a dead window must clear the stale slot"
        );
    });
}

#[gpui::test]
fn offscreen_closing_session_window_drops_view_and_releases_slot(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, false);
    let _ = commands(&mut peer);
    let key = super::SessionKey::new("example.test", 5900);
    let window = cx.window_handle();
    let weak = view.downgrade();
    view.update(cx, |view, cx| {
        let id = super::reserve_slot(&key);
        view.slot_id = id;
        super::attach_view(&key, id, cx.entity().downgrade());
        super::publish(&key, id, window);
    });
    drop(view);
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    assert!(
        weak.upgrade().is_none(),
        "the session registry must not keep a closed SessionView alive"
    );
    super::SESSIONS.with(|slots| {
        assert!(
            !slots.borrow().contains_key(&key),
            "dropping SessionView must release its registry slot"
        );
    });
    assert!(
        commands(&mut peer)
            .iter()
            .any(|cmd| matches!(cmd, SessionCommand::Close)),
        "closing the window must shut down the RFB worker"
    );
}

#[gpui::test]
fn offscreen_reopening_an_ended_session_refreshes_request_and_reconnects(cx: &mut TestAppContext) {
    let (view, cx, _peer) = setup(cx, false);
    let key = super::SessionKey::new("example.test", 5900);
    let window = cx.window_handle();
    view.update(cx, |view, cx| {
        view.phase = Phase::Ended;
        let id = super::reserve_slot(&key);
        view.slot_id = id;
        super::attach_view(&key, id, cx.entity().downgrade());
        super::publish(&key, id, window);
    });
    // `activate_existing` must let the caller reload fresh credentials before
    // reconnecting an ended session.
    cx.cx.update(|app| {
        assert!(super::activate_existing("example.test", 5900, app).is_none());
    });
    let dir = tempfile::tempdir().unwrap();
    let ab = rv_core::AddressBook::load(rv_core::StorePaths::in_dir(dir.path().into())).unwrap();
    let book = cx.update(|window, cx| {
        cx.new(|cx| crate::app::AddressBookApp::with_book(ab, false, "Ready".into(), window, cx))
    });
    let mut updated = rv_core::Connection::new("Renamed desktop", "example.test", 5900);
    updated.username = Some("new-user".into());
    let req = ConnectRequest::from_connection(&updated, Some("new-secret".into()));
    let outcome = cx.cx.update(|app| {
        super::open(
            req,
            "Renamed desktop".into(),
            SessionOptions {
                scale: ScaleMode::Fit,
                pin_toolbar: true,
                menu_key: "f9".into(),
                hide_shots: true,
                thumb_path: None,
            },
            book,
            app,
        )
    });
    assert!(matches!(outcome, super::OpenResult::Reconnecting));
    view.read_with(cx, |view, _| {
        assert_eq!(view.phase, Phase::Connecting);
        assert_eq!(view.title.as_ref(), "Renamed desktop");
        assert_eq!(view.req.username.as_deref(), Some("new-user"));
        assert_eq!(view.req.password.as_deref(), Some("new-secret"));
        assert_eq!(view.menu_key.as_str(), "f9");
    });
    // Clean up the slot before `setup`'s test context exits.
    view.update(cx, |view, _| {
        super::release(&key, view.slot_id);
        view.slot_id = 0;
    });
}

#[gpui::test]
fn offscreen_tab_is_forwarded_to_remote_instead_of_focusing_toolbar(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, false);
    let _ = commands(&mut peer);
    for key in ["tab", "shift-tab"] {
        cx.simulate_keystrokes(key);
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse(key).unwrap(),
        });
    }
    assert_eq!(
        typed_keys(&mut peer),
        [
            (rv_core::XK_TAB, true),
            (rv_core::XK_TAB, false),
            (rv_core::XK_TAB, true),
            (rv_core::XK_TAB, false),
        ],
        "Tab and Shift+Tab must reach the remote session instead of moving focus to toolbar controls"
    );
    let still_focused = cx.update(|window, cx| view.read(cx).focus.is_focused(window));
    assert!(still_focused, "SessionView must keep focus after Tab");
}

#[gpui::test]
fn offscreen_copy_and_paste_buttons_adapt_to_remote_platform(cx: &mut TestAppContext) {
    let (view, cx, mut peer) = setup(cx, false);
    let _ = commands(&mut peer);

    // Standard RFB remote -> Ctrl+C / Ctrl+V
    click(cx, "remote-copy");
    assert_eq!(
        typed_keys(&mut peer),
        [
            (rv_core::XK_CONTROL_L, true),
            (u32::from(b'c'), true),
            (u32::from(b'c'), false),
            (rv_core::XK_CONTROL_L, false),
        ]
    );

    cx.write_to_clipboard(ClipboardItem::new_string("paste-me".into()));
    click(cx, "remote-paste");
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(120));
    cx.run_until_parked();
    assert_eq!(
        commands(&mut peer),
        [
            SessionCommand::CopyText("paste-me".into()),
            SessionCommand::Key {
                keysym: rv_core::XK_CONTROL_L,
                down: true,
            },
            SessionCommand::Key {
                keysym: u32::from(b'v'),
                down: true,
            },
            SessionCommand::Key {
                keysym: u32::from(b'v'),
                down: false,
            },
            SessionCommand::Key {
                keysym: rv_core::XK_CONTROL_L,
                down: false,
            },
        ]
    );

    // Mac remote (RFB 003.889) -> Cmd+C / Cmd+V
    peer.events.send(SessionEvent::RemoteApple).unwrap();
    view.update(cx, |view, cx| view.pump(cx));
    cx.run_until_parked();

    click(cx, "remote-copy");
    assert_eq!(
        typed_keys(&mut peer),
        [
            (rv_core::XK_SUPER_L, true),
            (u32::from(b'c'), true),
            (u32::from(b'c'), false),
            (rv_core::XK_SUPER_L, false),
        ]
    );

    click(cx, "remote-paste");
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(120));
    cx.run_until_parked();
    assert_eq!(
        commands(&mut peer),
        [
            SessionCommand::CopyText("paste-me".into()),
            SessionCommand::Key {
                keysym: rv_core::XK_SUPER_L,
                down: true,
            },
            SessionCommand::Key {
                keysym: u32::from(b'v'),
                down: true,
            },
            SessionCommand::Key {
                keysym: u32::from(b'v'),
                down: false,
            },
            SessionCommand::Key {
                keysym: rv_core::XK_SUPER_L,
                down: false,
            },
        ]
    );

    // Clicking toolbar buttons must return focus to the session view.
    let still_focused = cx.update(|window, cx| view.read(cx).focus.is_focused(window));
    assert!(still_focused);
}
