//! VP9 encoder over libvpx, set up like libwebrtc's real-time screen share:
//! no lag, CBR, screen tuning, row multithreading, and keyframes only on request.

use std::ffi::{CStr, c_int};

#[allow(
    non_upper_case_globals,
    non_camel_case_types,
    non_snake_case,
    dead_code,
    clippy::all
)]
mod sys {
    include!(env!("VPX_BINDINGS"));
}

/// Never place a keyframe on a timer. libvpx can still insert some with
/// `VPX_KF_DISABLED` unless the distance is huge as well (webm:1592).
const NO_AUTO_KEYFRAMES: u32 = i32::MAX as u32;

/// libvpx sizes each frame's budget from timestamp spacing, so an idle gap
/// would buy one huge frame. Like libwebrtc, run our own clock and cap the step.
const MAX_FRAME_STEP_MS: i64 = 100;

pub struct Packet {
    pub data: Vec<u8>,
    pub key: bool,
}

pub struct Encoder {
    // Boxed so the context libvpx initialised never moves.
    ctx: Box<sys::vpx_codec_ctx_t>,
    cfg: sys::vpx_codec_enc_cfg_t,
    last_pts: Option<i64>,
    clock_ms: i64,
}

impl Encoder {
    pub fn new(width: u32, height: u32, bitrate_kbps: u32) -> Result<Self, String> {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return Err(format!("unsupported size {width}x{height}"));
        }
        // Half the cores at most, so the person at the machine keeps the rest.
        let threads =
            std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).clamp(1, 8)) as u32;
        // SAFETY: both structs are plain C data for which all-zero is valid; libvpx fills them.
        let (mut cfg, mut ctx): (sys::vpx_codec_enc_cfg_t, Box<sys::vpx_codec_ctx_t>) =
            unsafe { (std::mem::zeroed(), Box::new(std::mem::zeroed())) };
        // SAFETY: `cfg` and `ctx` outlive the calls, and `ctx` is boxed, so the address that
        // libvpx keeps after init stays valid. A failed init leaves nothing to destroy.
        unsafe {
            let iface = sys::vpx_codec_vp9_cx();
            check(sys::vpx_codec_enc_config_default(iface, &mut cfg, 0), None)?;
            cfg.g_w = width;
            cfg.g_h = height;
            cfg.g_timebase = sys::vpx_rational { num: 1, den: 1000 };
            cfg.g_threads = threads;
            cfg.g_lag_in_frames = 0;
            cfg.g_error_resilient = 0;
            cfg.rc_end_usage = sys::VPX_CBR;
            cfg.rc_target_bitrate = bitrate_kbps;
            cfg.rc_dropframe_thresh = 0;
            cfg.rc_min_quantizer = 8;
            cfg.rc_max_quantizer = 52;
            cfg.rc_undershoot_pct = 50;
            cfg.rc_overshoot_pct = 50;
            cfg.rc_buf_initial_sz = 500;
            cfg.rc_buf_optimal_sz = 600;
            cfg.rc_buf_sz = 1000;
            cfg.kf_mode = sys::VPX_KF_DISABLED;
            cfg.kf_min_dist = NO_AUTO_KEYFRAMES;
            cfg.kf_max_dist = NO_AUTO_KEYFRAMES;
            let abi = sys::VPX_ENCODER_ABI_VERSION as c_int;
            check(
                sys::vpx_codec_enc_init_ver(&mut *ctx, iface, &cfg, 0, abi),
                None,
            )?;
        }
        let mut enc = Encoder {
            ctx,
            cfg,
            last_pts: None,
            clock_ms: 0,
        };
        let controls = [
            (sys::VP8E_SET_CPUUSED, 8),
            (
                sys::VP9E_SET_TUNE_CONTENT,
                sys::VP9E_CONTENT_SCREEN as c_int,
            ),
            (sys::VP9E_SET_ROW_MT, 1),
            (sys::VP9E_SET_TILE_COLUMNS, threads.ilog2() as c_int),
            (sys::VP8E_SET_STATIC_THRESHOLD, 1),
            // Signalled in the bitstream so the browser does not guess the matrix.
            (sys::VP9E_SET_COLOR_SPACE, sys::VPX_CS_BT_709 as c_int),
            (sys::VP9E_SET_COLOR_RANGE, sys::VPX_CR_STUDIO_RANGE as c_int),
        ];
        for (id, value) in controls {
            // SAFETY: every id here takes an int argument.
            let err = unsafe { sys::vpx_codec_control_(&mut *enc.ctx, id as c_int, value) };
            check(err, Some(&enc.ctx))?;
        }
        Ok(enc)
    }

    /// Encodes one tightly packed I420 frame. `pts_ms` must increase.
    pub fn encode(
        &mut self,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        pts_ms: i64,
        force_key: bool,
    ) -> Result<Vec<Packet>, String> {
        let (w, h) = (self.cfg.g_w, self.cfg.g_h);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        if y.len() != (w * h) as usize || u.len() != (cw * ch) as usize || v.len() != u.len() {
            return Err(format!("plane sizes do not match {w}x{h} I420"));
        }
        if self.last_pts.is_some_and(|last| pts_ms <= last) {
            return Err("pts must increase".into());
        }
        // The first frame assumes 30 fps.
        let step = self
            .last_pts
            .map_or(33, |last| (pts_ms - last).min(MAX_FRAME_STEP_MS));
        self.last_pts = Some(pts_ms);
        let clock = self.clock_ms;
        self.clock_ms += step;

        // SAFETY: all-zero is a valid vpx_image_t, and the planes were checked above.
        // libvpx only reads the planes, and only during vpx_codec_encode.
        let mut img: sys::vpx_image_t = unsafe { std::mem::zeroed() };
        // SAFETY: as above; `img` and `y` outlive the encode below.
        let wrapped = unsafe {
            sys::vpx_img_wrap(
                &mut img,
                sys::VPX_IMG_FMT_I420,
                w,
                h,
                1,
                y.as_ptr() as *mut u8,
            )
        };
        if wrapped.is_null() {
            return Err("libvpx: vpx_img_wrap failed".into());
        }
        img.planes[1] = u.as_ptr() as *mut u8;
        img.planes[2] = v.as_ptr() as *mut u8;
        img.stride = [w as c_int, cw as c_int, cw as c_int, 0];
        let flags = if force_key {
            sys::VPX_EFLAG_FORCE_KF as _
        } else {
            0
        };
        // SAFETY: the encoder is initialised and `img` points at planes of the size it says.
        let err = unsafe {
            sys::vpx_codec_encode(
                &mut *self.ctx,
                &img,
                clock,
                step as _,
                flags,
                sys::VPX_DL_REALTIME as _,
            )
        };
        check(err, Some(&self.ctx))?;

        let mut packets = Vec::new();
        let mut iter = std::ptr::null();
        loop {
            // SAFETY: libvpx returns null or a packet that stays valid until the next call.
            let pkt = unsafe { sys::vpx_codec_get_cx_data(&mut *self.ctx, &mut iter).as_ref() };
            let Some(pkt) = pkt else { break };
            if pkt.kind != sys::VPX_CODEC_CX_FRAME_PKT {
                continue;
            }
            // SAFETY: kind says the union holds a frame; buf points to sz bytes.
            let frame = unsafe { &pkt.data.frame };
            // SAFETY: as above.
            let data = unsafe { std::slice::from_raw_parts(frame.buf as *const u8, frame.sz) };
            packets.push(Packet {
                data: data.to_vec(),
                key: frame.flags & sys::VPX_FRAME_IS_KEY != 0,
            });
        }
        Ok(packets)
    }

    pub fn set_bitrate(&mut self, kbps: u32) -> Result<(), String> {
        self.cfg.rc_target_bitrate = kbps;
        // SAFETY: the context is initialised and libvpx copies the config.
        let err = unsafe { sys::vpx_codec_enc_config_set(&mut *self.ctx, &self.cfg) };
        check(err, Some(&self.ctx))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the context was initialised in new and is destroyed once.
        unsafe { sys::vpx_codec_destroy(&mut *self.ctx) };
    }
}

fn check(err: sys::vpx_codec_err_t, ctx: Option<&sys::vpx_codec_ctx_t>) -> Result<(), String> {
    if err == sys::VPX_CODEC_OK {
        return Ok(());
    }
    // SAFETY: libvpx returns static or context-owned C strings, or null for no detail.
    unsafe {
        let mut msg = CStr::from_ptr(sys::vpx_codec_err_to_string(err))
            .to_string_lossy()
            .into_owned();
        if let Some(detail) = ctx.map(|c| c.err_detail).filter(|d| !d.is_null()) {
            msg = format!("{msg}: {}", CStr::from_ptr(detail).to_string_lossy());
        }
        Err(format!("libvpx: {msg}"))
    }
}

/// A synthetic I420 frame: a vertically scrolling text-like texture, with a
/// block of fresh low-contrast noise, a quarter of the frame in size, moving across it.
pub fn test_frame(width: usize, height: usize, n: usize) -> [Vec<u8>; 3] {
    fn hash(mut x: u32) -> u32 {
        x = (x ^ (x >> 16)).wrapping_mul(0x7feb_352d);
        x = (x ^ (x >> 15)).wrapping_mul(0x846c_a68b);
        x ^ (x >> 16)
    }
    let (bw, bh) = (width / 4, height / 4);
    let bx = n * 8 % (width - bw + 1);
    let by = (height - bh) / 2;
    let mut y = vec![0; width * height];
    for (r, row) in y.chunks_exact_mut(width).enumerate() {
        for (c, px) in row.iter_mut().enumerate() {
            let in_block = (bx..bx + bw).contains(&c) && (by..by + bh).contains(&r);
            *px = if in_block {
                96 + (hash(((n * height + r) * width + c) as u32) % 64) as u8
            } else if hash(((((r + 3 * n) / 4) << 16) | (c / 4)) as u32).is_multiple_of(4) {
                30
            } else {
                230
            };
        }
    }
    let chroma = vec![128; width.div_ceil(2) * height.div_ceil(2)];
    [y, chroma.clone(), chroma]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_one_packet_per_frame_with_requested_keyframes_and_bitrate() {
        let (w, h) = (640, 360);
        let mut enc = Encoder::new(w as u32, h as u32, 2000).unwrap();
        let mut sizes = Vec::new();
        for n in 0..60 {
            if n == 30 {
                enc.set_bitrate(200).unwrap();
            }
            let [y, u, v] = test_frame(w, h, n);
            let packets = enc.encode(&y, &u, &v, n as i64 * 33, n == 20).unwrap();
            assert_eq!(packets.len(), 1, "frame {n}");
            assert_eq!(packets[0].key, n == 0 || n == 20, "frame {n}");
            sizes.push(packets[0].data.len());
        }
        let high: usize = sizes[22..30].iter().sum();
        let low: usize = sizes[52..60].iter().sum();
        // A frame after a 5 s idle gap gets a normal budget, not 5 s worth of bits.
        let [y, u, v] = test_frame(w, h, 60);
        let after_gap = enc.encode(&y, &u, &v, 59 * 33 + 5000, false).unwrap();
        assert!(
            after_gap[0].data.len() < low / 8 * 3,
            "{} bytes after gap",
            after_gap[0].data.len()
        );
        assert!(
            low * 3 < high,
            "bytes at 2000 kbps {high}, at 200 kbps {low}"
        );
    }

    #[test]
    fn keyframes_signal_bt709_limited_range() {
        let mut enc = Encoder::new(64, 64, 300).unwrap();
        let [y, u, v] = test_frame(64, 64, 0);
        let packets = enc.encode(&y, &u, &v, 0, false).unwrap();
        let d = &packets[0].data;
        // Profile 0 shown keyframe, the sync code, then colour space (3 bits) and range (1 bit).
        assert_eq!(&d[..4], &[0x82, 0x49, 0x83, 0x42]);
        assert_eq!(d[4] >> 4, 0b0100, "BT.709 is 2, studio range is 0");
    }

    #[test]
    fn rejects_wrong_plane_sizes() {
        let mut enc = Encoder::new(64, 64, 100).unwrap();
        assert!(
            enc.encode(&[0; 10], &[0; 1024], &[0; 1024], 0, false)
                .is_err()
        );
    }
}
