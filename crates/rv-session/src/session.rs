use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rv_core::{ConnectRequest, EncryptionMode};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::SessionError;
use crate::apple::{self, MiscStatus};
use crate::clipboard::{ClipboardState, InboundCut};
use crate::codec::{DecoderState, RectOutcome, decode_rect};
use crate::compositor::Framebuffer;
use crate::encodings::encodings_for;
use crate::rfb::{self, Encoding, Rect};
use crate::vencrypt::{self, RfbTransport, VencryptAuth};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Shortest interval between incremental update requests once the previous
/// one has been answered.
const REFRESH_EVERY: Duration = Duration::from_millis(16);
/// Fallback keepalive when a server drops an in-flight update request (for
/// example across macOS lock screen or display wake).
const REFRESH_KEEPALIVE: Duration = Duration::from_secs(2);
/// Flush queued input commands at least this often during a large
/// `FramebufferUpdate` so key-ups never wait behind hundreds of rectangles.
const INPUT_DRAIN_RECT_STRIDE: u16 = 16;

#[derive(Debug, Clone)]
pub enum SessionEvent {
    Status(String),
    RemoteApple,
    Connected { width: u16, height: u16 },
    FrameReady { generation: u64 },
    Clipboard(String),
    Bell,
    Error(String),
    Disconnected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommand {
    Pointer { x: u16, y: u16, buttons: u8 },
    Key { keysym: u32, down: bool },
    CopyText(String),
    Close,
}

pub struct SessionHandle {
    pub framebuffer: Arc<Mutex<Framebuffer>>,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<SessionCommand>,
    event_rx: Mutex<mpsc::Receiver<SessionEvent>>,
    thread: Option<thread::JoinHandle<()>>,
}

/// In-memory peer for UI tests; no socket or worker thread is created.
#[cfg(feature = "test-support")]
pub struct SessionTestPeer {
    pub commands: tokio::sync::mpsc::UnboundedReceiver<SessionCommand>,
    pub events: mpsc::Sender<SessionEvent>,
}

impl SessionHandle {
    #[cfg(feature = "test-support")]
    pub fn test_pair() -> (Self, SessionTestPeer) {
        let (cmd_tx, commands) = tokio::sync::mpsc::unbounded_channel();
        let (events, event_rx) = mpsc::channel();
        (
            Self {
                framebuffer: Arc::new(Mutex::new(Framebuffer::default())),
                cmd_tx,
                event_rx: Mutex::new(event_rx),
                thread: None,
            },
            SessionTestPeer { commands, events },
        )
    }

    pub fn spawn(request: ConnectRequest) -> Self {
        let framebuffer = Arc::new(Mutex::new(Framebuffer::default()));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::channel();
        let fb = framebuffer.clone();
        let thread = thread::Builder::new()
            .name("rv-vnc".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                rt.block_on(run(request, fb, cmd_rx, event_tx));
            })
            .expect("spawn vnc thread");
        Self {
            framebuffer,
            cmd_tx,
            event_rx: Mutex::new(event_rx),
            thread: Some(thread),
        }
    }

    pub fn send(&self, cmd: SessionCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn try_recv(&self) -> Option<SessionEvent> {
        self.event_rx.lock().ok()?.try_recv().ok()
    }

    /// Events since the last call.
    ///
    /// Frame notifications are collapsed to the newest generation (see
    /// [`coalesce_frames`]): pixels live in `framebuffer`, so one notification
    /// per drain is all a renderer needs, no matter how many rectangles the
    /// server sent.
    pub fn drain(&self) -> Vec<SessionEvent> {
        let mut out = Vec::new();
        while let Some(e) = self.try_recv() {
            out.push(e);
        }
        coalesce_frames(&mut out);
        out
    }

    pub fn pointer(&self, x: u16, y: u16, buttons: u8) {
        self.send(SessionCommand::Pointer { x, y, buttons });
    }

    pub fn key(&self, keysym: u32, down: bool) {
        self.send(SessionCommand::Key { keysym, down });
    }

    pub fn copy_text(&self, text: String) {
        self.send(SessionCommand::CopyText(text));
    }

    pub fn close(&self) {
        self.send(SessionCommand::Close);
    }
}

/// Collapse every `FrameReady` in `events` into a single one carrying the
/// newest generation, at the position of the last frame event. Every other
/// event keeps its relative order.
pub fn coalesce_frames(events: &mut Vec<SessionEvent>) {
    let mut newest: Option<u64> = None;
    let mut last = None;
    for (i, e) in events.iter().enumerate() {
        if let SessionEvent::FrameReady { generation } = e {
            newest = Some(newest.map_or(*generation, |n| n.max(*generation)));
            last = Some(i);
        }
    }
    let (Some(generation), Some(last)) = (newest, last) else {
        return;
    };
    let mut index = 0;
    events.retain(|e| {
        let keep = !matches!(e, SessionEvent::FrameReady { .. }) || index == last;
        index += 1;
        keep
    });
    if let Some(SessionEvent::FrameReady { generation: g }) = events
        .iter_mut()
        .find(|e| matches!(e, SessionEvent::FrameReady { .. }))
    {
        *g = generation;
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        // Ask the session to stop but never block the caller: this runs on the
        // UI thread when a window closes, and the worker may be mid-handshake.
        // The worker notices the closed command channel and exits on its own.
        self.close();
        drop(self.thread.take());
    }
}

async fn run(
    request: ConnectRequest,
    fb: Arc<Mutex<Framebuffer>>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<SessionCommand>,
    event_tx: mpsc::Sender<SessionEvent>,
) {
    let _ = event_tx.send(SessionEvent::Status(format!(
        "Connecting to {}:{}…",
        request.host, request.port
    )));

    match connect_and_loop(request, fb, &mut cmd_rx, &event_tx).await {
        Ok(()) => {
            let _ = event_tx.send(SessionEvent::Disconnected);
        }
        Err(e) => {
            let _ = event_tx.send(SessionEvent::Error(e.to_string()));
            let _ = event_tx.send(SessionEvent::Disconnected);
        }
    }
}

async fn connect_and_loop(
    request: ConnectRequest,
    fb: Arc<Mutex<Framebuffer>>,
    cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionCommand>,
    event_tx: &mpsc::Sender<SessionEvent>,
) -> Result<(), SessionError> {
    let send = |e: SessionEvent| {
        let _ = event_tx.send(e);
    };
    // A close request (window closed, handle dropped) must interrupt the
    // handshake too, not just the running session; otherwise a server that
    // never answers keeps the worker alive for the whole connect timeout.
    let established = tokio::select! {
        result = connect(&request, &send) => result?,
        _ = wait_for_close(cmd_rx) => return Ok(()),
    };
    session_loop(established, fb, cmd_rx, &send).await
}

/// Resolves once the UI asks to close (or drops the handle). Input queued
/// before the session exists has nothing to go to and is discarded.
async fn wait_for_close(cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionCommand>) {
    loop {
        match cmd_rx.recv().await {
            Some(SessionCommand::Close) | None => return,
            Some(_) => {}
        }
    }
}

async fn dial(addr: &str) -> Result<TcpStream, SessionError> {
    let tcp = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| SessionError::Timeout)?
        .map_err(|e| SessionError::msg(format!("cannot connect to {addr}: {e}")))?;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

/// Which transport to use given what the server offers and what the user asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    Plain,
    Ard,
    VeNCrypt,
}

fn choose_transport(
    mode: EncryptionMode,
    types: &[u8],
    has_username: bool,
) -> Result<Transport, SessionError> {
    let plain_ok = types
        .iter()
        .any(|t| matches!(*t, vencrypt::SEC_NONE | vencrypt::SEC_VNC_AUTH));
    let ard_ok = types.contains(&crate::ard::SECURITY_TYPE);
    let vencrypt_ok = types.contains(&vencrypt::VENCRYPT_SECURITY_TYPE);
    let offered = || {
        types
            .iter()
            .map(|t| vencrypt::security_type_name(*t))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match mode {
        EncryptionMode::Always if vencrypt_ok => Ok(Transport::VeNCrypt),
        EncryptionMode::Always => Err(SessionError::msg(format!(
            "server does not offer VeNCrypt (offers: {}); set Encryption to Let server choose to connect unencrypted",
            offered()
        ))),
        EncryptionMode::PreferOn if vencrypt_ok => Ok(Transport::VeNCrypt),
        EncryptionMode::LetServerChoose if vencrypt_ok && !plain_ok => Ok(Transport::VeNCrypt),
        _ if ard_ok && (has_username || !plain_ok) => Ok(Transport::Ard),
        _ if plain_ok => Ok(Transport::Plain),
        EncryptionMode::Off if vencrypt_ok => Err(SessionError::msg(format!(
            "server requires encryption (offers: {}); set Encryption to Let server choose",
            offered()
        ))),
        _ => Err(SessionError::msg(format!(
            "no supported security type (server offers: {}; RV supports None, VncAuth, ARD, VeNCrypt)",
            offered()
        ))),
    }
}

struct Established {
    transport: RfbTransport,
    width: u16,
    height: u16,
    /// `true` when the server greeted with `RFB 003.889\n` (macOS Screen Sharing).
    is_apple_server: bool,
    /// `true` when we echoed `RFB 003.889\n` to Apple Screen Sharing (so
    /// pointer button bits 1/2 are swapped and Apple aux frames may arrive).
    apple_wire: bool,
    /// `true` when connected over RFB 003.889 + ARD with `ClientInit 0x81`,
    /// enabling single-connection `ViewerInfo` / `AutoPasteboard` / `0x1f`
    /// bidirectional clipboard exchange.
    apple_enhanced: bool,
}

async fn connect(
    request: &ConnectRequest,
    send: &impl Fn(SessionEvent),
) -> Result<Established, SessionError> {
    let addr = format!("{}:{}", request.host, request.port);
    let mut tcp = dial(&addr).await?;
    let banner = timeout(CONNECT_TIMEOUT, vencrypt::read_banner(&mut tcp))
        .await
        .map_err(|_| SessionError::Timeout)??;
    let password = request.password.as_deref().unwrap_or_default();
    let has_username = request.username.as_ref().is_some_and(|u| !u.is_empty());
    let is_apple_banner = banner == *rfb::RFB_VERSION_ARD;
    // Echo 003.889 to Apple Screen Sharing when using Mac login (ARD) so its
    // extended pasteboard messages are available on this connection. Legacy
    // VncAuth without a username stays on plain RFB 3.8.
    let apple_wire =
        is_apple_banner && has_username && request.encryption != EncryptionMode::Always;
    let client_version = if apple_wire {
        rfb::RFB_VERSION_ARD
    } else {
        rfb::RFB_VERSION_38
    };
    let types = timeout(
        CONNECT_TIMEOUT,
        vencrypt::exchange_version_and_read_types(&mut tcp, client_version),
    )
    .await
    .map_err(|_| SessionError::Timeout)??;

    let (mut transport, apple_enhanced) =
        match choose_transport(request.encryption, &types, has_username)? {
            Transport::Plain => {
                let has_none = types.contains(&vencrypt::SEC_NONE);
                let has_vnc = types.contains(&vencrypt::SEC_VNC_AUTH);
                let use_vnc = has_vnc && (!has_none || !password.is_empty());
                let sec = if use_vnc {
                    vencrypt::SEC_VNC_AUTH
                } else {
                    vencrypt::SEC_NONE
                };
                tcp.write_all(&[sec]).await.map_err(SessionError::from_io)?;
                tcp.flush().await.map_err(SessionError::from_io)?;
                let mut t = RfbTransport::Plain(tcp);
                timeout(CONNECT_TIMEOUT, async {
                    if use_vnc {
                        rfb::vnc_auth_handshake(&mut t, password).await
                    } else {
                        rfb::read_security_result(&mut t).await
                    }
                })
                .await
                .map_err(|_| SessionError::Timeout)??;
                (t, false)
            }
            Transport::Ard => {
                send(SessionEvent::Status(
                    "Authenticating with Mac login…".into(),
                ));
                timeout(
                    CONNECT_TIMEOUT,
                    crate::ard::handshake(
                        &mut tcp,
                        request.username.as_deref(),
                        request.password.as_deref(),
                    ),
                )
                .await
                .map_err(|_| SessionError::Timeout)??;
                (RfbTransport::Plain(tcp), is_apple_banner)
            }
            Transport::VeNCrypt => {
                send(SessionEvent::Status("Negotiating VeNCrypt…".into()));
                let (mut t, auth) =
                    timeout(CONNECT_TIMEOUT, vencrypt::handshake(tcp, &request.host))
                        .await
                        .map_err(|_| SessionError::Timeout)??;
                timeout(CONNECT_TIMEOUT, async {
                    match auth {
                        VencryptAuth::None => rfb::read_security_result(&mut t).await,
                        VencryptAuth::Vnc => rfb::vnc_auth_handshake(&mut t, password).await,
                    }
                })
                .await
                .map_err(|_| SessionError::Timeout)??;
                (t, false)
            }
        };

    // ClientInit + ServerInit
    let client_init = if apple_enhanced {
        if request.shared {
            apple::CLIENT_INIT_SHARED
        } else {
            apple::CLIENT_INIT_EXCLUSIVE
        }
    } else {
        u8::from(request.shared)
    };
    let (width, height) = timeout(CONNECT_TIMEOUT, async {
        transport
            .write_all(&[client_init])
            .await
            .map_err(SessionError::from_io)?;
        transport.flush().await.map_err(SessionError::from_io)?;

        let mut init = [0u8; 24];
        transport
            .read_exact(&mut init)
            .await
            .map_err(SessionError::from_io)?;
        let width = u16::from_be_bytes([init[0], init[1]]);
        let height = u16::from_be_bytes([init[2], init[3]]);
        crate::codec::check_dimensions(width, height)?;
        let name_len = u32::from_be_bytes([init[20], init[21], init[22], init[23]]) as usize;
        if name_len > 0 {
            rfb::skip_bytes(&mut transport, name_len).await?;
        }

        if apple_enhanced {
            transport
                .write_all(&apple::viewer_info())
                .await
                .map_err(SessionError::from_io)?;
            transport
                .write_all(&apple::auto_pasteboard(true))
                .await
                .map_err(SessionError::from_io)?;
        }

        transport
            .write_all(&rfb::set_pixel_format_bgra())
            .await
            .map_err(SessionError::from_io)?;
        let mut encs = encodings_for(request.quality);
        if !apple_enhanced {
            encs.push(Encoding::ExtendedClipboard);
        }
        transport
            .write_all(&rfb::set_encodings(&encs))
            .await
            .map_err(SessionError::from_io)?;
        transport
            .write_all(&rfb::framebuffer_update_request(false, width, height))
            .await
            .map_err(SessionError::from_io)?;
        transport.flush().await.map_err(SessionError::from_io)?;
        Ok::<_, SessionError>((width, height))
    })
    .await
    .map_err(|_| SessionError::Timeout)??;

    Ok(Established {
        transport,
        width,
        height,
        is_apple_server: is_apple_banner,
        apple_wire,
        apple_enhanced,
    })
}

struct LoopState {
    fb_w: u16,
    fb_h: u16,
    apple_wire: bool,
    apple_enhanced: bool,
    clipboard: ClipboardState,
    /// Last clipboard text sent to the Mac on this connection: used to fulfill
    /// `PasteboardDataNeeded` and suppress echo notifications.
    last_apple_sent: Option<String>,
    /// Whether we owe an incremental `FramebufferUpdateRequest` once
    /// `REFRESH_EVERY` has elapsed since the previous request.
    refresh_due: bool,
    last_refresh: Instant,
    decoder: DecoderState,
}

async fn session_loop(
    established: Established,
    fb: Arc<Mutex<Framebuffer>>,
    cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionCommand>,
    send: &impl Fn(SessionEvent),
) -> Result<(), SessionError> {
    let (read_half, mut writer) = tokio::io::split(established.transport);
    let mut reader = BufReader::with_capacity(64 * 1024, read_half);

    {
        let mut guard = fb.lock().expect("framebuffer lock");
        guard.resize(established.width, established.height);
    }
    if established.is_apple_server {
        send(SessionEvent::RemoteApple);
    }
    if established.width > 0 && established.height > 0 {
        send(SessionEvent::Connected {
            width: established.width,
            height: established.height,
        });
    } else {
        send(SessionEvent::Status(
            "Connected, waiting for desktop…".into(),
        ));
    }

    let mut state = LoopState {
        fb_w: established.width,
        fb_h: established.height,
        apple_wire: established.apple_wire,
        apple_enhanced: established.apple_enhanced,
        clipboard: ClipboardState::new(),
        last_apple_sent: None,
        refresh_due: false,
        last_refresh: Instant::now(),
        decoder: DecoderState::new(),
    };

    loop {
        if !drain_commands(cmd_rx, &mut writer, &mut state, send).await? {
            let _ = writer.shutdown().await;
            return Ok(());
        }

        let refresh_interval = if state.refresh_due {
            REFRESH_EVERY
        } else {
            REFRESH_KEEPALIVE
        };
        let next_refresh_in = (state.fb_w > 0 && state.fb_h > 0)
            .then(|| refresh_interval.saturating_sub(state.last_refresh.elapsed()));

        if let Some(Duration::ZERO) = next_refresh_in {
            send_incremental_refresh(&mut writer, &mut state).await?;
            continue;
        }

        tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                match cmd {
                    None => {
                        let _ = writer.shutdown().await;
                        return Ok(());
                    }
                    Some(cmd) => {
                        if !apply_command(cmd, &mut writer, &mut state, send).await? {
                            let _ = writer.shutdown().await;
                            return Ok(());
                        }
                        if !drain_commands(cmd_rx, &mut writer, &mut state, send).await? {
                            let _ = writer.shutdown().await;
                            return Ok(());
                        }
                        writer.flush().await.map_err(SessionError::from_io)?;
                    }
                }
            }
            _ = async {
                match next_refresh_in {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                send_incremental_refresh(&mut writer, &mut state).await?;
            }
            kind = reader.read_u8() => {
                let kind = kind.map_err(SessionError::from_io)?;
                if !handle_server_message(kind, &mut reader, &mut writer, &fb, cmd_rx, &mut state, send).await? {
                    let _ = writer.shutdown().await;
                    return Ok(());
                }
            }
        }
    }
}

async fn send_incremental_refresh<W: AsyncWrite + Unpin>(
    writer: &mut W,
    state: &mut LoopState,
) -> Result<(), SessionError> {
    state.refresh_due = false;
    state.last_refresh = Instant::now();
    if state.fb_w > 0 && state.fb_h > 0 {
        writer
            .write_all(&rfb::framebuffer_update_request(
                true, state.fb_w, state.fb_h,
            ))
            .await
            .map_err(SessionError::from_io)?;
        writer.flush().await.map_err(SessionError::from_io)?;
    }
    Ok(())
}

/// Drain all immediately queued commands and flush if any were written.
/// Returns `Ok(false)` once the session should close.
async fn drain_commands<W: AsyncWrite + Unpin>(
    cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionCommand>,
    writer: &mut W,
    state: &mut LoopState,
    send: &impl Fn(SessionEvent),
) -> Result<bool, SessionError> {
    use tokio::sync::mpsc::error::TryRecvError;

    let mut wrote = false;
    loop {
        match cmd_rx.try_recv() {
            Ok(cmd) => {
                if !apply_command(cmd, writer, state, send).await? {
                    return Ok(false);
                }
                wrote = true;
            }
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => return Ok(false),
        }
    }
    if wrote {
        writer.flush().await.map_err(SessionError::from_io)?;
    }
    Ok(true)
}

/// Write one command onto `writer` without flushing yet (caller batches flushes).
/// Returns `Ok(false)` once the session should close.
async fn apply_command<W: AsyncWrite + Unpin>(
    cmd: SessionCommand,
    writer: &mut W,
    state: &mut LoopState,
    send: &impl Fn(SessionEvent),
) -> Result<bool, SessionError> {
    match cmd {
        SessionCommand::Close => Ok(false),
        SessionCommand::Pointer { x, y, buttons } => {
            let wire_buttons = if state.apple_wire {
                apple::pointer_buttons(buttons)
            } else {
                buttons
            };
            writer
                .write_all(&rfb::pointer_event(x, y, wire_buttons))
                .await
                .map_err(SessionError::from_io)?;
            Ok(true)
        }
        SessionCommand::Key { keysym, down } => {
            writer
                .write_all(&rfb::key_event(keysym, down))
                .await
                .map_err(SessionError::from_io)?;
            Ok(true)
        }
        SessionCommand::CopyText(text) => {
            if state.apple_enhanced {
                let normalized = text.replace("\r\n", "\n");
                match apple::clipboard_send_text(&normalized) {
                    Ok(frame) => {
                        state.last_apple_sent = Some(normalized);
                        writer
                            .write_all(&frame)
                            .await
                            .map_err(SessionError::from_io)?;
                    }
                    Err(error) => {
                        tracing::warn!("Mac clipboard send failed: {error}");
                        send(SessionEvent::Status(format!("Clipboard not sent: {error}")));
                    }
                }
            } else {
                match state.clipboard.encode_outgoing(&text) {
                    Ok(frames) => {
                        for frame in frames {
                            writer
                                .write_all(&frame)
                                .await
                                .map_err(SessionError::from_io)?;
                        }
                    }
                    Err(error) => {
                        tracing::warn!("Clipboard send failed: {error}");
                        send(SessionEvent::Status(format!("Clipboard not sent: {error}")));
                    }
                }
            }
            Ok(true)
        }
    }
}

/// Dispatch one server message after its message-type byte `kind`.
/// Returns `Ok(false)` if a close command arrived mid-update.
async fn handle_server_message<R, W>(
    kind: u8,
    reader: &mut R,
    writer: &mut W,
    fb: &Arc<Mutex<Framebuffer>>,
    cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionCommand>,
    state: &mut LoopState,
    send: &impl Fn(SessionEvent),
) -> Result<bool, SessionError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match kind {
        // FramebufferUpdate
        0 => {
            let _pad = reader.read_u8().await.map_err(SessionError::from_io)?;
            let nrects = reader.read_u16().await.map_err(SessionError::from_io)?;
            let mut dirty = false;
            let mut resized = None;
            let mut generation = 0u64;

            for i in 0..nrects {
                if i > 0
                    && i % INPUT_DRAIN_RECT_STRIDE == 0
                    && !drain_commands(cmd_rx, writer, state, send).await?
                {
                    return Ok(false);
                }
                let mut hdr = [0u8; 12];
                reader
                    .read_exact(&mut hdr)
                    .await
                    .map_err(SessionError::from_io)?;
                let rect = Rect {
                    x: u16::from_be_bytes([hdr[0], hdr[1]]),
                    y: u16::from_be_bytes([hdr[2], hdr[3]]),
                    width: u16::from_be_bytes([hdr[4], hdr[5]]),
                    height: u16::from_be_bytes([hdr[6], hdr[7]]),
                };
                let encoding = i32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);

                let decoded = decode_rect(reader, rect, encoding, &mut state.decoder).await?;
                let outcome = {
                    let mut guard = fb.lock().expect("framebuffer lock");
                    let outcome = decoded.apply(&mut guard);
                    generation = guard.generation;
                    outcome
                };
                match outcome {
                    RectOutcome::Dirty => dirty = true,
                    RectOutcome::Resized { width, height } => {
                        state.fb_w = width;
                        state.fb_h = height;
                        resized = Some((width, height));
                    }
                    RectOutcome::Ignored => {}
                }
            }

            if let Some((width, height)) = resized {
                if width > 0 && height > 0 {
                    send(SessionEvent::Connected { width, height });
                    send(SessionEvent::FrameReady { generation });
                    writer
                        .write_all(&rfb::framebuffer_update_request(false, width, height))
                        .await
                        .map_err(SessionError::from_io)?;
                    writer.flush().await.map_err(SessionError::from_io)?;
                    state.last_refresh = Instant::now();
                    state.refresh_due = false;
                }
            } else {
                if dirty {
                    send(SessionEvent::FrameReady { generation });
                }
                state.refresh_due = true;
            }
            Ok(true)
        }
        // SetColourMapEntries
        1 => {
            let _pad = reader.read_u8().await.map_err(SessionError::from_io)?;
            let _first = reader.read_u16().await.map_err(SessionError::from_io)?;
            let count = usize::from(reader.read_u16().await.map_err(SessionError::from_io)?);
            rfb::skip_bytes(reader, count * 6).await?;
            Ok(true)
        }
        // Bell
        2 => {
            send(SessionEvent::Bell);
            Ok(true)
        }
        // ServerCutText (legacy or Extended Clipboard)
        3 => {
            match state.clipboard.read_server_cut_text(reader).await? {
                InboundCut::Text(text) if !state.apple_enhanced => {
                    send(SessionEvent::Clipboard(text));
                }
                InboundCut::Reply(bytes) if !state.apple_enhanced => {
                    writer
                        .write_all(&bytes)
                        .await
                        .map_err(SessionError::from_io)?;
                    writer.flush().await.map_err(SessionError::from_io)?;
                }
                _ => {}
            }
            Ok(true)
        }
        // Apple MiscStatus
        apple::SERVER_MISC_STATUS if state.apple_wire => {
            match apple::read_misc_status(reader).await? {
                MiscStatus::PasteboardChanged if state.apple_enhanced => {
                    writer
                        .write_all(&apple::clipboard_fetch())
                        .await
                        .map_err(SessionError::from_io)?;
                    writer.flush().await.map_err(SessionError::from_io)?;
                }
                MiscStatus::PasteboardDataNeeded if state.apple_enhanced => {
                    if let Some(text) = &state.last_apple_sent
                        && let Ok(frame) = apple::clipboard_send_text(text)
                    {
                        writer
                            .write_all(&frame)
                            .await
                            .map_err(SessionError::from_io)?;
                        writer.flush().await.map_err(SessionError::from_io)?;
                    }
                }
                MiscStatus::SessionChanged
                    if state.apple_enhanced && state.fb_w > 0 && state.fb_h > 0 =>
                {
                    writer
                        .write_all(&rfb::framebuffer_update_request(
                            false, state.fb_w, state.fb_h,
                        ))
                        .await
                        .map_err(SessionError::from_io)?;
                    writer.flush().await.map_err(SessionError::from_io)?;
                    state.last_refresh = Instant::now();
                    state.refresh_due = false;
                }
                _ => {}
            }
            Ok(true)
        }
        // Apple ClipboardSend
        apple::SERVER_CLIPBOARD_SEND if state.apple_wire => {
            if let Some(text) = apple::read_clipboard(reader).await?
                && state.apple_enhanced
            {
                let normalized = text.replace("\r\n", "\n");
                if state.last_apple_sent.as_deref() != Some(normalized.as_str()) {
                    state.last_apple_sent = None;
                    send(SessionEvent::Clipboard(normalized));
                }
            }
            Ok(true)
        }
        other if state.apple_wire && apple::skip_aux_message(other, reader).await? => Ok(true),
        other => Err(SessionError::Vnc(format!(
            "unexpected RFB server message 0x{other:02x}"
        ))),
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    #[test]
    fn let_server_choose_prefers_plain_but_accepts_vencrypt_only() {
        assert_eq!(
            choose_transport(EncryptionMode::LetServerChoose, &[1, 2, 19], false).unwrap(),
            Transport::Plain
        );
        assert_eq!(
            choose_transport(EncryptionMode::LetServerChoose, &[19], false).unwrap(),
            Transport::VeNCrypt
        );
        assert!(choose_transport(EncryptionMode::LetServerChoose, &[16, 33], false).is_err());
    }

    #[test]
    fn prefer_on_and_always() {
        assert_eq!(
            choose_transport(EncryptionMode::PreferOn, &[2, 19], false).unwrap(),
            Transport::VeNCrypt
        );
        assert_eq!(
            choose_transport(EncryptionMode::PreferOn, &[2], false).unwrap(),
            Transport::Plain
        );
        assert!(choose_transport(EncryptionMode::Always, &[2], false).is_err());
    }

    #[test]
    fn off_never_encrypts() {
        assert_eq!(
            choose_transport(EncryptionMode::Off, &[2, 19], false).unwrap(),
            Transport::Plain
        );
        assert!(choose_transport(EncryptionMode::Off, &[19], false).is_err());
    }

    #[test]
    fn apple_security_offer_selects_ard_without_weakening_required_tls() {
        let types = [30, 33, 36, 35];
        for mode in [
            EncryptionMode::LetServerChoose,
            EncryptionMode::PreferOn,
            EncryptionMode::Off,
        ] {
            assert_eq!(
                choose_transport(mode, &types, true).unwrap(),
                Transport::Ard
            );
            assert_eq!(
                choose_transport(mode, &types, false).unwrap(),
                Transport::Ard
            );
        }
        assert!(choose_transport(EncryptionMode::Always, &types, true).is_err());
        assert_eq!(
            choose_transport(EncryptionMode::LetServerChoose, &[2, 30], true).unwrap(),
            Transport::Ard
        );
        assert_eq!(
            choose_transport(EncryptionMode::LetServerChoose, &[2, 30], false).unwrap(),
            Transport::Plain
        );
        assert_eq!(
            choose_transport(EncryptionMode::PreferOn, &[2, 19, 30], true).unwrap(),
            Transport::VeNCrypt
        );
    }
}
