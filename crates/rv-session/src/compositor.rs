use crate::rfb::Rect;

/// CPU-side framebuffer composed from RFB rects.
///
/// Pixels are stored as packed BGRA8 (the format the session negotiates with
/// the server and the layout GPUI uploads directly), so the UI thread never
/// has to touch individual bytes: it clones the buffer and hands it to the
/// renderer.
#[derive(Debug, Clone, Default)]
pub struct Framebuffer {
    pub width: u16,
    pub height: u16,
    /// Packed BGRA8, row-major.
    pub pixels: Vec<u8>,
    pub generation: u64,
}

impl Framebuffer {
    pub fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        self.pixels = vec![0; width as usize * height as usize * 4];
        self.generation = self.generation.wrapping_add(1);
    }

    /// Copy a rect of packed 4-byte BGRA pixels into place.
    pub fn blit(&mut self, rect: Rect, data: &[u8]) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let rw = rect.width as usize;
        let rh = rect.height as usize;
        let expected = rw.saturating_mul(rh).saturating_mul(4);
        if data.len() < expected || rw == 0 || rh == 0 {
            return;
        }
        for row in 0..rh {
            let dy = rect.y as usize + row;
            if dy >= h {
                break;
            }
            let dx = rect.x as usize;
            if dx >= w {
                break;
            }
            let copy_w = rw.min(w - dx);
            let src_off = row * rw * 4;
            let dst_off = (dy * w + dx) * 4;
            let bytes = copy_w * 4;
            if src_off + bytes <= data.len() && dst_off + bytes <= self.pixels.len() {
                self.pixels[dst_off..dst_off + bytes]
                    .copy_from_slice(&data[src_off..src_off + bytes]);
            }
        }
        self.generation = self.generation.wrapping_add(1);
    }

    /// Fill a rectangle with one packed BGRA pixel without intermediate allocations.
    pub fn fill_rect(&mut self, rect: Rect, bgra: [u8; 4]) {
        if self.width == 0 || self.height == 0 || rect.width == 0 || rect.height == 0 {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let dx = rect.x as usize;
        if dx >= w {
            return;
        }
        let copy_w = (rect.width as usize).min(w - dx);
        for row in 0..rect.height as usize {
            let dy = rect.y as usize + row;
            if dy >= h {
                break;
            }
            let start = (dy * w + dx) * 4;
            let end = start + copy_w * 4;
            if end <= self.pixels.len() {
                for px in self.pixels[start..end].as_chunks_mut::<4>().0 {
                    px.copy_from_slice(&bgra);
                }
            }
        }
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn copy_rect(&mut self, dst: Rect, src: Rect) {
        let w = self.width as usize;
        let h = self.height as usize;
        let rw = src.width.min(dst.width) as usize;
        let rh = src.height.min(dst.height) as usize;
        if rw == 0 || rh == 0 {
            return;
        }
        let mut tmp = vec![0u8; rw * rh * 4];
        for row in 0..rh {
            let sy = src.y as usize + row;
            let sx = src.x as usize;
            if sy >= h || sx >= w {
                continue;
            }
            let copy_w = rw.min(w - sx);
            let src_off = (sy * w + sx) * 4;
            let dst_off = row * rw * 4;
            let bytes = copy_w * 4;
            tmp[dst_off..dst_off + bytes].copy_from_slice(&self.pixels[src_off..src_off + bytes]);
        }
        self.blit(dst, &tmp);
    }

    /// Downscaled PNG preview for the address-book card.
    pub fn thumbnail_png(&self, max_w: u32) -> Option<Vec<u8>> {
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let mut rgba = self.pixels.clone();
        swap_red_blue(&mut rgba);
        let img = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(
            self.width.into(),
            self.height.into(),
            rgba,
        )?;
        let scaled = if u32::from(self.width) > max_w {
            let new_h = (u32::from(self.height) * max_w / u32::from(self.width)).max(1);
            image::imageops::resize(&img, max_w, new_h, image::imageops::FilterType::Triangle)
        } else {
            img
        };
        let mut out = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut out);
        image::ImageEncoder::write_image(
            encoder,
            &scaled,
            scaled.width(),
            scaled.height(),
            image::ExtendedColorType::Rgba8,
        )
        .ok()?;
        Some(out)
    }
}

/// BGRA ↔ RGBA in place.
fn swap_red_blue(pixels: &mut [u8]) {
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blit_and_copy() {
        let mut fb = Framebuffer::default();
        fb.resize(4, 4);
        let px = [10, 20, 30, 255];
        fb.blit(
            Rect {
                x: 1,
                y: 1,
                width: 1,
                height: 1,
            },
            &px,
        );
        assert_eq!(&fb.pixels[(4 + 1) * 4..(4 + 2) * 4], &px);

        fb.copy_rect(
            Rect {
                x: 2,
                y: 2,
                width: 1,
                height: 1,
            },
            Rect {
                x: 1,
                y: 1,
                width: 1,
                height: 1,
            },
        );
        assert_eq!(&fb.pixels[(2 * 4 + 2) * 4..(2 * 4 + 3) * 4], &px);
    }

    #[test]
    fn fill_rect_paints_in_place() {
        let mut fb = Framebuffer::default();
        fb.resize(4, 4);
        let px = [1, 2, 3, 255];
        fb.fill_rect(
            Rect {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            },
            px,
        );
        assert_eq!(&fb.pixels[(4 + 1) * 4..(4 + 2) * 4], &px);
        assert_eq!(&fb.pixels[(2 * 4 + 2) * 4..(2 * 4 + 3) * 4], &px);
        assert_eq!(&fb.pixels[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn oversized_rect_is_clipped() {
        let mut fb = Framebuffer::default();
        fb.resize(2, 2);
        let data = vec![0xaa; 4 * 4 * 4];
        fb.blit(
            Rect {
                x: 1,
                y: 1,
                width: 4,
                height: 4,
            },
            &data,
        );
        assert_eq!(&fb.pixels[(2 + 1) * 4..(2 + 2) * 4], &[0xaa; 4]);
    }

    #[test]
    fn thumbnail_swaps_back_to_rgba() {
        let mut fb = Framebuffer::default();
        fb.resize(2, 2);
        // BGRA red = [0, 0, 255, 255].
        fb.blit(
            Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
            &[0, 0, 255, 255].repeat(4),
        );
        let png = fb.thumbnail_png(100).unwrap();
        let img = image::load_from_memory(&png).unwrap().into_rgba8();
        assert_eq!(img.get_pixel(0, 0).0, [255, 0, 0, 255]);
    }
}
