//! Apple Screen Sharing RFB 003.889 extension messages on the main session
//! connection: `ViewerInfo`, `AutoPasteboard`, `MiscStatus`, and bidirectional
//! `ClipboardSend` / `ClipboardFetch`.

use std::io::Write;

use flate2::write::ZlibEncoder;
use flate2::{Compression, Decompress, FlushDecompress, Status};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::SessionError;
use crate::rfb::skip_bytes;

/// Shared / exclusive `ClientInit` with Apple's enhanced bit (`0x80`) set.
pub const CLIENT_INIT_SHARED: u8 = 0x81;
pub const CLIENT_INIT_EXCLUSIVE: u8 = 0x80;

pub const SERVER_MISC_STATUS: u8 = 0x14;
pub const SERVER_CLIPBOARD_SEND: u8 = 0x1f;

const PASTEBOARD_TYPE: &[u8] = b"public.utf8-plain-text";
const PASTEBOARD_UTF16_TYPE: &[u8] = b"public.utf16-plain-text";
const PASTEBOARD_ALIASES: [(&[u8], &[u8]); 3] = [
    (b"com.apple.ostype", b"utf8"),
    (b"com.apple.nspboard-type", b"NSStringPboardType"),
    (b"public.mime-type", b"text/plain;charset=utf-8"),
];
/// Upper bound on decoded pasteboard text.
const MAX_PASTEBOARD: usize = 16 * 1024 * 1024;
/// Compressed frames may exceed the decoded limit by zlib framing overhead.
const MAX_COMPRESSED: usize = MAX_PASTEBOARD + 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MiscStatus {
    PasteboardChanged,
    PasteboardDataNeeded,
    SessionChanged,
    Other,
}

/// Apple Screen Sharing (`RFB 003.889`) swaps pointer button bits 1 and 2
/// relative to RFC 6143 (bit 1 = right, bit 2 = middle, matching Quartz
/// `CGMouseButton`). All other button and wheel bits keep standard positions.
pub fn pointer_buttons(rfb_buttons: u8) -> u8 {
    let middle = (rfb_buttons & 0x02) << 1;
    let right = (rfb_buttons & 0x04) >> 1;
    (rfb_buttons & !0x06) | middle | right
}

/// `ViewerInfo` (0x21): fixed 62-byte body mirroring Apple's Screen Sharing
/// client so the Mac announces pasteboard changes over the session.
pub fn viewer_info() -> [u8; 66] {
    let mut message = [0u8; 66];
    message[0] = 0x21;
    message[2..4].copy_from_slice(&62u16.to_be_bytes());
    message[4..6].copy_from_slice(&1u16.to_be_bytes()); // app class: viewer
    message[6..10].copy_from_slice(&2u32.to_be_bytes()); // app id: Screen Sharing
    message[10..14].copy_from_slice(&6u32.to_be_bytes()); // app version 6.1.0
    message[14..18].copy_from_slice(&1u32.to_be_bytes());
    message[22..26].copy_from_slice(&15u32.to_be_bytes()); // os version 15.0.0
    // Capability bitmap advertising viewer and pasteboard support.
    message[34] = 0xb0;
    message[36] = 0x0c;
    message[37] = 0x03;
    message[38] = 0x90;
    message[44] = 0x40;
    message
}

/// `AutoPasteboard` (0x15): enable (`true`) or disable (`false`) pasteboard sync.
pub fn auto_pasteboard(enable: bool) -> [u8; 8] {
    [0x15, 0, 0, if enable { 1 } else { 2 }, 0, 0, 0, 0]
}

/// `ClipboardFetch` (0x0b): request the Mac's current pasteboard payload.
pub fn clipboard_fetch() -> [u8; 8] {
    [0x0b, 0, 0, 0, 0, 0, 0, 0]
}

/// `ClipboardSend` (0x1f): encode UTF-8 text in Apple's pasteboard binary
/// format with the standard macOS UTI/MIME aliases so modern apps paste it as
/// UTF-8, UTF-16, or classic text alike.
pub fn clipboard_send_text(text: &str) -> Result<Vec<u8>, SessionError> {
    if text.len() > MAX_PASTEBOARD - 256 {
        return Err(SessionError::msg(
            "the clipboard text is too large for the Mac",
        ));
    }
    let raw = encode_pasteboard(text);
    let compressed = deflate_sync(&raw)?;
    let mut message = Vec::with_capacity(16 + compressed.len());
    message.push(0x1f); // ClipboardSend
    message.push(0x00); // format: pasteboard
    message.extend_from_slice(&[0, 0]);
    message.extend_from_slice(&0u32.to_be_bytes()); // session id
    message.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    message.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
    message.extend_from_slice(&compressed);
    Ok(message)
}

/// Read `MiscStatus` (0x14) after its message-type byte.
pub async fn read_misc_status<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<MiscStatus, SessionError> {
    let _pad = reader.read_u8().await.map_err(SessionError::from_io)?;
    let size = usize::from(reader.read_u16().await.map_err(SessionError::from_io)?);
    if size < 4 {
        skip_bytes(reader, size).await?;
        return Ok(MiscStatus::Other);
    }
    let _flags = reader.read_u16().await.map_err(SessionError::from_io)?;
    let status = reader.read_u16().await.map_err(SessionError::from_io)?;
    skip_bytes(reader, size - 4).await?;
    Ok(match status {
        2 => MiscStatus::PasteboardChanged,
        3 => MiscStatus::PasteboardDataNeeded,
        11 => MiscStatus::SessionChanged,
        _ => MiscStatus::Other,
    })
}

/// Read `ClipboardSend` (0x1f) after its message-type byte and extract the
/// first `public.utf8-plain-text` item, if any.
pub async fn read_clipboard<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<String>, SessionError> {
    let mut head = [0u8; 15];
    reader
        .read_exact(&mut head)
        .await
        .map_err(SessionError::from_io)?;
    // Wire byte 2 (head[1]) == 1 marks a promise frame listing pasteboard types
    // without data; the payload follows in response to `ClipboardFetch`.
    let is_promise = head[1] == 1;
    let uncompressed = u32::from_be_bytes(head[7..11].try_into().expect("4 bytes")) as usize;
    let compressed = u32::from_be_bytes(head[11..15].try_into().expect("4 bytes")) as usize;
    if is_promise
        || uncompressed == 0
        || compressed == 0
        || compressed > MAX_COMPRESSED
        || uncompressed > MAX_PASTEBOARD
    {
        skip_bytes(reader, compressed).await?;
        return Ok(None);
    }
    let mut data = vec![0u8; compressed];
    reader
        .read_exact(&mut data)
        .await
        .map_err(SessionError::from_io)?;
    // Framing is already aligned; never tear down the session on a corrupt or
    // non-text pasteboard payload.
    match inflate_flushed(&data, uncompressed) {
        Ok(bytes) => Ok(parse_pasteboard(&bytes)),
        Err(err) => {
            tracing::warn!("ignoring unreadable Mac pasteboard frame: {err}");
            Ok(None)
        }
    }
}

/// Skip known auxiliary Apple server messages. Returns `Ok(true)` if `kind` was
/// recognized and consumed, `Ok(false)` otherwise.
pub async fn skip_aux_message<R: AsyncRead + Unpin>(
    kind: u8,
    reader: &mut R,
) -> Result<bool, SessionError> {
    match kind {
        0x04 | 0x07 => Ok(true),
        0x20 => {
            let _session = reader.read_u32().await.map_err(SessionError::from_io)?;
            let extra = reader.read_u32().await.map_err(SessionError::from_io)? as usize;
            skip_bytes(reader, extra).await?;
            Ok(true)
        }
        0x51 => {
            let size = usize::from(reader.read_u16().await.map_err(SessionError::from_io)?);
            skip_bytes(reader, size).await?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn encode_pasteboard(text: &str) -> Vec<u8> {
    fn push_blob(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(bytes);
    }

    let data = text.as_bytes();
    let mut out = Vec::with_capacity(160 + data.len());
    out.extend_from_slice(&1u32.to_be_bytes()); // type count
    push_blob(&mut out, PASTEBOARD_TYPE);
    out.extend_from_slice(&0u32.to_be_bytes()); // flags
    out.extend_from_slice(&(PASTEBOARD_ALIASES.len() as u32).to_be_bytes());
    for (k, v) in PASTEBOARD_ALIASES {
        push_blob(&mut out, k);
        push_blob(&mut out, v);
    }
    push_blob(&mut out, data);
    out
}

fn deflate_sync(data: &[u8]) -> Result<Vec<u8>, SessionError> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(data)
        .map_err(|e| SessionError::msg(format!("cannot compress Mac pasteboard: {e}")))?;
    encoder
        .flush()
        .map_err(|e| SessionError::msg(format!("cannot compress Mac pasteboard: {e}")))?;
    Ok(encoder.get_ref().clone())
}

/// Inflate a zlib stream that may end on a sync flush with no trailing Adler-32
/// checksum, which is how macOS Screen Sharing frames its pasteboards.
fn inflate_flushed(data: &[u8], expected: usize) -> Result<Vec<u8>, SessionError> {
    let mut decompressor = Decompress::new(true);
    let mut out = Vec::with_capacity(expected);
    while out.len() < expected {
        let consumed = decompressor.total_in() as usize;
        let produced = out.len();
        let status = decompressor
            .decompress_vec(&data[consumed..], &mut out, FlushDecompress::Sync)
            .map_err(|e| SessionError::msg(format!("cannot decompress Mac pasteboard: {e}")))?;
        if status == Status::StreamEnd
            || (decompressor.total_in() as usize == consumed && out.len() == produced)
        {
            break;
        }
    }
    if out.len() != expected {
        return Err(SessionError::msg(format!(
            "Mac pasteboard decompressed to {} bytes, expected {expected}",
            out.len()
        )));
    }
    Ok(out)
}

fn parse_pasteboard(data: &[u8]) -> Option<String> {
    let mut offset = 0usize;
    let types = read_u32(data, &mut offset)?;
    let mut utf16_fallback: Option<&[u8]> = None;
    for _ in 0..types {
        let name_len = read_u32(data, &mut offset)? as usize;
        let name = data.get(offset..offset.checked_add(name_len)?)?;
        offset += name_len;
        let _flags = read_u32(data, &mut offset)?;
        let properties = read_u32(data, &mut offset)?;
        for _ in 0..properties {
            let key_len = read_u32(data, &mut offset)? as usize;
            offset = offset.checked_add(key_len)?;
            let value_len = read_u32(data, &mut offset)? as usize;
            offset = offset.checked_add(value_len)?;
            if offset > data.len() {
                return None;
            }
        }
        let data_len = read_u32(data, &mut offset)? as usize;
        let payload = data.get(offset..offset.checked_add(data_len)?)?;
        offset += data_len;
        if name == PASTEBOARD_TYPE {
            let text = String::from_utf8(payload.to_vec()).ok()?;
            return (!text.is_empty()).then_some(text);
        }
        if name == PASTEBOARD_UTF16_TYPE && utf16_fallback.is_none() {
            utf16_fallback = Some(payload);
        }
    }
    let raw = utf16_fallback?;
    if raw.is_empty() {
        return None;
    }
    let (little_endian, body) = match raw.get(..2) {
        Some([0xff, 0xfe]) => (true, &raw[2..]),
        Some([0xfe, 0xff]) => (false, &raw[2..]),
        _ => (false, raw),
    };
    let units: Vec<u16> = body
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| {
            if little_endian {
                u16::from_le_bytes(*c)
            } else {
                u16::from_be_bytes(*c)
            }
        })
        .collect();
    let text = String::from_utf16_lossy(&units);
    (!text.is_empty()).then_some(text)
}

fn read_u32(data: &[u8], offset: &mut usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = data.get(*offset..end)?.try_into().ok()?;
    *offset = end;
    Some(u32::from_be_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn clipboard_send_and_read_round_trip_with_aliases() {
        let text = "rv single-connection — 你好";
        let frame = clipboard_send_text(text).unwrap();
        assert_eq!(frame[0], SERVER_CLIPBOARD_SEND);
        let mut reader = &frame[1..];
        assert_eq!(
            read_clipboard(&mut reader).await.unwrap().as_deref(),
            Some(text)
        );
        assert!(reader.is_empty());
    }

    #[tokio::test]
    async fn read_clipboard_skips_promises_corrupt_zlib_and_oversized_frames() {
        // Promise frame (wire byte 2 = 1 -> head[1] == 1)
        let mut promise = vec![0u8, 1, 0, 0, 0, 0, 0];
        promise.extend_from_slice(&4u32.to_be_bytes());
        promise.extend_from_slice(&4u32.to_be_bytes());
        promise.extend_from_slice(b"test");
        let mut r: &[u8] = &promise;
        assert_eq!(read_clipboard(&mut r).await.unwrap(), None);
        assert!(r.is_empty());

        // Corrupt zlib body must be skipped cleanly without failing the session
        let mut corrupt = vec![0u8; 7];
        corrupt.extend_from_slice(&16u32.to_be_bytes());
        corrupt.extend_from_slice(&4u32.to_be_bytes());
        corrupt.extend_from_slice(&[0xff, 0x00, 0xaa, 0xbb]);
        let mut r: &[u8] = &corrupt;
        assert_eq!(read_clipboard(&mut r).await.unwrap(), None);
        assert!(r.is_empty());

        // Oversized uncompressed claim
        let mut huge = vec![0u8; 7];
        huge.extend_from_slice(&((MAX_PASTEBOARD + 1) as u32).to_be_bytes());
        huge.extend_from_slice(&8u32.to_be_bytes());
        huge.extend_from_slice(&[0u8; 8]);
        let mut r: &[u8] = &huge;
        assert_eq!(read_clipboard(&mut r).await.unwrap(), None);
        assert!(r.is_empty());
    }

    #[test]
    fn parse_pasteboard_falls_back_to_utf16() {
        let mut raw = 1u32.to_be_bytes().to_vec();
        raw.extend_from_slice(&(PASTEBOARD_UTF16_TYPE.len() as u32).to_be_bytes());
        raw.extend_from_slice(PASTEBOARD_UTF16_TYPE);
        raw.extend_from_slice(&0u32.to_be_bytes()); // flags
        raw.extend_from_slice(&0u32.to_be_bytes()); // aliases
        let utf16: Vec<u8> = "你好".encode_utf16().flat_map(u16::to_be_bytes).collect();
        raw.extend_from_slice(&(utf16.len() as u32).to_be_bytes());
        raw.extend_from_slice(&utf16);
        assert_eq!(parse_pasteboard(&raw).as_deref(), Some("你好"));
    }

    #[tokio::test]
    async fn misc_status_decodes_clipboard_events() {
        let mut changed: &[u8] = &[0, 0, 4, 0, 1, 0, 2];
        assert_eq!(
            read_misc_status(&mut changed).await.unwrap(),
            MiscStatus::PasteboardChanged
        );
        let mut needed: &[u8] = &[0, 0, 4, 0, 1, 0, 3];
        assert_eq!(
            read_misc_status(&mut needed).await.unwrap(),
            MiscStatus::PasteboardDataNeeded
        );
        let mut session_changed: &[u8] = &[0, 0, 4, 0, 1, 0, 11];
        assert_eq!(
            read_misc_status(&mut session_changed).await.unwrap(),
            MiscStatus::SessionChanged
        );
        let mut heartbeat: &[u8] = &[0, 0, 4, 0, 1, 0, 12];
        assert_eq!(
            read_misc_status(&mut heartbeat).await.unwrap(),
            MiscStatus::Other
        );
    }

    #[test]
    fn oversized_outgoing_text_is_rejected_upfront() {
        let huge = "x".repeat(MAX_PASTEBOARD);
        assert!(clipboard_send_text(&huge).is_err());
    }

    #[test]
    fn pointer_buttons_swap_middle_and_right_only() {
        assert_eq!(pointer_buttons(0x00), 0x00);
        assert_eq!(pointer_buttons(0x01), 0x01); // left unchanged
        assert_eq!(pointer_buttons(0x02), 0x04); // middle -> bit 2
        assert_eq!(pointer_buttons(0x04), 0x02); // right -> bit 1
        assert_eq!(pointer_buttons(0x05), 0x03); // left + right
        assert_eq!(pointer_buttons(0x06), 0x06); // middle + right
        assert_eq!(pointer_buttons(0x18), 0x18); // wheel bits unchanged
    }
}
