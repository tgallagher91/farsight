//! BGRA to I420 in BT.709 limited range, the colour space `vp9.rs` signals.
//! Odd sizes work: chroma planes are `ceil(w/2) x ceil(h/2)`, as libvpx expects, and the
//! last column and row of chroma cover one pixel instead of two.

use crate::platform::Frame;
use yuv::{BufferStoreMut, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix};

/// One tightly packed I420 image.
#[derive(Default)]
pub struct I420 {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl I420 {
    /// Converts `frame` into this image, reusing its buffers.
    pub fn convert(&mut self, frame: &Frame<'_>) -> Result<(), String> {
        let (w, h) = (frame.width, frame.height);
        let need = (h as usize)
            .checked_sub(1)
            .map(|rows| rows * frame.stride + w as usize * 4);
        if w == 0 || frame.stride < w as usize * 4 || need.is_none_or(|n| frame.bgra.len() < n) {
            return Err(format!("bad frame {w}x{h}, stride {}", frame.stride));
        }
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        self.y.resize((w * h) as usize, 0);
        self.u.resize((cw * ch) as usize, 0);
        self.v.resize((cw * ch) as usize, 0);
        (self.width, self.height) = (w, h);
        let mut img = YuvPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(&mut self.y),
            y_stride: w,
            u_plane: BufferStoreMut::Borrowed(&mut self.u),
            u_stride: cw,
            v_plane: BufferStoreMut::Borrowed(&mut self.v),
            v_stride: cw,
            width: w,
            height: h,
        };
        yuv::bgra_to_yuv420(
            &mut img,
            frame.bgra,
            frame.stride as u32,
            YuvRange::Limited,
            YuvStandardMatrix::Bt709,
            YuvConversionMode::Balanced,
        )
        .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bt709_limited_range_at_an_odd_size() {
        // 3x3 with a padded stride: red, white, black on the first row, the rest blue.
        let (w, h, stride) = (3u32, 3u32, 16usize);
        let mut bgra = vec![0u8; stride * 2 + 12];
        for r in 0..3 {
            for c in 0..3 {
                let px = match (r, c) {
                    (0, 0) => [0, 0, 255, 255],
                    (0, 1) => [255, 255, 255, 255],
                    (0, 2) => [0, 0, 0, 255],
                    _ => [255, 0, 0, 255],
                };
                bgra[r * stride + c * 4..][..4].copy_from_slice(&px);
            }
        }
        let mut img = I420::default();
        let frame = Frame {
            width: w,
            height: h,
            stride,
            bgra: &bgra,
        };
        img.convert(&frame).unwrap();
        assert_eq!((img.y.len(), img.u.len(), img.v.len()), (9, 4, 4));
        // Within rounding of the exact values. Y: red 62.6 in BT.709 (81.5 in BT.601),
        // white 235, black 16, blue 31.8.
        let near = |a: u8, b: u8| a.abs_diff(b) <= 1;
        let want = [(0, 63), (1, 235), (2, 16), (8, 32)];
        assert!(want.iter().all(|&(i, y)| near(img.y[i], y)), "{:?}", img.y);
        // The bottom-right chroma sample covers one blue pixel: Cb 240, Cr 117.7.
        assert!(
            near(img.u[3], 240) && near(img.v[3], 118),
            "{:?} {:?}",
            img.u,
            img.v
        );
        // The top-right one covers black over blue: neutral and blue averaged.
        assert!(
            near(img.u[1], 184) && near(img.v[1], 123),
            "{:?} {:?}",
            img.u,
            img.v
        );

        let short = Frame {
            bgra: &bgra[..bgra.len() - 1],
            ..frame
        };
        assert!(img.convert(&short).is_err());
    }
}
