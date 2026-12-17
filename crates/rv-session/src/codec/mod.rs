//! Pure RFB rectangle decoders.
//!
//! Decoders read network bytes asynchronously and produce a [`DecodedRect`]
//! without holding the framebuffer lock; applying the decoded operations to
//! [`Framebuffer`] is pure synchronous memory work.

mod rle;
mod tight;

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::SessionError;
use crate::compositor::Framebuffer;
use crate::rfb::{Encoding, Rect, skip_bytes};

/// Maximum single-rectangle uncompressed byte budget (256 MiB: covers 8K and
/// dual-6K Retina displays while bounding hostile dimensions).
const MAX_RECT_BYTES: usize = 256 * 1024 * 1024;
/// Maximum compressed payload for a single ZRLE/Tight rectangle.
const MAX_COMPRESSED_BYTES: usize = 128 * 1024 * 1024;

/// Persistent per-session decompression state required by ZRLE and Tight.
pub struct DecoderState {
    zrle: flate2::Decompress,
    tight: tight::TightState,
}

impl Default for DecoderState {
    fn default() -> Self {
        Self::new()
    }
}

impl DecoderState {
    pub fn new() -> Self {
        Self {
            zrle: flate2::Decompress::new(true),
            tight: tight::TightState::new(),
        }
    }
}

/// Decoded operations ready to be applied synchronously to [`Framebuffer`].
pub enum DecodedRect {
    Blit { rect: Rect, bgra: Vec<u8> },
    Fill { rect: Rect, bgra: [u8; 4] },
    Copy { dst: Rect, src: Rect },
    Batch(Vec<DecodedOp>),
    Resized { width: u16, height: u16 },
    Ignored,
}

pub enum DecodedOp {
    Blit { rect: Rect, bgra: Vec<u8> },
    Fill { rect: Rect, bgra: [u8; 4] },
}

/// Effect of applying one decoded rectangle to the framebuffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RectOutcome {
    Dirty,
    Resized { width: u16, height: u16 },
    Ignored,
}

impl DecodedRect {
    pub fn apply(self, fb: &mut Framebuffer) -> RectOutcome {
        match self {
            Self::Blit { rect, bgra } => {
                fb.blit(rect, &bgra);
                RectOutcome::Dirty
            }
            Self::Fill { rect, bgra } => {
                fb.fill_rect(rect, bgra);
                RectOutcome::Dirty
            }
            Self::Copy { dst, src } => {
                fb.copy_rect(dst, src);
                RectOutcome::Dirty
            }
            Self::Batch(ops) => {
                let mut dirty = false;
                for op in ops {
                    match op {
                        DecodedOp::Blit { rect, bgra } => fb.blit(rect, &bgra),
                        DecodedOp::Fill { rect, bgra } => fb.fill_rect(rect, bgra),
                    }
                    dirty = true;
                }
                if dirty {
                    RectOutcome::Dirty
                } else {
                    RectOutcome::Ignored
                }
            }
            Self::Resized { width, height } => {
                fb.resize(width, height);
                RectOutcome::Resized { width, height }
            }
            Self::Ignored => RectOutcome::Ignored,
        }
    }
}

/// Decode one RFB rectangle whose 12-byte header has already been parsed.
pub async fn decode_rect<R: AsyncRead + Unpin>(
    reader: &mut R,
    rect: Rect,
    encoding: i32,
    state: &mut DecoderState,
) -> Result<DecodedRect, SessionError> {
    if encoding == Encoding::Raw.code() {
        let bytes = rect_bgra_len(rect)?;
        let mut bgra = vec![0u8; bytes];
        reader
            .read_exact(&mut bgra)
            .await
            .map_err(SessionError::from_io)?;
        Ok(DecodedRect::Blit { rect, bgra })
    } else if encoding == Encoding::CopyRect.code() {
        let _ = rect_bgra_len(rect)?;
        let src_x = reader.read_u16().await.map_err(SessionError::from_io)?;
        let src_y = reader.read_u16().await.map_err(SessionError::from_io)?;
        Ok(DecodedRect::Copy {
            dst: rect,
            src: Rect {
                x: src_x,
                y: src_y,
                width: rect.width,
                height: rect.height,
            },
        })
    } else if encoding == Encoding::Trle.code() {
        let _ = rect_bgra_len(rect)?;
        Ok(DecodedRect::Batch(rle::decode_trle(reader, rect).await?))
    } else if encoding == Encoding::Zrle.code() {
        let _ = rect_bgra_len(rect)?;
        Ok(DecodedRect::Batch(
            rle::decode_zrle(reader, rect, &mut state.zrle).await?,
        ))
    } else if encoding == Encoding::Tight.code() {
        tight::decode_tight(reader, rect, &mut state.tight).await
    } else if encoding == Encoding::DesktopSize.code() {
        let _ = rect_bgra_len(rect)?;
        Ok(DecodedRect::Resized {
            width: rect.width,
            height: rect.height,
        })
    } else if encoding == Encoding::Cursor.code() {
        // Not advertised, but skip cleanly if a server sends one anyway.
        let pixels = rect_bgra_len(rect)?;
        let mask_row = usize::from(rect.width).div_ceil(8);
        let mask = mask_row.saturating_mul(usize::from(rect.height));
        skip_bytes(reader, pixels.saturating_add(mask)).await?;
        Ok(DecodedRect::Ignored)
    } else {
        Err(SessionError::Vnc(format!(
            "unsupported rectangle encoding {encoding}"
        )))
    }
}

pub(crate) fn check_dimensions(width: u16, height: u16) -> Result<usize, SessionError> {
    let bytes = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| SessionError::Vnc("rectangle dimensions overflow".into()))?;
    if bytes > MAX_RECT_BYTES {
        return Err(SessionError::Vnc(format!(
            "rectangle size {bytes} exceeds limit"
        )));
    }
    Ok(bytes)
}

pub(super) fn rect_bgra_len(rect: Rect) -> Result<usize, SessionError> {
    check_dimensions(rect.width, rect.height)
}

/// Inflate `compressed` into a persistent zlib stream (`FlushDecompress::Sync`)
/// until all input is consumed. Used by ZRLE and Tight.
pub(super) fn inflate_persistent(
    decompressor: &mut flate2::Decompress,
    compressed: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, SessionError> {
    let mut out = Vec::with_capacity(compressed.len().min(max_output));
    let mut in_off = 0usize;
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let before_in = decompressor.total_in();
        let before_out = decompressor.total_out();
        let status = decompressor
            .decompress(
                &compressed[in_off..],
                &mut chunk,
                flate2::FlushDecompress::Sync,
            )
            .map_err(|e| SessionError::Vnc(format!("zlib decode error: {e}")))?;
        let consumed = (decompressor.total_in() - before_in) as usize;
        let produced = (decompressor.total_out() - before_out) as usize;
        in_off += consumed;
        if out.len().saturating_add(produced) > max_output {
            return Err(SessionError::Vnc(
                "decompressed rectangle exceeds size limit".into(),
            ));
        }
        out.extend_from_slice(&chunk[..produced]);
        if status == flate2::Status::StreamEnd {
            break;
        }
        if consumed == 0 && produced == 0 {
            if in_off >= compressed.len() {
                break;
            }
            return Err(SessionError::Vnc(
                "zlib stream stalled before consuming rectangle payload".into(),
            ));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn raw_copy_and_desktop_size_decode() {
        let mut fb = Framebuffer::default();
        let mut state = DecoderState::new();
        let (mut reader, mut writer) = tokio::io::duplex(4096);

        let resize = Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        };
        let outcome = decode_rect(
            &mut reader,
            resize,
            Encoding::DesktopSize.code(),
            &mut state,
        )
        .await
        .unwrap()
        .apply(&mut fb);
        assert_eq!(
            outcome,
            RectOutcome::Resized {
                width: 4,
                height: 4
            }
        );

        let px = [10u8, 20, 30, 255];
        writer.write_all(&px).await.unwrap();
        // CopyRect source (1, 1)
        writer.write_all(&1u16.to_be_bytes()).await.unwrap();
        writer.write_all(&1u16.to_be_bytes()).await.unwrap();

        decode_rect(
            &mut reader,
            Rect {
                x: 1,
                y: 1,
                width: 1,
                height: 1,
            },
            Encoding::Raw.code(),
            &mut state,
        )
        .await
        .unwrap()
        .apply(&mut fb);
        decode_rect(
            &mut reader,
            Rect {
                x: 3,
                y: 2,
                width: 1,
                height: 1,
            },
            Encoding::CopyRect.code(),
            &mut state,
        )
        .await
        .unwrap()
        .apply(&mut fb);
        assert_eq!(&fb.pixels[(2 * 4 + 3) * 4..(2 * 4 + 4) * 4], &px);
    }

    #[tokio::test]
    async fn dimensions_allow_6k_retina_and_reject_hostile_sizes() {
        // Apple Pro Display XDR (6016×3384) and dual-5K must be accepted.
        assert!(check_dimensions(6016, 3384).is_ok());
        assert!(check_dimensions(10240, 2880).is_ok());
        // Hostile 65535×65535 (16 GiB) must be rejected before allocating.
        let mut state = DecoderState::new();
        let mut empty: &[u8] = &[0, 0, 0, 0];
        let huge = Rect {
            x: 0,
            y: 0,
            width: u16::MAX,
            height: u16::MAX,
        };
        assert!(
            decode_rect(&mut empty, huge, Encoding::CopyRect.code(), &mut state)
                .await
                .is_err()
        );
        assert!(
            decode_rect(&mut empty, huge, Encoding::DesktopSize.code(), &mut state)
                .await
                .is_err()
        );
    }
}
