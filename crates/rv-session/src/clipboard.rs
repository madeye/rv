//! Standard RFB `ClientCutText` / `ServerCutText` plus the Extended Clipboard
//! pseudo-encoding (`0xc0a1e5ce`) for UTF-8 clipboard exchange with TigerVNC,
//! RealVNC, KasmVNC, and libvncserver/x11vnc.

use std::io::Write;

use flate2::write::ZlibEncoder;
use flate2::{Compression, Decompress, FlushDecompress, Status};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::SessionError;
use crate::rfb::skip_bytes;

const FORMAT_TEXT: u32 = 1 << 0;

const ACTION_CAPS: u32 = 1 << 24;
const ACTION_REQUEST: u32 = 1 << 25;
const ACTION_NOTIFY: u32 = 1 << 27;
const ACTION_PROVIDE: u32 = 1 << 28;

/// Inbound text limit (10 MiB, matching TigerVNC).
const MAX_INBOUND_TEXT: usize = 10 * 1024 * 1024;
const MAX_COMPRESSED: usize = MAX_INBOUND_TEXT + 64 * 1024;

#[derive(Debug, Default)]
pub struct ClipboardState {
    extended: bool,
    peer_caps: u32,
    last_sent: Option<String>,
}

/// Result of processing an inbound `ServerCutText` (type 3) message.
#[derive(Debug, PartialEq, Eq)]
pub enum InboundCut {
    Text(String),
    Reply(Vec<u8>),
    None,
}

impl ClipboardState {
    pub fn new() -> Self {
        Self::default()
    }

    fn peer_takes_notify(&self) -> bool {
        self.peer_caps & ACTION_NOTIFY != 0
    }

    /// Encode an outgoing local clipboard update into one or more wire messages.
    pub fn encode_outgoing(&mut self, text: &str) -> Result<Vec<Vec<u8>>, SessionError> {
        let normalized_lf = text.replace("\r\n", "\n");
        if self.extended {
            let crlf_bytes = provide_raw_len(&normalized_lf);
            if crlf_bytes > MAX_INBOUND_TEXT {
                return Err(SessionError::msg(
                    "the clipboard text exceeds the 10 MiB RFB limit",
                ));
            }
            self.last_sent = Some(normalized_lf);
            if self.peer_takes_notify() {
                // Standard Extended Clipboard peer (TigerVNC/RealVNC/KasmVNC):
                // announce availability; the server responds with REQUEST, which
                // we answer using `last_sent`.
                return Ok(vec![extended_msg(ACTION_NOTIFY | FORMAT_TEXT, &[])]);
            }
            // libvncserver / x11vnc announces Extended Clipboard without NOTIFY
            // and often drops PROVIDE; send legacy first, then PROVIDE so peers
            // that support both end up with lossless UTF-8.
            let stored = self.last_sent.as_deref().expect("just stored");
            let mut out = Vec::new();
            if let Some(legacy) = legacy_client_cut_text(stored) {
                out.push(legacy);
            }
            if let Some(provide) = encode_provide_text(stored) {
                out.push(provide);
            }
            return Ok(out);
        }

        let Some(legacy) = legacy_client_cut_text(&normalized_lf) else {
            return Err(SessionError::msg(
                "the clipboard text exceeds the 10 MiB RFB limit",
            ));
        };
        self.last_sent = Some(normalized_lf);
        Ok(vec![legacy])
    }

    fn deliver_inbound(&mut self, text: String) -> InboundCut {
        if text.is_empty() || self.last_sent.as_deref() == Some(text.as_str()) {
            return InboundCut::None;
        }
        self.last_sent = None;
        InboundCut::Text(text)
    }

    /// Read and handle a `ServerCutText` (type 3) message after its type byte.
    pub async fn read_server_cut_text<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<InboundCut, SessionError> {
        let mut pad = [0u8; 3];
        reader
            .read_exact(&mut pad)
            .await
            .map_err(SessionError::from_io)?;
        let raw_len = reader.read_i32().await.map_err(SessionError::from_io)?;

        if raw_len >= 0 {
            let len = raw_len as usize;
            if len > MAX_INBOUND_TEXT {
                skip_bytes(reader, len).await?;
                return Ok(InboundCut::None);
            }
            let mut buf = vec![0u8; len];
            reader
                .read_exact(&mut buf)
                .await
                .map_err(SessionError::from_io)?;
            // Accept UTF-8 servers losslessly and fall back to RFC 6143 Latin-1.
            let decoded = match String::from_utf8(buf) {
                Ok(s) => s,
                Err(e) => e.into_bytes().into_iter().map(char::from).collect(),
            };
            let text = decoded.trim_end_matches('\0').replace("\r\n", "\n");
            return Ok(self.deliver_inbound(text));
        }

        // Negative length = Extended Clipboard frame of `abs(raw_len)` bytes.
        let len = raw_len.unsigned_abs() as usize;
        if !(4..=MAX_COMPRESSED).contains(&len) {
            skip_bytes(reader, len).await?;
            return Ok(InboundCut::None);
        }
        let mut body = vec![0u8; len];
        reader
            .read_exact(&mut body)
            .await
            .map_err(SessionError::from_io)?;
        let flags = u32::from_be_bytes(body[0..4].try_into().expect("4 bytes"));
        let rest = &body[4..];

        if flags & ACTION_CAPS != 0 {
            self.extended = flags & FORMAT_TEXT != 0;
            self.peer_caps = flags;
            // Reply with our capabilities (plain text, 10 MiB limit).
            let our_flags =
                FORMAT_TEXT | ACTION_CAPS | ACTION_REQUEST | ACTION_NOTIFY | ACTION_PROVIDE;
            let max_size = (MAX_INBOUND_TEXT as u32).to_be_bytes();
            return Ok(InboundCut::Reply(extended_msg(our_flags, &max_size)));
        }
        if flags & ACTION_NOTIFY != 0 && flags & FORMAT_TEXT != 0 {
            return Ok(InboundCut::Reply(extended_msg(
                ACTION_REQUEST | FORMAT_TEXT,
                &[],
            )));
        }
        if flags & ACTION_REQUEST != 0 && flags & FORMAT_TEXT != 0 {
            if let Some(text) = &self.last_sent
                && let Some(msg) = encode_provide_text(text)
            {
                return Ok(InboundCut::Reply(msg));
            }
            return Ok(InboundCut::None);
        }
        if flags & ACTION_PROVIDE != 0
            && flags & FORMAT_TEXT != 0
            && let Some(text) = decode_provide_text(rest)
        {
            return Ok(self.deliver_inbound(text));
        }
        Ok(InboundCut::None)
    }
}

fn legacy_client_cut_text(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.len() > MAX_INBOUND_TEXT {
        return None;
    }
    let mut out = Vec::with_capacity(8 + bytes.len());
    out.extend_from_slice(&[6, 0, 0, 0]);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    Some(out)
}

fn extended_msg(flags: u32, payload: &[u8]) -> Vec<u8> {
    let body_len = 4 + payload.len();
    let neg_len = -(body_len as i32);
    let mut out = Vec::with_capacity(8 + body_len);
    out.extend_from_slice(&[6, 0, 0, 0]);
    out.extend_from_slice(&neg_len.to_be_bytes());
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn provide_raw_len(normalized_lf: &str) -> usize {
    let newlines = normalized_lf
        .as_bytes()
        .iter()
        .filter(|&&b| b == b'\n')
        .count();
    4usize
        .saturating_add(normalized_lf.len())
        .saturating_add(newlines)
        .saturating_add(1)
}

fn encode_provide_text(normalized_lf: &str) -> Option<Vec<u8>> {
    // Extended Clipboard plain text uses CRLF + trailing NUL, length-prefixed
    // with u32 inside a zlib stream.
    if provide_raw_len(normalized_lf) > MAX_INBOUND_TEXT {
        return None;
    }
    let crlf = normalized_lf.replace('\n', "\r\n");
    let mut raw = Vec::with_capacity(4 + crlf.len() + 1);
    raw.extend_from_slice(&((crlf.len() + 1) as u32).to_be_bytes());
    raw.extend_from_slice(crlf.as_bytes());
    raw.push(0);
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&raw).ok()?;
    let compressed = enc.finish().ok()?;
    Some(extended_msg(ACTION_PROVIDE | FORMAT_TEXT, &compressed))
}

fn decode_provide_text(compressed: &[u8]) -> Option<String> {
    let mut dec = Decompress::new(true);
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut in_off = 0usize;
    let mut target_len: Option<usize> = None;
    loop {
        let before_in = dec.total_in();
        let before_out = dec.total_out();
        let status = dec
            .decompress(&compressed[in_off..], &mut chunk, FlushDecompress::Sync)
            .ok()?;
        let consumed = (dec.total_in() - before_in) as usize;
        let produced = (dec.total_out() - before_out) as usize;
        in_off += consumed;
        if out.len().saturating_add(produced) > MAX_INBOUND_TEXT + 4 + chunk.len() {
            return None;
        }
        out.extend_from_slice(&chunk[..produced]);
        if target_len.is_none() && out.len() >= 4 {
            let text_len = u32::from_be_bytes(out[0..4].try_into().ok()?) as usize;
            if text_len > MAX_INBOUND_TEXT {
                return None;
            }
            target_len = Some(4 + text_len);
        }
        // FORMAT_TEXT is bit 0 (first in the stream); stop as soon as we have
        // it so huge trailing formats (RTF/HTML/DIB) do not trigger the cap.
        if let Some(need) = target_len
            && out.len() >= need
        {
            break;
        }
        if status == Status::StreamEnd || (consumed == 0 && produced == 0) {
            break;
        }
    }
    let need = target_len?;
    let payload = out.get(4..need)?;
    let trimmed = payload.strip_suffix(&[0]).unwrap_or(payload);
    let text = String::from_utf8_lossy(trimmed).replace("\r\n", "\n");
    if text.is_empty() { None } else { Some(text) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn extended_clipboard_caps_notify_request_and_provide_round_trip() {
        let mut client = ClipboardState::new();

        // Server sends CAPS (TigerVNC-style: TEXT + CAPS/REQUEST/NOTIFY/PROVIDE)
        let caps_flags =
            FORMAT_TEXT | ACTION_CAPS | ACTION_REQUEST | ACTION_NOTIFY | ACTION_PROVIDE;
        let mut caps_wire = vec![0u8, 0, 0];
        caps_wire.extend_from_slice(&(-8i32).to_be_bytes());
        caps_wire.extend_from_slice(&caps_flags.to_be_bytes());
        caps_wire.extend_from_slice(&0u32.to_be_bytes());
        let mut r: &[u8] = &caps_wire;
        assert!(matches!(
            client.read_server_cut_text(&mut r).await.unwrap(),
            InboundCut::Reply(_)
        ));

        // Client queues outgoing UTF-8 -> sends NOTIFY
        let out = client.encode_outgoing("你好\n世界").unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0][0], 6);

        // Oversized text is rejected upfront without sending NOTIFY or clobbering last_sent.
        let huge = "a".repeat(MAX_INBOUND_TEXT);
        assert!(client.encode_outgoing(&huge).is_err());

        // Server sends REQUEST -> client answers with PROVIDE
        let mut req_wire = vec![0u8, 0, 0];
        req_wire.extend_from_slice(&(-4i32).to_be_bytes());
        req_wire.extend_from_slice(&(ACTION_REQUEST | FORMAT_TEXT).to_be_bytes());
        let mut r: &[u8] = &req_wire;
        let InboundCut::Reply(provide) = client.read_server_cut_text(&mut r).await.unwrap() else {
            panic!("expected PROVIDE reply");
        };

        // Feed PROVIDE back into a receiver -> lossless UTF-8 with \n restored
        let mut peer = ClipboardState::new();
        let mut r = &provide[1..];
        assert_eq!(
            peer.read_server_cut_text(&mut r).await.unwrap(),
            InboundCut::Text("你好\n世界".into())
        );
    }

    #[tokio::test]
    async fn legacy_cut_text_decodes_latin1_strips_nul_and_suppresses_echo() {
        let mut state = ClipboardState::new();
        // Echo of what we just sent (including Windows CRLF -> LF) is suppressed.
        let _ = state.encode_outgoing("same\r\nline").unwrap();
        let mut echo = vec![0u8, 0, 0];
        echo.extend_from_slice(&9i32.to_be_bytes());
        echo.extend_from_slice(b"same\nline");
        let mut r: &[u8] = &echo;
        assert_eq!(
            state.read_server_cut_text(&mut r).await.unwrap(),
            InboundCut::None
        );

        // RFC 6143 ISO-8859-1 bytes (`café\r\n\0`) decode losslessly.
        let payload = b"caf\xe9\r\nworld\0";
        let mut wire = vec![0u8, 0, 0];
        wire.extend_from_slice(&(payload.len() as i32).to_be_bytes());
        wire.extend_from_slice(payload);
        let mut r: &[u8] = &wire;
        assert_eq!(
            state.read_server_cut_text(&mut r).await.unwrap(),
            InboundCut::Text("café\nworld".into())
        );
    }
}
