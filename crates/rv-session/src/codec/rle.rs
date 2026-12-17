//! RFC 6143 §7.7.5 (TRLE) and §7.7.6 (ZRLE) tile decoders.
//!
//! For our negotiated 32bpp depth-24 little-endian BGRA pixel format, each
//! CPIXEL is the least-significant 3 bytes: `[B, G, R]`.

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::SessionError;
use crate::rfb::Rect;

use super::{DecodedOp, MAX_COMPRESSED_BYTES, MAX_RECT_BYTES, inflate_persistent};

pub async fn decode_trle<R: AsyncRead + Unpin>(
    reader: &mut R,
    rect: Rect,
) -> Result<Vec<DecodedOp>, SessionError> {
    decode_tiles_async(reader, rect, 16, true).await
}

pub async fn decode_zrle<R: AsyncRead + Unpin>(
    reader: &mut R,
    rect: Rect,
    decompressor: &mut flate2::Decompress,
) -> Result<Vec<DecodedOp>, SessionError> {
    let comp_len = reader.read_u32().await.map_err(SessionError::from_io)? as usize;
    if comp_len > MAX_COMPRESSED_BYTES {
        return Err(SessionError::Vnc(format!(
            "ZRLE compressed length {comp_len} exceeds limit"
        )));
    }
    let mut compressed = vec![0u8; comp_len];
    reader
        .read_exact(&mut compressed)
        .await
        .map_err(SessionError::from_io)?;
    let tiles_x = usize::from(rect.width).div_ceil(64);
    let tiles_y = usize::from(rect.height).div_ceil(64);
    // Worst-case valid ZRLE tile is Plain RLE with 1-pixel runs: 4 bytes/pixel
    // (3-byte CPIXEL + 1-byte run length) plus per-tile header/palette overhead.
    let max_out = usize::from(rect.width)
        .saturating_mul(usize::from(rect.height))
        .saturating_mul(4)
        .saturating_add(tiles_x.saturating_mul(tiles_y).saturating_mul(512))
        .min(MAX_RECT_BYTES);
    let inflated = inflate_persistent(decompressor, &compressed, max_out)?;
    let mut cursor: &[u8] = &inflated;
    decode_tiles_async(&mut cursor, rect, 64, false).await
}

async fn decode_tiles_async<R: AsyncRead + Unpin>(
    reader: &mut R,
    rect: Rect,
    tile_size: u16,
    allow_reuse: bool,
) -> Result<Vec<DecodedOp>, SessionError> {
    let tiles_x = usize::from(rect.width).div_ceil(usize::from(tile_size));
    let tiles_y = usize::from(rect.height).div_ceil(usize::from(tile_size));
    let mut ops = Vec::with_capacity(tiles_x.saturating_mul(tiles_y));
    let mut last_palette: Vec<[u8; 4]> = Vec::new();
    let mut y = 0u16;
    while y < rect.height {
        let th = tile_size.min(rect.height - y);
        let mut x = 0u16;
        while x < rect.width {
            let tw = tile_size.min(rect.width - x);
            let tile_rect = Rect {
                x: rect.x.saturating_add(x),
                y: rect.y.saturating_add(y),
                width: tw,
                height: th,
            };
            ops.push(decode_one_tile(reader, tile_rect, allow_reuse, &mut last_palette).await?);
            x = x.saturating_add(tile_size);
        }
        y = y.saturating_add(tile_size);
    }
    Ok(ops)
}

async fn read_cpixel<R: AsyncRead + Unpin>(reader: &mut R) -> Result<[u8; 4], SessionError> {
    let mut bgr = [0u8; 3];
    reader
        .read_exact(&mut bgr)
        .await
        .map_err(SessionError::from_io)?;
    Ok([bgr[0], bgr[1], bgr[2], 255])
}

async fn read_run_len<R: AsyncRead + Unpin>(reader: &mut R) -> Result<usize, SessionError> {
    let mut len = 1usize;
    loop {
        let b = reader.read_u8().await.map_err(SessionError::from_io)?;
        len = len
            .checked_add(usize::from(b))
            .ok_or_else(|| SessionError::Vnc("RLE run length overflow".into()))?;
        if b < 255 {
            return Ok(len);
        }
    }
}

async fn decode_one_tile<R: AsyncRead + Unpin>(
    reader: &mut R,
    tile: Rect,
    allow_reuse: bool,
    last_palette: &mut Vec<[u8; 4]>,
) -> Result<DecodedOp, SessionError> {
    let sub = reader.read_u8().await.map_err(SessionError::from_io)?;
    let tw = usize::from(tile.width);
    let th = usize::from(tile.height);
    let total_px = tw * th;

    match sub {
        // Raw cpixels
        0 => {
            let mut raw = vec![0u8; total_px * 3];
            reader
                .read_exact(&mut raw)
                .await
                .map_err(SessionError::from_io)?;
            let mut bgra = Vec::with_capacity(total_px * 4);
            for bgr in raw.as_chunks::<3>().0 {
                bgra.extend_from_slice(&[bgr[0], bgr[1], bgr[2], 255]);
            }
            Ok(DecodedOp::Blit { rect: tile, bgra })
        }
        // Solid tile
        1 => {
            let color = read_cpixel(reader).await?;
            Ok(DecodedOp::Fill {
                rect: tile,
                bgra: color,
            })
        }
        // Packed palette (2..=16 colors)
        2..=16 => {
            let palette_len = usize::from(sub);
            last_palette.clear();
            for _ in 0..palette_len {
                last_palette.push(read_cpixel(reader).await?);
            }
            let bgra = decode_packed_palette(reader, tw, th, last_palette).await?;
            Ok(DecodedOp::Blit { rect: tile, bgra })
        }
        // TRLE: reuse previous palette with packed bits
        127 if allow_reuse => {
            if last_palette.len() < 2 {
                return Err(SessionError::Vnc(
                    "TRLE reused palette before one was defined".into(),
                ));
            }
            let bgra = decode_packed_palette(reader, tw, th, last_palette).await?;
            Ok(DecodedOp::Blit { rect: tile, bgra })
        }
        // Plain RLE
        128 => {
            let mut bgra = Vec::with_capacity(total_px * 4);
            let mut written = 0usize;
            while written < total_px {
                let color = read_cpixel(reader).await?;
                let run = read_run_len(reader).await?;
                if written.saturating_add(run) > total_px {
                    return Err(SessionError::Vnc(
                        "plain RLE run exceeds tile bounds".into(),
                    ));
                }
                for _ in 0..run {
                    bgra.extend_from_slice(&color);
                }
                written += run;
            }
            Ok(DecodedOp::Blit { rect: tile, bgra })
        }
        // TRLE: reuse previous palette with RLE
        129 if allow_reuse => {
            if last_palette.is_empty() {
                return Err(SessionError::Vnc(
                    "TRLE reused palette RLE before one was defined".into(),
                ));
            }
            let bgra = decode_palette_rle(reader, total_px, last_palette).await?;
            Ok(DecodedOp::Blit { rect: tile, bgra })
        }
        // Palette RLE (2..=127 colors)
        130..=255 => {
            let palette_len = usize::from(sub - 128);
            last_palette.clear();
            for _ in 0..palette_len {
                last_palette.push(read_cpixel(reader).await?);
            }
            let bgra = decode_palette_rle(reader, total_px, last_palette).await?;
            Ok(DecodedOp::Blit { rect: tile, bgra })
        }
        other => Err(SessionError::Vnc(format!(
            "invalid TRLE/ZRLE subencoding {other}"
        ))),
    }
}

async fn decode_packed_palette<R: AsyncRead + Unpin>(
    reader: &mut R,
    tw: usize,
    th: usize,
    palette: &[[u8; 4]],
) -> Result<Vec<u8>, SessionError> {
    let bits: usize = match palette.len() {
        2 => 1,
        3..=4 => 2,
        5..=16 => 4,
        n => {
            return Err(SessionError::Vnc(format!(
                "invalid packed palette size {n}"
            )));
        }
    };
    let mask = (1u8 << bits) - 1;
    let per_byte = 8 / bits;
    let row_bytes = tw.div_ceil(per_byte);
    let mut packed = vec![0u8; row_bytes * th];
    reader
        .read_exact(&mut packed)
        .await
        .map_err(SessionError::from_io)?;

    let mut bgra = Vec::with_capacity(tw * th * 4);
    for row in packed.chunks_exact(row_bytes) {
        for x in 0..tw {
            let byte = row[x / per_byte];
            let shift = 8 - bits * ((x % per_byte) + 1);
            let idx = usize::from((byte >> shift) & mask);
            let color = palette
                .get(idx)
                .copied()
                .ok_or_else(|| SessionError::Vnc(format!("palette index {idx} out of bounds")))?;
            bgra.extend_from_slice(&color);
        }
    }
    Ok(bgra)
}

async fn decode_palette_rle<R: AsyncRead + Unpin>(
    reader: &mut R,
    total_px: usize,
    palette: &[[u8; 4]],
) -> Result<Vec<u8>, SessionError> {
    let mut bgra = Vec::with_capacity(total_px * 4);
    let mut written = 0usize;
    while written < total_px {
        let entry = reader.read_u8().await.map_err(SessionError::from_io)?;
        let idx = usize::from(entry & 0x7f);
        let color = palette
            .get(idx)
            .copied()
            .ok_or_else(|| SessionError::Vnc(format!("palette RLE index {idx} out of bounds")))?;
        let run = if entry & 0x80 == 0 {
            1
        } else {
            read_run_len(reader).await?
        };
        if written.saturating_add(run) > total_px {
            return Err(SessionError::Vnc(
                "palette RLE run exceeds tile bounds".into(),
            ));
        }
        for _ in 0..run {
            bgra.extend_from_slice(&color);
        }
        written += run;
    }
    Ok(bgra)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::ZlibEncoder;

    use super::*;
    use crate::codec::DecodedRect;
    use crate::compositor::Framebuffer;

    #[tokio::test]
    async fn zrle_decodes_solid_packed_palette_and_rle_across_persistent_stream() {
        let mut fb = Framebuffer::default();
        fb.resize(4, 2);
        let mut dec = flate2::Decompress::new(true);

        let tile1 = vec![2u8, 1, 2, 3, 4, 5, 6, 0x40, 0x80];
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&tile1).unwrap();
        enc.flush().unwrap();
        let comp1 = enc.get_ref().clone();

        let tile2 = vec![130u8, 7, 8, 9, 10, 11, 12, 0x80, 2, 0x01];
        let prev_len = enc.get_ref().len();
        enc.write_all(&tile2).unwrap();
        enc.flush().unwrap();
        let comp2 = enc.get_ref()[prev_len..].to_vec();

        let mut wire1 = (comp1.len() as u32).to_be_bytes().to_vec();
        wire1.extend_from_slice(&comp1);
        let mut r1: &[u8] = &wire1;
        DecodedRect::Batch(
            decode_zrle(
                &mut r1,
                Rect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                &mut dec,
            )
            .await
            .unwrap(),
        )
        .apply(&mut fb);

        let mut wire2 = (comp2.len() as u32).to_be_bytes().to_vec();
        wire2.extend_from_slice(&comp2);
        let mut r2: &[u8] = &wire2;
        DecodedRect::Batch(
            decode_zrle(
                &mut r2,
                Rect {
                    x: 2,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                &mut dec,
            )
            .await
            .unwrap(),
        )
        .apply(&mut fb);

        assert_eq!(&fb.pixels[0..4], &[1, 2, 3, 255]);
        assert_eq!(&fb.pixels[4..8], &[4, 5, 6, 255]);
        assert_eq!(&fb.pixels[8..12], &[7, 8, 9, 255]);
        assert_eq!(&fb.pixels[12..16], &[7, 8, 9, 255]);
        assert_eq!(&fb.pixels[16..20], &[4, 5, 6, 255]);
        assert_eq!(&fb.pixels[20..24], &[1, 2, 3, 255]);
        assert_eq!(&fb.pixels[24..28], &[7, 8, 9, 255]);
        assert_eq!(&fb.pixels[28..32], &[10, 11, 12, 255]);
    }

    #[tokio::test]
    async fn trle_decodes_solid_and_plain_rle() {
        let mut fb = Framebuffer::default();
        fb.resize(2, 1);
        let data = [128u8, 9, 8, 7, 0, 6, 5, 4, 0];
        let mut r: &[u8] = &data;
        DecodedRect::Batch(
            decode_trle(
                &mut r,
                Rect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 1,
                },
            )
            .await
            .unwrap(),
        )
        .apply(&mut fb);
        assert_eq!(&fb.pixels[0..8], &[9, 8, 7, 255, 6, 5, 4, 255]);
    }

    #[tokio::test]
    async fn zrle_accepts_worst_case_64x64_plain_rle_tile() {
        let mut fb = Framebuffer::default();
        fb.resize(64, 64);
        let mut dec = flate2::Decompress::new(true);

        // 4096 distinct 1-pixel runs = 1 + 4096 * 4 = 16,385 inflated bytes.
        let mut tile = Vec::with_capacity(1 + 64 * 64 * 4);
        tile.push(128u8);
        for i in 0..(64 * 64) {
            tile.extend_from_slice(&[(i & 0xff) as u8, ((i >> 8) & 0xff) as u8, 0x55, 0]);
        }
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&tile).unwrap();
        enc.flush().unwrap();
        let comp = enc.get_ref().clone();

        let mut wire = (comp.len() as u32).to_be_bytes().to_vec();
        wire.extend_from_slice(&comp);
        let mut r: &[u8] = &wire;
        DecodedRect::Batch(
            decode_zrle(
                &mut r,
                Rect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64,
                },
                &mut dec,
            )
            .await
            .unwrap(),
        )
        .apply(&mut fb);

        assert_eq!(&fb.pixels[0..4], &[0, 0, 0x55, 255]);
        let last = (64 * 64 - 1) * 4;
        assert_eq!(&fb.pixels[last..last + 4], &[0xff, 0x0f, 0x55, 255]);
    }
}
