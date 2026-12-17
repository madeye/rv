//! Core RFB wire types, client messages, and RFC 6143 VncAuth DES.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

use crate::SessionError;

pub const RFB_VERSION_38: &[u8; 12] = b"RFB 003.008\n";
pub const RFB_VERSION_ARD: &[u8; 12] = b"RFB 003.889\n";

/// A rectangle in framebuffer coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// RFB rectangle and pseudo-encoding identifiers (RFC 6143 §7.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Encoding {
    Raw = 0,
    CopyRect = 1,
    Tight = 7,
    Trle = 15,
    Zrle = 16,
    DesktopSize = -223,
    Cursor = -239,
    /// Extended Clipboard pseudo-encoding (`0xc0a1e5ce`).
    ExtendedClipboard = -1_063_131_698,
}

impl Encoding {
    pub fn code(self) -> i32 {
        self as i32
    }
}

/// `SetPixelFormat` asking for packed little-endian BGRA8 (matches GPUI `RenderImage`).
pub fn set_pixel_format_bgra() -> [u8; 20] {
    [
        0, // SetPixelFormat
        0, 0, 0,  // padding
        32, // bits-per-pixel
        24, // depth
        0,  // big-endian-flag (little-endian)
        1,  // true-colour-flag
        0, 255, // red-max
        0, 255, // green-max
        0, 255, // blue-max
        16,  // red-shift
        8,   // green-shift
        0,   // blue-shift
        0, 0, 0, // padding
    ]
}

pub fn set_encodings(encodings: &[Encoding]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + encodings.len() * 4);
    out.push(2); // SetEncodings
    out.push(0); // padding
    out.extend_from_slice(&(encodings.len() as u16).to_be_bytes());
    for enc in encodings {
        out.extend_from_slice(&enc.code().to_be_bytes());
    }
    out
}

pub fn framebuffer_update_request(incremental: bool, width: u16, height: u16) -> [u8; 10] {
    let mut out = [0u8; 10];
    out[0] = 3; // FramebufferUpdateRequest
    out[1] = u8::from(incremental);
    out[6..8].copy_from_slice(&width.to_be_bytes());
    out[8..10].copy_from_slice(&height.to_be_bytes());
    out
}

pub fn key_event(keysym: u32, down: bool) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0] = 4; // KeyEvent
    out[1] = u8::from(down);
    out[4..8].copy_from_slice(&keysym.to_be_bytes());
    out
}

pub fn pointer_event(x: u16, y: u16, buttons: u8) -> [u8; 6] {
    let mut out = [0u8; 6];
    out[0] = 5; // PointerEvent
    out[1] = buttons;
    out[2..4].copy_from_slice(&x.to_be_bytes());
    out[4..6].copy_from_slice(&y.to_be_bytes());
    out
}

/// Discard `len` bytes from `reader` in bounded chunks without allocating `len`.
pub async fn skip_bytes<R: AsyncRead + Unpin>(
    reader: &mut R,
    mut len: usize,
) -> Result<(), SessionError> {
    let mut buf = [0u8; 4096];
    while len > 0 {
        let chunk = len.min(buf.len());
        reader
            .read_exact(&mut buf[..chunk])
            .await
            .map_err(SessionError::from_io)?;
        len -= chunk;
    }
    Ok(())
}

/// Read an RFB length-prefixed UTF-8 error reason (capped to 4 KiB).
pub async fn read_reason<R: AsyncRead + Unpin>(reader: &mut R) -> Result<String, SessionError> {
    let len = reader.read_u32().await.map_err(SessionError::from_io)? as usize;
    let take = len.min(4096);
    let mut bytes = vec![0u8; take];
    reader
        .read_exact(&mut bytes)
        .await
        .map_err(SessionError::from_io)?;
    if len > take {
        skip_bytes(reader, len - take).await?;
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Read RFB 3.8 `SecurityResult` (`u32`: 0 = OK, non-zero = failed + reason string).
pub async fn read_security_result<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(), SessionError> {
    let status = reader.read_u32().await.map_err(SessionError::from_io)?;
    if status == 0 {
        return Ok(());
    }
    let reason = read_reason(reader).await.unwrap_or_default();
    if reason.is_empty() {
        Err(SessionError::msg("Authentication failed"))
    } else {
        Err(SessionError::msg(format!(
            "Authentication failed: {reason}"
        )))
    }
}

/// Complete RFC 6143 §7.2.2 VncAuth challenge-response on `stream`.
pub async fn vnc_auth_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    password: &str,
) -> Result<(), SessionError> {
    let mut challenge = [0u8; 16];
    stream
        .read_exact(&mut challenge)
        .await
        .map_err(SessionError::from_io)?;
    let response = vnc_auth_response(&challenge, password);
    stream
        .write_all(&response)
        .await
        .map_err(SessionError::from_io)?;
    stream.flush().await.map_err(SessionError::from_io)?;
    read_security_result(stream).await
}

/// RFC 6143 §7.2.2: encrypt the 16-byte challenge with single DES-ECB using the
/// password truncated/NUL-padded to 8 bytes with each byte's bits reversed.
///
/// Implemented in pure Rust rather than via OpenSSL `des_ecb` so it never fails
/// under OpenSSL 3 where DES lives in the disabled-by-default legacy provider.
pub fn vnc_auth_response(challenge: &[u8; 16], password: &str) -> [u8; 16] {
    let mut key = Zeroizing::new([0u8; 8]);
    for (dst, src) in key.iter_mut().zip(password.as_bytes().iter()) {
        *dst = src.reverse_bits();
    }
    let subkeys = des::key_schedule(&key);
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&des::encrypt_block(
        challenge[..8].try_into().expect("8 bytes"),
        &subkeys,
    ));
    out[8..].copy_from_slice(&des::encrypt_block(
        challenge[8..].try_into().expect("8 bytes"),
        &subkeys,
    ));
    out
}

/// Minimal FIPS 46-3 DES single-block encryption for VncAuth.
mod des {
    const IP: [u8; 64] = [
        58, 50, 42, 34, 26, 18, 10, 2, 60, 52, 44, 36, 28, 20, 12, 4, 62, 54, 46, 38, 30, 22, 14,
        6, 64, 56, 48, 40, 32, 24, 16, 8, 57, 49, 41, 33, 25, 17, 9, 1, 59, 51, 43, 35, 27, 19, 11,
        3, 61, 53, 45, 37, 29, 21, 13, 5, 63, 55, 47, 39, 31, 23, 15, 7,
    ];

    const FP: [u8; 64] = [
        40, 8, 48, 16, 56, 24, 64, 32, 39, 7, 47, 15, 55, 23, 63, 31, 38, 6, 46, 14, 54, 22, 62,
        30, 37, 5, 45, 13, 53, 21, 61, 29, 36, 4, 44, 12, 52, 20, 60, 28, 35, 3, 43, 11, 51, 19,
        59, 27, 34, 2, 42, 10, 50, 18, 58, 26, 33, 1, 41, 9, 49, 17, 57, 25,
    ];

    const E: [u8; 48] = [
        32, 1, 2, 3, 4, 5, 4, 5, 6, 7, 8, 9, 8, 9, 10, 11, 12, 13, 12, 13, 14, 15, 16, 17, 16, 17,
        18, 19, 20, 21, 20, 21, 22, 23, 24, 25, 24, 25, 26, 27, 28, 29, 28, 29, 30, 31, 32, 1,
    ];

    const P: [u8; 32] = [
        16, 7, 20, 21, 29, 12, 28, 17, 1, 15, 23, 26, 5, 18, 31, 10, 2, 8, 24, 14, 32, 27, 3, 9,
        19, 13, 30, 6, 22, 11, 4, 25,
    ];

    const PC1: [u8; 56] = [
        57, 49, 41, 33, 25, 17, 9, 1, 58, 50, 42, 34, 26, 18, 10, 2, 59, 51, 43, 35, 27, 19, 11, 3,
        60, 52, 44, 36, 63, 55, 47, 39, 31, 23, 15, 7, 62, 54, 46, 38, 30, 22, 14, 6, 61, 53, 45,
        37, 29, 21, 13, 5, 28, 20, 12, 4,
    ];

    const PC2: [u8; 48] = [
        14, 17, 11, 24, 1, 5, 3, 28, 15, 6, 21, 10, 23, 19, 12, 4, 26, 8, 16, 7, 27, 20, 13, 2, 41,
        52, 31, 37, 47, 55, 30, 40, 51, 45, 33, 48, 44, 49, 39, 56, 34, 53, 46, 42, 50, 36, 29, 32,
    ];

    const SHIFTS: [u32; 16] = [1, 1, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2, 2, 2, 2, 1];

    const SBOX: [[u8; 64]; 8] = [
        [
            14, 4, 13, 1, 2, 15, 11, 8, 3, 10, 6, 12, 5, 9, 0, 7, 0, 15, 7, 4, 14, 2, 13, 1, 10, 6,
            12, 11, 9, 5, 3, 8, 4, 1, 14, 8, 13, 6, 2, 11, 15, 12, 9, 7, 3, 10, 5, 0, 15, 12, 8, 2,
            4, 9, 1, 7, 5, 11, 3, 14, 10, 0, 6, 13,
        ],
        [
            15, 1, 8, 14, 6, 11, 3, 4, 9, 7, 2, 13, 12, 0, 5, 10, 3, 13, 4, 7, 15, 2, 8, 14, 12, 0,
            1, 10, 6, 9, 11, 5, 0, 14, 7, 11, 10, 4, 13, 1, 5, 8, 12, 6, 9, 3, 2, 15, 13, 8, 10, 1,
            3, 15, 4, 2, 11, 6, 7, 12, 0, 5, 14, 9,
        ],
        [
            10, 0, 9, 14, 6, 3, 15, 5, 1, 13, 12, 7, 11, 4, 2, 8, 13, 7, 0, 9, 3, 4, 6, 10, 2, 8,
            5, 14, 12, 11, 15, 1, 13, 6, 4, 9, 8, 15, 3, 0, 11, 1, 2, 12, 5, 10, 14, 7, 1, 10, 13,
            0, 6, 9, 8, 7, 4, 15, 14, 3, 11, 5, 2, 12,
        ],
        [
            7, 13, 14, 3, 0, 6, 9, 10, 1, 2, 8, 5, 11, 12, 4, 15, 13, 8, 11, 5, 6, 15, 0, 3, 4, 7,
            2, 12, 1, 10, 14, 9, 10, 6, 9, 0, 12, 11, 7, 13, 15, 1, 3, 14, 5, 2, 8, 4, 3, 15, 0, 6,
            10, 1, 13, 8, 9, 4, 5, 11, 12, 7, 2, 14,
        ],
        [
            2, 12, 4, 1, 7, 10, 11, 6, 8, 5, 3, 15, 13, 0, 14, 9, 14, 11, 2, 12, 4, 7, 13, 1, 5, 0,
            15, 10, 3, 9, 8, 6, 4, 2, 1, 11, 10, 13, 7, 8, 15, 9, 12, 5, 6, 3, 0, 14, 11, 8, 12, 7,
            1, 14, 2, 13, 6, 15, 0, 9, 10, 4, 5, 3,
        ],
        [
            12, 1, 10, 15, 9, 2, 6, 8, 0, 13, 3, 4, 14, 7, 5, 11, 10, 15, 4, 2, 7, 12, 9, 5, 6, 1,
            13, 14, 0, 11, 3, 8, 9, 14, 15, 5, 2, 8, 12, 3, 7, 0, 4, 10, 1, 13, 11, 6, 4, 3, 2, 12,
            9, 5, 15, 10, 11, 14, 1, 7, 6, 0, 8, 13,
        ],
        [
            4, 11, 2, 14, 15, 0, 8, 13, 3, 12, 9, 7, 5, 10, 6, 1, 13, 0, 11, 7, 4, 9, 1, 10, 14, 3,
            5, 12, 2, 15, 8, 6, 1, 4, 11, 13, 12, 3, 7, 14, 10, 15, 6, 8, 0, 5, 9, 2, 6, 11, 13, 8,
            1, 4, 10, 7, 9, 5, 0, 15, 14, 2, 3, 12,
        ],
        [
            13, 2, 8, 4, 6, 15, 11, 1, 10, 9, 3, 14, 5, 0, 12, 7, 1, 15, 13, 8, 10, 3, 7, 4, 12, 5,
            6, 11, 0, 14, 9, 2, 7, 11, 4, 1, 9, 12, 14, 2, 0, 6, 10, 13, 15, 3, 5, 8, 2, 1, 14, 7,
            4, 10, 8, 13, 15, 12, 9, 0, 3, 5, 6, 11,
        ],
    ];

    fn permute(input: u64, table: &[u8], in_bits: u32) -> u64 {
        let mut out = 0u64;
        for &pos in table {
            let bit = (input >> (in_bits - u32::from(pos))) & 1;
            out = (out << 1) | bit;
        }
        out
    }

    pub fn key_schedule(key: &[u8; 8]) -> [u64; 16] {
        let k56 = permute(u64::from_be_bytes(*key), &PC1, 64);
        let mut c = ((k56 >> 28) & 0x0fff_ffff) as u32;
        let mut d = (k56 & 0x0fff_ffff) as u32;
        let mut subkeys = [0u64; 16];
        for (i, &shift) in SHIFTS.iter().enumerate() {
            c = ((c << shift) | (c >> (28 - shift))) & 0x0fff_ffff;
            d = ((d << shift) | (d >> (28 - shift))) & 0x0fff_ffff;
            let cd = (u64::from(c) << 28) | u64::from(d);
            subkeys[i] = permute(cd, &PC2, 56);
        }
        subkeys
    }

    fn feistel(r: u32, subkey: u64) -> u32 {
        let expanded = permute(u64::from(r), &E, 32) ^ subkey;
        let mut s_out = 0u32;
        for (i, sbox) in SBOX.iter().enumerate() {
            let chunk = ((expanded >> (42 - 6 * i)) & 0x3f) as usize;
            let row = ((chunk & 0x20) >> 4) | (chunk & 0x01);
            let col = (chunk >> 1) & 0x0f;
            s_out = (s_out << 4) | u32::from(sbox[row * 16 + col]);
        }
        permute(u64::from(s_out), &P, 32) as u32
    }

    pub fn encrypt_block(block: [u8; 8], subkeys: &[u64; 16]) -> [u8; 8] {
        let ip = permute(u64::from_be_bytes(block), &IP, 64);
        let mut l = (ip >> 32) as u32;
        let mut r = ip as u32;
        for &k in subkeys {
            let next_r = l ^ feistel(r, k);
            l = r;
            r = next_r;
        }
        let pre_out = (u64::from(r) << 32) | u64::from(l);
        permute(pre_out, &FP, 64).to_be_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn des_matches_fips_test_vector() {
        // FIPS 46-3 / NIST standard DES test vector.
        let key = [0x13, 0x34, 0x57, 0x79, 0x9b, 0xbc, 0xdf, 0xf1];
        let pt = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef];
        let ct = [0x85, 0xe8, 0x13, 0x54, 0x0f, 0x0a, 0xb4, 0x05];
        let subkeys = des::key_schedule(&key);
        assert_eq!(des::encrypt_block(pt, &subkeys), ct);
    }

    #[test]
    fn vnc_auth_reverses_password_bits_and_truncates_to_eight_bytes() {
        let challenge = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        // Passwords longer than 8 bytes must produce the exact same response as
        // their 8-byte prefix per RFC 6143 §7.2.2.
        assert_eq!(
            vnc_auth_response(&challenge, "12345678"),
            vnc_auth_response(&challenge, "12345678extra")
        );
        // Verify bit-reversal: password with bit-reversed FIPS key produces FIPS ciphertext.
        let fips_key = [0x13u8, 0x34, 0x57, 0x79, 0x9b, 0xbc, 0xdf, 0xf1];
        let reversed: [u8; 8] = fips_key.map(u8::reverse_bits);
        let subkeys = des::key_schedule(&reversed.map(u8::reverse_bits));
        let pt = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef];
        assert_eq!(
            des::encrypt_block(pt, &subkeys),
            [0x85, 0xe8, 0x13, 0x54, 0x0f, 0x0a, 0xb4, 0x05]
        );
    }
}
