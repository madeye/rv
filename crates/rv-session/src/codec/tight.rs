//! RFB Tight encoding decoder (encoding 7).
//!
//! For our negotiated 32bpp depth-24 true-colour pixel format (`red_max=255`,
//! `green_max=255`, `blue_max=255`), each TPIXEL on the wire is 3 bytes in
//! `[R, G, B]` order.

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::SessionError;
use crate::rfb::Rect;

use super::{DecodedRect, MAX_COMPRESSED_BYTES, inflate_persistent, rect_bgra_len};

/// Tight sends uncompressed data directly whenever the unencoded payload is
/// shorter than 12 bytes.
const MIN_COMPRESS_SIZE: usize = 12;

pub struct TightState {
    zlibs: [flate2::Decompress; 4],
}

impl TightState {
    pub fn new() -> Self {
        Self {
            zlibs: std::array::from_fn(|_| flate2::Decompress::new(true)),
        }
    }
}

pub async fn decode_tight<R: AsyncRead + Unpin>(
    reader: &mut R,
    rect: Rect,
    state: &mut TightState,
) -> Result<DecodedRect, SessionError> {
    let ctrl = reader.read_u8().await.map_err(SessionError::from_io)?;
    for (i, zlib) in state.zlibs.iter_mut().enumerate() {
        if (ctrl >> i) & 1 != 0 {
            zlib.reset(true);
        }
    }

    let mode = ctrl >> 4;
    match mode {
        // Fill
        0x08 => {
            let mut rgb = [0u8; 3];
            reader
                .read_exact(&mut rgb)
                .await
                .map_err(SessionError::from_io)?;
            Ok(DecodedRect::Fill {
                rect,
                bgra: [rgb[2], rgb[1], rgb[0], 255],
            })
        }
        // JPEG (decoded off the framebuffer lock)
        0x09 => {
            let _ = rect_bgra_len(rect)?;
            let jpeg = read_compact_data(reader).await?;
            match image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg) {
                Ok(img)
                    if img.width() == u32::from(rect.width)
                        && img.height() == u32::from(rect.height) =>
                {
                    let mut bgra = img.into_rgba8().into_raw();
                    for px in bgra.as_chunks_mut::<4>().0 {
                        px.swap(0, 2);
                    }
                    Ok(DecodedRect::Blit { rect, bgra })
                }
                _ => Ok(DecodedRect::Ignored),
            }
        }
        // Basic compression (stream id in bits 4..=5, optional filter bit 6)
        0x00..=0x07 => {
            let stream_id = usize::from(mode & 0x03);
            let filter = if (ctrl & 0x40) != 0 {
                reader.read_u8().await.map_err(SessionError::from_io)?
            } else {
                0
            };
            decode_basic(reader, rect, filter, &mut state.zlibs[stream_id]).await
        }
        other => Err(SessionError::Vnc(format!(
            "unsupported Tight compression mode 0x{other:x}"
        ))),
    }
}

async fn decode_basic<R: AsyncRead + Unpin>(
    reader: &mut R,
    rect: Rect,
    filter: u8,
    decompressor: &mut flate2::Decompress,
) -> Result<DecodedRect, SessionError> {
    let bgra_len = rect_bgra_len(rect)?;
    let w = usize::from(rect.width);
    let h = usize::from(rect.height);
    let pixels = w * h;

    let bgra = match filter {
        // Copy filter: packed [R, G, B]
        0 => {
            let raw = read_payload(reader, pixels * 3, decompressor).await?;
            let mut bgra = Vec::with_capacity(bgra_len);
            for rgb in raw.as_chunks::<3>().0 {
                bgra.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
            }
            bgra
        }
        // Palette filter
        1 => {
            let n_colors = usize::from(reader.read_u8().await.map_err(SessionError::from_io)?) + 1;
            let mut pal_bytes = vec![0u8; n_colors * 3];
            reader
                .read_exact(&mut pal_bytes)
                .await
                .map_err(SessionError::from_io)?;
            let palette: Vec<[u8; 4]> = pal_bytes
                .as_chunks::<3>()
                .0
                .iter()
                .map(|rgb| [rgb[2], rgb[1], rgb[0], 255])
                .collect();

            let mut bgra = Vec::with_capacity(bgra_len);
            if n_colors <= 2 {
                let row_bytes = w.div_ceil(8);
                let data = read_payload(reader, row_bytes * h, decompressor).await?;
                if row_bytes > 0 {
                    for row in data.chunks_exact(row_bytes) {
                        for x in 0..w {
                            let bit = (row[x / 8] >> (7 - (x % 8))) & 1;
                            let color = palette
                                .get(usize::from(bit))
                                .copied()
                                .unwrap_or([0, 0, 0, 255]);
                            bgra.extend_from_slice(&color);
                        }
                    }
                }
            } else {
                let data = read_payload(reader, pixels, decompressor).await?;
                for &idx in &data {
                    let color = palette.get(usize::from(idx)).copied().ok_or_else(|| {
                        SessionError::Vnc(format!("Tight palette index {idx} out of bounds"))
                    })?;
                    bgra.extend_from_slice(&color);
                }
            }
            bgra
        }
        // Gradient filter
        2 => {
            let deltas = read_payload(reader, pixels * 3, decompressor).await?;
            let mut prev_row = vec![[0u8; 3]; w];
            let mut curr_row = vec![[0u8; 3]; w];
            let mut bgra = Vec::with_capacity(bgra_len);
            for y in 0..h {
                for x in 0..w {
                    let off = (y * w + x) * 3;
                    let left = if x == 0 { [0; 3] } else { curr_row[x - 1] };
                    let up = prev_row[x];
                    let up_left = if x == 0 { [0; 3] } else { prev_row[x - 1] };
                    let mut rgb = [0u8; 3];
                    for c in 0..3 {
                        let est = i32::from(left[c]) + i32::from(up[c]) - i32::from(up_left[c]);
                        let clamped = est.clamp(0, 255) as u8;
                        rgb[c] = clamped.wrapping_add(deltas[off + c]);
                    }
                    curr_row[x] = rgb;
                    bgra.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
                }
                std::mem::swap(&mut prev_row, &mut curr_row);
            }
            bgra
        }
        other => {
            return Err(SessionError::Vnc(format!(
                "unsupported Tight filter {other}"
            )));
        }
    };
    Ok(DecodedRect::Blit { rect, bgra })
}

async fn read_payload<R: AsyncRead + Unpin>(
    reader: &mut R,
    expected: usize,
    decompressor: &mut flate2::Decompress,
) -> Result<Vec<u8>, SessionError> {
    if expected < MIN_COMPRESS_SIZE {
        let mut raw = vec![0u8; expected];
        reader
            .read_exact(&mut raw)
            .await
            .map_err(SessionError::from_io)?;
        return Ok(raw);
    }
    let compressed = read_compact_data(reader).await?;
    let inflated = inflate_persistent(decompressor, &compressed, expected)?;
    if inflated.len() != expected {
        return Err(SessionError::Vnc(format!(
            "Tight payload inflated to {} bytes, expected {expected}",
            inflated.len()
        )));
    }
    Ok(inflated)
}

async fn read_compact_data<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, SessionError> {
    let b0 = reader.read_u8().await.map_err(SessionError::from_io)?;
    let mut len = usize::from(b0 & 0x7f);
    if b0 & 0x80 != 0 {
        let b1 = reader.read_u8().await.map_err(SessionError::from_io)?;
        len |= usize::from(b1 & 0x7f) << 7;
        if b1 & 0x80 != 0 {
            let b2 = reader.read_u8().await.map_err(SessionError::from_io)?;
            len |= usize::from(b2) << 14;
        }
    }
    if len > MAX_COMPRESSED_BYTES {
        return Err(SessionError::Vnc(format!(
            "Tight compact payload length {len} exceeds limit"
        )));
    }
    let mut data = vec![0u8; len];
    reader
        .read_exact(&mut data)
        .await
        .map_err(SessionError::from_io)?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::ZlibEncoder;

    use super::*;
    use crate::compositor::Framebuffer;

    #[tokio::test]
    async fn tight_fill_and_copy_swap_rgb_to_bgra() {
        let mut fb = Framebuffer::default();
        fb.resize(2, 2);
        let mut state = TightState::new();

        let fill = [0x80u8, 200, 100, 50];
        let mut r: &[u8] = &fill;
        decode_tight(
            &mut r,
            Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
            &mut state,
        )
        .await
        .unwrap()
        .apply(&mut fb);
        assert_eq!(&fb.pixels[0..4], &[50, 100, 200, 255]);

        let copy = [0x00u8, 10, 20, 30];
        let mut r: &[u8] = &copy;
        decode_tight(
            &mut r,
            Rect {
                x: 1,
                y: 1,
                width: 1,
                height: 1,
            },
            &mut state,
        )
        .await
        .unwrap()
        .apply(&mut fb);
        assert_eq!(&fb.pixels[12..16], &[30, 20, 10, 255]);
    }

    #[tokio::test]
    async fn tight_gradient_compressed() {
        let mut fb = Framebuffer::default();
        fb.resize(4, 2);
        let mut state = TightState::new();

        let deltas = [10u8, 0, 0, 10, 0, 0, 10, 0, 0, 10, 0, 0];
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&deltas).unwrap();
        enc.flush().unwrap();
        let comp = enc.get_ref().clone();
        let mut wire = vec![0x40u8, 2, comp.len() as u8];
        wire.extend_from_slice(&comp);
        let mut r: &[u8] = &wire;
        decode_tight(
            &mut r,
            Rect {
                x: 0,
                y: 0,
                width: 4,
                height: 1,
            },
            &mut state,
        )
        .await
        .unwrap()
        .apply(&mut fb);
        assert_eq!(&fb.pixels[0..4], &[0, 0, 10, 255]);
        assert_eq!(&fb.pixels[4..8], &[0, 0, 20, 255]);
        assert_eq!(&fb.pixels[8..12], &[0, 0, 30, 255]);
        assert_eq!(&fb.pixels[12..16], &[0, 0, 40, 255]);
    }

    #[tokio::test]
    async fn tight_zero_width_palette_does_not_panic() {
        let mut state = TightState::new();
        // ctrl=0x40 (filter present), filter=1 (palette), n_colors-1=1 (2 colors), 6 bytes palette
        let wire = [0x40u8, 1, 1, 1, 2, 3, 4, 5, 6];
        let mut r: &[u8] = &wire;
        let decoded = decode_tight(
            &mut r,
            Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 2,
            },
            &mut state,
        )
        .await
        .unwrap();
        assert!(matches!(decoded, DecodedRect::Blit { bgra, .. } if bgra.is_empty()));
        assert!(r.is_empty());
    }
}
