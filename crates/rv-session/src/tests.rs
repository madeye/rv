#[path = "../examples/support/ard.rs"]
mod ard_server;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rv_core::{ConnectRequest, EncryptionMode, QualityPreset};

use crate::{SessionEvent, SessionHandle, coalesce_frames};

fn write_u16(s: &mut TcpStream, v: u16) {
    s.write_all(&v.to_be_bytes()).unwrap();
}

fn write_u32(s: &mut TcpStream, v: u32) {
    s.write_all(&v.to_be_bytes()).unwrap();
}

fn read_exact(s: &mut TcpStream, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf).unwrap();
    buf
}

/// RFB 3.8 handshake: None auth, `width`×`height` framebuffer named `name`.
fn rfb_handshake(sock: &mut TcpStream, width: u16, height: u16, name: &[u8]) {
    sock.write_all(b"RFB 003.008\n").unwrap();
    let _ver = read_exact(sock, 12);
    sock.write_all(&[1, 1]).unwrap(); // one type: None
    let _choice = read_exact(sock, 1);
    write_u32(sock, 0); // SecurityResult OK
    rfb_server_init(sock, width, height, name);
}

fn rfb_server_init(sock: &mut TcpStream, width: u16, height: u16, name: &[u8]) {
    rfb_server_init_expecting(sock, 1, width, height, name);
}

fn rfb_server_init_expecting(
    sock: &mut TcpStream,
    expected_client_init: u8,
    width: u16,
    height: u16,
    name: &[u8],
) {
    assert_eq!(
        read_exact(sock, 1),
        [expected_client_init],
        "unexpected ClientInit byte"
    );

    write_u16(sock, width);
    write_u16(sock, height);
    // Pixel format (ignored; client sends its own).
    sock.write_all(&[32, 24, 0, 1]).unwrap();
    sock.write_all(&255u16.to_be_bytes()).unwrap();
    sock.write_all(&255u16.to_be_bytes()).unwrap();
    sock.write_all(&255u16.to_be_bytes()).unwrap();
    sock.write_all(&[16, 8, 0, 0, 0, 0]).unwrap();
    write_u32(sock, name.len() as u32);
    sock.write_all(name).unwrap();
}

/// Minimal RFB 3.8 server: None auth, 8×8 Raw framebuffer, then echo input.
fn mock_rfb_server(mut sock: TcpStream) {
    rfb_handshake(&mut sock, 8, 8, b"test");
    mock_rfb_messages(sock);
}

fn mock_rfb_messages(mut sock: TcpStream) -> bool {
    let mut saw_pointer = false;
    let mut saw_key = false;
    let mut sent_frame = false;
    sock.set_read_timeout(Some(Duration::from_secs(3))).ok();

    loop {
        let mut typ = [0u8; 1];
        if sock.read_exact(&mut typ).is_err() {
            break;
        }
        match typ[0] {
            0 => {
                // SetPixelFormat
                let _ = read_exact(&mut sock, 3 + 16);
            }
            2 => {
                // SetEncodings
                let _ = read_exact(&mut sock, 1);
                let n = u16::from_be_bytes(read_exact(&mut sock, 2).try_into().unwrap());
                let _ = read_exact(&mut sock, n as usize * 4);
            }
            3 => {
                // FramebufferUpdateRequest
                let _ = read_exact(&mut sock, 9);
                if !sent_frame {
                    sock.write_all(&[0, 0]).unwrap(); // FramebufferUpdate + pad
                    write_u16(&mut sock, 1); // nrects
                    write_u16(&mut sock, 0);
                    write_u16(&mut sock, 0);
                    write_u16(&mut sock, 8);
                    write_u16(&mut sock, 8);
                    write_u32(&mut sock, 0); // Raw
                    let mut pixels = Vec::with_capacity(8 * 8 * 4);
                    for _ in 0..64 {
                        pixels.extend_from_slice(&[0, 80, 200, 255]); // BGRA
                    }
                    sock.write_all(&pixels).unwrap();
                    sent_frame = true;
                }
            }
            4 => {
                // KeyEvent
                let _ = read_exact(&mut sock, 7);
                saw_key = true;
            }
            5 => {
                // PointerEvent
                let _ = read_exact(&mut sock, 5);
                saw_pointer = true;
            }
            6 => {
                let _ = read_exact(&mut sock, 3);
                let len = u32::from_be_bytes(read_exact(&mut sock, 4).try_into().unwrap());
                let _ = read_exact(&mut sock, len as usize);
            }
            0x0b | 0x15 => {
                let _ = read_exact(&mut sock, 7);
            }
            0x21 => {
                let _ = read_exact(&mut sock, 1);
                let len = u16::from_be_bytes(read_exact(&mut sock, 2).try_into().unwrap());
                let _ = read_exact(&mut sock, usize::from(len));
            }
            _ => break,
        }
        if sent_frame && saw_pointer && saw_key {
            break;
        }
    }
    sent_frame && saw_pointer && saw_key
}

fn wait_for(
    handle: &SessionHandle,
    timeout: Duration,
    pred: impl Fn(&SessionEvent) -> bool,
) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        for ev in handle.drain() {
            if pred(&ev) {
                return true;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

fn request_for(port: u16) -> ConnectRequest {
    ConnectRequest {
        connection_id: None,
        name: "mock".into(),
        host: "127.0.0.1".into(),
        port,
        username: None,
        password: None,
        encryption: EncryptionMode::Off,
        quality: QualityPreset::Fast,
        view_only: false,
        shared: true,
    }
}

#[test]
fn handshake_frame_and_input() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        mock_rfb_server(sock);
    });

    let handle = SessionHandle::spawn(request_for(addr.port()));

    assert!(
        wait_for(&handle, Duration::from_secs(5), |e| matches!(
            e,
            SessionEvent::Connected {
                width: 8,
                height: 8,
                ..
            } | SessionEvent::FrameReady { .. }
        )),
        "expected connected/frame event"
    );
    assert!(
        wait_for(&handle, Duration::from_secs(3), |e| {
            matches!(e, SessionEvent::FrameReady { .. })
        }) || handle.framebuffer.lock().unwrap().width == 8,
        "expected a framebuffer"
    );

    {
        let fb = handle.framebuffer.lock().unwrap();
        assert_eq!(fb.width, 8);
        assert_eq!(fb.height, 8);
        assert_eq!(&fb.pixels[0..4], &[0, 80, 200, 255]);
    }

    handle.pointer(1, 1, 1);
    handle.key(0xff0d, true);
    handle.key(0xff0d, false);

    thread::sleep(Duration::from_millis(200));
    handle.close();
    drop(handle);
    let _ = server.join();
}

/// Regression: a busy desktop produces one `FrameReady` per rectangle. The UI
/// rebuilt its image for every one of them, stalling the thread that also
/// delivers key events; the late key-up made the remote auto-repeat the key.
#[test]
fn drain_collapses_frame_events_to_newest_generation() {
    let mut events = vec![
        SessionEvent::Status("a".into()),
        SessionEvent::FrameReady { generation: 1 },
        SessionEvent::FrameReady { generation: 2 },
        SessionEvent::Bell,
        SessionEvent::FrameReady { generation: 3 },
        SessionEvent::Clipboard("x".into()),
    ];
    coalesce_frames(&mut events);
    assert!(
        matches!(
            events.as_slice(),
            [
                SessionEvent::Status(_),
                SessionEvent::Bell,
                SessionEvent::FrameReady { generation: 3 },
                SessionEvent::Clipboard(_),
            ]
        ),
        "unexpected events: {events:?}"
    );

    let mut none = vec![SessionEvent::Bell, SessionEvent::Disconnected];
    coalesce_frames(&mut none);
    assert!(matches!(
        none.as_slice(),
        [SessionEvent::Bell, SessionEvent::Disconnected]
    ));

    let mut single = vec![SessionEvent::FrameReady { generation: 7 }];
    coalesce_frames(&mut single);
    assert!(matches!(
        single.as_slice(),
        [SessionEvent::FrameReady { generation: 7 }]
    ));
}

/// Server that floods the client with tiny Raw rectangles as fast as the
/// socket accepts them, while reporting every KeyEvent it reads on `keys`.
fn flooding_rfb_server(mut sock: TcpStream, keys: mpsc::Sender<(u32, bool)>) {
    const RECTS_PER_UPDATE: u16 = 256;
    rfb_handshake(&mut sock, 64, 64, b"flood");

    let mut writer = sock.try_clone().unwrap();
    let flood = thread::spawn(move || {
        // One update = RECTS_PER_UPDATE 1×1 Raw rects (16 bytes each).
        let mut update = vec![0u8, 0];
        update.extend_from_slice(&RECTS_PER_UPDATE.to_be_bytes());
        for i in 0..RECTS_PER_UPDATE {
            update.extend_from_slice(&(i % 64).to_be_bytes());
            update.extend_from_slice(&(i / 64).to_be_bytes());
            update.extend_from_slice(&1u16.to_be_bytes());
            update.extend_from_slice(&1u16.to_be_bytes());
            update.extend_from_slice(&0u32.to_be_bytes());
            update.extend_from_slice(&[200, 30, 30, 255]);
        }
        while writer.write_all(&update).is_ok() {}
    });

    sock.set_read_timeout(Some(Duration::from_secs(10))).ok();
    loop {
        let mut typ = [0u8; 1];
        if sock.read_exact(&mut typ).is_err() {
            break;
        }
        match typ[0] {
            0 => {
                let _ = read_exact(&mut sock, 3 + 16);
            }
            2 => {
                let _ = read_exact(&mut sock, 1);
                let n = u16::from_be_bytes(read_exact(&mut sock, 2).try_into().unwrap());
                let _ = read_exact(&mut sock, n as usize * 4);
            }
            3 => {
                let _ = read_exact(&mut sock, 9);
            }
            4 => {
                let b = read_exact(&mut sock, 7);
                let keysym = u32::from_be_bytes(b[3..7].try_into().unwrap());
                if keys.send((keysym, b[0] == 1)).is_err() {
                    break;
                }
            }
            5 => {
                let _ = read_exact(&mut sock, 5);
            }
            6 => {
                let _ = read_exact(&mut sock, 3);
                let len = u32::from_be_bytes(read_exact(&mut sock, 4).try_into().unwrap());
                let _ = read_exact(&mut sock, len as usize);
            }
            0x0b | 0x15 => {
                let _ = read_exact(&mut sock, 7);
            }
            0x21 => {
                let _ = read_exact(&mut sock, 1);
                let len = u16::from_be_bytes(read_exact(&mut sock, 2).try_into().unwrap());
                let _ = read_exact(&mut sock, usize::from(len));
            }
            _ => break,
        }
    }
    let _ = sock.shutdown(std::net::Shutdown::Both);
    let _ = flood.join();
}

/// Regression for one keystroke typing a whole row of characters.
///
/// A streaming server delivers hundreds of rectangles per second. The UI used
/// to rebuild its image once per rectangle, stalling the thread that also
/// delivers key events; the delayed key-up made the remote auto-repeat the
/// key. Two guarantees keep that from coming back: `drain()` reports at most
/// one frame per call however many rectangles arrived, and input reaches the
/// server promptly while the flood is in progress.
#[test]
fn key_events_are_not_starved_by_frame_updates() {
    const KEY_TIMEOUT: Duration = Duration::from_millis(500);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (keys_tx, keys_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        flooding_rfb_server(sock, keys_tx);
    });

    let handle = SessionHandle::spawn(request_for(addr.port()));
    assert!(
        wait_for(&handle, Duration::from_secs(5), |e| matches!(
            e,
            SessionEvent::FrameReady { .. }
        )),
        "expected frames from the flooding server"
    );
    // Let the backlog of decoded rectangles build up before typing. The
    // generation is sampled around the pause, not around `drain()` alone: the
    // decoder runs on its own thread and may not be scheduled during the few
    // microseconds a drain takes.
    let before = handle.framebuffer.lock().unwrap().generation;
    thread::sleep(Duration::from_millis(300));

    let events = handle.drain();
    let after = handle.framebuffer.lock().unwrap().generation;
    assert!(
        after - before > 1,
        "expected many rectangles during the pause, generation {before} -> {after}"
    );
    let frames = events
        .iter()
        .filter(|e| matches!(e, SessionEvent::FrameReady { .. }))
        .count();
    assert!(
        frames <= 1,
        "drain() must report at most one frame per call, got {frames}"
    );

    for round in 0..3 {
        let keysym = u32::from(b'a') + round;
        let pressed = Instant::now();
        handle.key(keysym, true);
        handle.key(keysym, false);
        for expect_down in [true, false] {
            let got = keys_rx
                .recv_timeout(KEY_TIMEOUT)
                .unwrap_or_else(|_| panic!("key event {round} lost behind frame updates"));
            assert_eq!(got, (keysym, expect_down));
        }
        let latency = pressed.elapsed();
        assert!(
            latency < KEY_TIMEOUT,
            "key round {round} took {latency:?} to reach the server"
        );
        thread::sleep(Duration::from_millis(100));
    }

    handle.close();
    drop(handle);
    let _ = server.join();
}

/// Exercises the complete ARD session handshake, framebuffer, and input.
/// The mock decrypts the credentials before sending a successful SecurityResult.
#[test]
fn ard_authentication_frame_and_input() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        ard_server::authenticate(&mut sock, "test-user", "test-password").unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        rfb_server_init_expecting(&mut sock, 0x81, 8, 8, b"ARD mock");
        assert!(
            mock_rfb_messages(sock),
            "expected framebuffer and both input types"
        );
    });
    let mut request = request_for(port);
    request.username = Some("test-user".into());
    request.password = Some("test-password".into());
    let handle = SessionHandle::spawn(request);
    assert!(
        wait_for(&handle, Duration::from_secs(5), |event| {
            if let SessionEvent::Error(error) = event {
                panic!("ARD connection failed: {error}");
            }
            matches!(event, SessionEvent::FrameReady { .. })
                && handle.framebuffer.lock().unwrap().pixels.get(..4) == Some(&[0, 80, 200, 255])
        }),
        "expected authenticated desktop frame"
    );
    {
        let fb = handle.framebuffer.lock().unwrap();
        assert_eq!((fb.width, fb.height), (8, 8));
        assert_eq!(&fb.pixels[..4], &[0, 80, 200, 255]);
    }
    handle.pointer(1, 1, 1);
    handle.key(0xff0d, true);
    handle.key(0xff0d, false);
    server.join().unwrap();
    handle.close();
}

fn assert_ard_rejected(username: Option<&str>, password: Option<&str>, expected: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sent_credentials = username.is_some() && password.is_some();
    let server = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let error = ard_server::authenticate(&mut sock, "test-user", "test-password").unwrap_err();
        if sent_credentials {
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            // A rejected login must never be followed by ClientInit.
            let mut byte = [0];
            match sock.read(&mut byte) {
                Ok(0) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
                    ) => {}
                result => panic!("unexpected traffic after failed authentication: {result:?}"),
            }
        } else {
            assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
        }
    });
    let mut request = request_for(port);
    request.username = username.map(str::to_owned);
    request.password = password.map(str::to_owned);
    let handle = SessionHandle::spawn(request);
    assert!(
        wait_for(&handle, Duration::from_secs(5), |event| {
            match event {
                SessionEvent::Connected { .. } | SessionEvent::FrameReady { .. } => {
                    panic!("unauthenticated session started")
                }
                SessionEvent::Error(error) => {
                    assert!(error.contains(expected), "unexpected error: {error}");
                    true
                }
                _ => false,
            }
        }),
        "expected authentication error"
    );
    server.join().unwrap();
    handle.close();
}

#[test]
fn ard_wrong_password_never_starts_session() {
    assert_ard_rejected(
        Some("test-user"),
        Some("wrong-password"),
        "Mac login was rejected",
    );
}

#[test]
fn ard_wrong_username_never_starts_session() {
    assert_ard_rejected(
        Some("wrong-user"),
        Some("test-password"),
        "Mac login was rejected",
    );
}

#[test]
fn ard_missing_credentials_explain_mac_login_requirement() {
    assert_ard_rejected(
        None,
        Some("test-password"),
        "Mac requires a username and password",
    );
    assert_ard_rejected(
        Some("test-user"),
        None,
        "Mac requires a username and password",
    );
}

/// End-to-end single-connection Mac ARD clipboard test: the listener accepts
/// exactly ONE TCP connection and verifies local->Mac `0x1f`, echo suppression,
/// `PasteboardDataNeeded` resend, and Mac->local `0x14 -> 0x0b -> 0x1f` UTF-8.
#[test]
fn ard_single_connection_bidirectional_clipboard() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        // Accept exactly one connection: clipboard must never dial a second socket.
        let (mut sock, _) = listener.accept().unwrap();
        ard_server::authenticate(&mut sock, "test-user", "test-password").unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        rfb_server_init_expecting(&mut sock, 0x81, 8, 8, b"ARD clip");

        let mut saw_viewer_info = false;
        let mut saw_auto_pasteboard = false;
        let mut received_clips: Vec<String> = Vec::new();
        let mut pointer_masks: Vec<u8> = Vec::new();
        let mut asked_resend = false;
        let mut sent_mac_changed = false;

        loop {
            let typ = read_exact(&mut sock, 1)[0];
            match typ {
                0 => {
                    let _ = read_exact(&mut sock, 3 + 16);
                }
                2 => {
                    let _ = read_exact(&mut sock, 1);
                    let n = u16::from_be_bytes(read_exact(&mut sock, 2).try_into().unwrap());
                    let _ = read_exact(&mut sock, n as usize * 4);
                }
                3 => {
                    let _ = read_exact(&mut sock, 9);
                    // Send one 8×8 Raw frame once so the session is ready.
                    sock.write_all(&[0, 0]).unwrap();
                    write_u16(&mut sock, 1);
                    write_u16(&mut sock, 0);
                    write_u16(&mut sock, 0);
                    write_u16(&mut sock, 8);
                    write_u16(&mut sock, 8);
                    write_u32(&mut sock, 0);
                    sock.write_all(&[0, 80, 200, 255].repeat(64)).unwrap();
                }
                5 => {
                    let body = read_exact(&mut sock, 5);
                    pointer_masks.push(body[0]);
                }
                0x21 => {
                    let _ = read_exact(&mut sock, 1);
                    let len = u16::from_be_bytes(read_exact(&mut sock, 2).try_into().unwrap());
                    let _ = read_exact(&mut sock, usize::from(len));
                    saw_viewer_info = true;
                }
                0x15 => {
                    let body = read_exact(&mut sock, 7);
                    assert_eq!(body[2], 1, "expected AutoPasteboard start");
                    saw_auto_pasteboard = true;
                }
                0x1f => {
                    let hdr = read_exact(&mut sock, 15);
                    let comp_len = u32::from_be_bytes(hdr[11..15].try_into().unwrap()) as usize;
                    let comp = read_exact(&mut sock, comp_len);
                    let mut full = hdr;
                    full.extend_from_slice(&comp);
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .build()
                        .unwrap();
                    let text = rt
                        .block_on(async {
                            let mut r: &[u8] = &full;
                            crate::apple::read_clipboard(&mut r).await.unwrap()
                        })
                        .expect("expected UTF-8 pasteboard");
                    received_clips.push(text);
                    if !asked_resend {
                        asked_resend = true;
                        // Ask client to resend via PasteboardDataNeeded (status 3).
                        sock.write_all(&[0x14, 0, 0, 4, 0, 0, 0, 3]).unwrap();
                        sock.flush().unwrap();
                    } else if !sent_mac_changed {
                        sent_mac_changed = true;
                        // Notify client that the Mac pasteboard changed (status 2).
                        sock.write_all(&[0x14, 0, 0, 4, 0, 0, 0, 2]).unwrap();
                        sock.flush().unwrap();
                    }
                }
                0x0b => {
                    let _ = read_exact(&mut sock, 7);
                    // Reply with Mac's new UTF-8 clipboard.
                    let frame = crate::apple::clipboard_send_text("来自 Mac 的中文").unwrap();
                    sock.write_all(&frame).unwrap();
                    sock.flush().unwrap();
                    break;
                }
                other => panic!("unexpected client message 0x{other:02x}"),
            }
        }
        assert!(saw_viewer_info);
        assert!(saw_auto_pasteboard);
        // RFB right (0x04) and middle (0x02) must be swapped on Apple 003.889.
        assert_eq!(pointer_masks, vec![0x02, 0x00, 0x04, 0x00]);
        assert_eq!(
            received_clips,
            vec![
                "本地剪贴板 — hello".to_string(),
                "本地剪贴板 — hello".to_string()
            ]
        );
    });

    let mut request = request_for(port);
    request.username = Some("test-user".into());
    request.password = Some("test-password".into());
    let handle = SessionHandle::spawn(request);
    assert!(
        wait_for(&handle, Duration::from_secs(5), |e| matches!(
            e,
            SessionEvent::FrameReady { .. }
        )),
        "expected initial ARD desktop frame"
    );

    handle.pointer(2, 3, 0x04); // right down
    handle.pointer(2, 3, 0x00); // right up
    handle.pointer(2, 3, 0x02); // middle down
    handle.pointer(2, 3, 0x00); // middle up
    handle.copy_text("本地剪贴板 — hello".into());
    assert!(
        wait_for(&handle, Duration::from_secs(5), |e| matches!(
            e,
            SessionEvent::Clipboard(text) if text == "来自 Mac 的中文"
        )),
        "expected Mac clipboard over the same connection"
    );
    server.join().unwrap();
    handle.close();
}

/// End-to-end VncAuth DES + standard Extended Clipboard round-trip over TCP.
#[test]
fn vnc_auth_and_extended_clipboard_round_trip() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        sock.write_all(b"RFB 003.008\n").unwrap();
        assert_eq!(read_exact(&mut sock, 12), b"RFB 003.008\n");
        sock.write_all(&[1, 2]).unwrap(); // VncAuth
        assert_eq!(read_exact(&mut sock, 1), [2]);
        let challenge = [0x42u8; 16];
        sock.write_all(&challenge).unwrap();
        let got = read_exact(&mut sock, 16);
        assert_eq!(got, crate::rfb::vnc_auth_response(&challenge, "s3cr3t"));
        write_u32(&mut sock, 0); // SecurityResult OK
        rfb_server_init(&mut sock, 4, 4, b"ext-clip");

        let mut saw_ext_enc = false;
        let mut sent_caps = false;
        loop {
            let typ = read_exact(&mut sock, 1)[0];
            match typ {
                0 => {
                    let _ = read_exact(&mut sock, 3 + 16);
                }
                2 => {
                    let _ = read_exact(&mut sock, 1);
                    let n = u16::from_be_bytes(read_exact(&mut sock, 2).try_into().unwrap());
                    for _ in 0..n {
                        let enc = i32::from_be_bytes(read_exact(&mut sock, 4).try_into().unwrap());
                        if enc == crate::Encoding::ExtendedClipboard.code() {
                            saw_ext_enc = true;
                        }
                    }
                    if !sent_caps {
                        sent_caps = true;
                        // Announce server Extended Clipboard CAPS (TEXT + CAPS/REQUEST/NOTIFY/PROVIDE).
                        let flags: u32 = (1 << 0) | (1 << 24) | (1 << 25) | (1 << 27) | (1 << 28);
                        sock.write_all(&[3, 0, 0, 0]).unwrap();
                        sock.write_all(&(-8i32).to_be_bytes()).unwrap();
                        sock.write_all(&flags.to_be_bytes()).unwrap();
                        sock.write_all(&0u32.to_be_bytes()).unwrap();
                        sock.flush().unwrap();
                    }
                }
                3 => {
                    let _ = read_exact(&mut sock, 9);
                    // Send a 4×4 Raw frame.
                    sock.write_all(&[0, 0]).unwrap();
                    write_u16(&mut sock, 1);
                    write_u16(&mut sock, 0);
                    write_u16(&mut sock, 0);
                    write_u16(&mut sock, 4);
                    write_u16(&mut sock, 4);
                    write_u32(&mut sock, 0);
                    sock.write_all(&[1, 2, 3, 255].repeat(16)).unwrap();
                    sock.flush().unwrap();
                }
                6 => {
                    let _ = read_exact(&mut sock, 3);
                    let raw_len = i32::from_be_bytes(read_exact(&mut sock, 4).try_into().unwrap());
                    assert!(raw_len < 0, "expected extended clipboard message");
                    let body = read_exact(&mut sock, raw_len.unsigned_abs() as usize);
                    let flags = u32::from_be_bytes(body[0..4].try_into().unwrap());
                    if flags & (1 << 27) != 0 {
                        // Client NOTIFY -> server sends REQUEST
                        sock.write_all(&[3, 0, 0, 0]).unwrap();
                        sock.write_all(&(-4i32).to_be_bytes()).unwrap();
                        sock.write_all(&((1u32 << 25) | 1).to_be_bytes()).unwrap();
                        sock.flush().unwrap();
                    } else if flags & (1 << 28) != 0 {
                        // Client PROVIDE -> verify via our own parser and finish
                        let mut full = vec![0u8, 0, 0];
                        full.extend_from_slice(&raw_len.to_be_bytes());
                        full.extend_from_slice(&body);
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .build()
                            .unwrap();
                        let got = rt.block_on(async {
                            let mut st = crate::clipboard::ClipboardState::new();
                            let mut r: &[u8] = &full;
                            st.read_server_cut_text(&mut r).await.unwrap()
                        });
                        assert_eq!(got, crate::clipboard::InboundCut::Text("hello 世界".into()));
                        break;
                    }
                }
                other => panic!("unexpected message {other}"),
            }
        }
        assert!(saw_ext_enc);
    });

    let mut request = request_for(port);
    request.password = Some("s3cr3t".into());
    let handle = SessionHandle::spawn(request);
    assert!(wait_for(&handle, Duration::from_secs(5), |e| matches!(
        e,
        SessionEvent::FrameReady { .. }
    )));
    // Wait briefly for CAPS exchange to settle, then send UTF-8 text.
    thread::sleep(Duration::from_millis(50));
    handle.copy_text("hello 世界".into());
    server.join().unwrap();
    handle.close();
}
