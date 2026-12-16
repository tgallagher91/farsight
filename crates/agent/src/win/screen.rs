//! Screen capture with Desktop Duplication.
//!
//! Monitor ids are the number in the GDI device name (`\\.\DISPLAY2` is 2). Windows keeps
//! that number for a display source across mode changes and reconnects, so ids match
//! between calls. Names are the monitor's EDID name from the display configuration.

use super::desktop::{InputDesktop, per_monitor_dpi};
use crate::platform::{Frame, Shape, Update};
use farsight_proto::{
    MAX_MONITORS,
    msg::{Monitor, Notice},
};
use std::time::{Duration, Instant};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{HMODULE, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
use windows::core::{BOOL, Interface};

/// Trouble shorter than this is part of normal desktop switches and mode changes.
const GRACE: Duration = Duration::from_secs(3);
const MIN_BACKOFF: Duration = Duration::from_millis(50);
const MAX_BACKOFF: Duration = Duration::from_secs(2);
/// Checking for the end of the secure desktop costs one OpenInputDesktop.
const MAX_BACKOFF_SECURE: Duration = Duration::from_millis(250);

const MONOCHROME: u32 = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
const COLOR: u32 = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32;
const MASKED_COLOR: u32 = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32;

pub struct Screen {
    desk: InputDesktop,
    factory: Option<IDXGIFactory1>,
    /// Monitor rectangles when the duplication was made, to notice layout changes.
    layout: Vec<RECT>,
    monitors: Vec<Monitor>,
    /// The monitor to show.
    active: u32,
    reported: Option<(Vec<Monitor>, u32)>,
    cap: Option<Capture>,
    /// Deliver the next image even if it did not change: set after a rebuild.
    need_full: bool,
    /// The pointer's hot spot, kept across rebuilds because a shape is sent only on change.
    hot: (i32, i32),
    retry_at: Instant,
    backoff: Duration,
    failing_since: Option<Instant>,
    noticed: Option<Notice>,
    stats: Stats,
}

struct Capture {
    dupl: IDXGIOutputDuplication,
    ctx: ID3D11DeviceContext,
    device: ID3D11Device,
    /// Made from the first frame's texture, and again only if its size changes.
    staging: Option<ID3D11Texture2D>,
    /// The surface size, before rotation.
    width: u32,
    height: u32,
    rotation: DXGI_MODE_ROTATION,
    shape: Vec<u8>,
    rotated: Vec<u8>,
}

#[derive(Default)]
struct Stats {
    frames: u32,
    builds: u32,
    /// From a new image until it is ready for `on_frame`.
    busy: Duration,
    last_error: i32,
}

struct Output {
    monitor: Monitor,
    adapter: IDXGIAdapter1,
    output: IDXGIOutput1,
}

impl Screen {
    pub fn new() -> Self {
        per_monitor_dpi();
        Self {
            desk: InputDesktop::new(),
            factory: None,
            layout: Vec::new(),
            monitors: Vec::new(),
            active: 0,
            reported: None,
            cap: None,
            need_full: true,
            hot: (0, 0),
            retry_at: Instant::now(),
            backoff: MIN_BACKOFF,
            failing_since: None,
            noticed: None,
            stats: Stats::default(),
        }
    }

    pub fn select(&mut self, id: u32) {
        if id != self.active && self.monitors.iter().any(|m| m.id == id) {
            self.active = id;
            self.cap = None;
            self.retry_at = Instant::now();
        }
    }

    pub fn next(&mut self, timeout: Duration, on_frame: &mut dyn FnMut(&Frame<'_>)) -> Update {
        let deadline = Instant::now() + timeout;
        let mut up = Update::default();
        let waiting = self.cap.is_none() && {
            std::thread::sleep(
                self.retry_at
                    .min(deadline)
                    .saturating_duration_since(Instant::now()),
            );
            Instant::now() < self.retry_at
        };
        if !waiting {
            match self.step(deadline, &mut up, on_frame) {
                Ok(()) => {
                    self.failing_since = None;
                    self.noticed = None;
                    self.backoff = MIN_BACKOFF;
                }
                Err(notice) => self.fail(notice, deadline, &mut up),
            }
        }
        let active = if self.monitors.iter().any(|m| m.id == self.active) {
            self.active
        } else {
            0
        };
        let now = (self.monitors.clone(), active);
        if self.reported.as_ref() != Some(&now) {
            up.monitors = Some(now.clone());
            self.reported = Some(now);
        }
        up
    }

    /// Releases everything, schedules the rebuild and reports the trouble once it lasts.
    fn fail(&mut self, notice: Notice, deadline: Instant, up: &mut Update) {
        self.cap = None;
        let now = Instant::now();
        let since = *self.failing_since.get_or_insert(now);
        let max = if notice == Notice::SecureDesktop {
            MAX_BACKOFF_SECURE
        } else {
            MAX_BACKOFF
        };
        self.backoff = self.backoff.min(max);
        self.retry_at = now + self.backoff;
        self.backoff = (self.backoff * 2).min(max);
        let lasting = notice == Notice::SecureDesktop || now - since >= GRACE;
        if lasting && self.noticed != Some(notice) {
            up.notice = Some(notice);
            self.noticed = Some(notice);
            super::log_event(&format!(
                "Farsight capture: {notice:?} on desktop {:?}, last error {:#x}",
                self.desk.name(),
                self.stats.last_error
            ));
        }
        std::thread::sleep(self.retry_at.min(deadline).saturating_duration_since(now));
    }

    fn step(
        &mut self,
        deadline: Instant,
        up: &mut Update,
        on_frame: &mut dyn FnMut(&Frame<'_>),
    ) -> Result<(), Notice> {
        match self.desk.follow() {
            Ok(false) => {}
            Ok(true) => self.cap = None,
            Err(_) => return Err(Notice::SecureDesktop),
        }
        // SAFETY: plain COM call.
        let stale = self
            .factory
            .as_ref()
            .is_some_and(|f| unsafe { !f.IsCurrent().as_bool() });
        if self.cap.is_some() && (stale || layout() != self.layout) {
            self.cap = None;
        }
        if self.cap.is_none() {
            self.build()?;
        }
        let cap = self.cap.as_mut().expect("built above");
        let ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res = None;
        // SAFETY: the out pointers are valid.
        match unsafe {
            cap.dupl
                .AcquireNextFrame(ms.min(u32::MAX as u128) as u32, &mut info, &mut res)
        } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(()),
            Err(e) => return Err(failed(&mut self.stats, e)),
        }
        let t = Instant::now();
        let image = info.LastPresentTime != 0 || self.need_full;
        // SAFETY: the frame is held until ReleaseFrame, and the shape buffer is as large as
        // the size passed. The mapped slice is read only between Map and Unmap.
        unsafe {
            if info.PointerShapeBufferSize > 0 {
                cap.shape.resize(info.PointerShapeBufferSize as usize, 0);
                let (mut need, mut si) = (0, DXGI_OUTDUPL_POINTER_SHAPE_INFO::default());
                let got = cap.dupl.GetFramePointerShape(
                    info.PointerShapeBufferSize,
                    cap.shape.as_mut_ptr().cast(),
                    &mut need,
                    &mut si,
                );
                if got.is_ok() {
                    self.hot = (si.HotSpot.x, si.HotSpot.y);
                    up.shape = pointer_shape(&si, &cap.shape);
                }
            }
            if info.LastMouseUpdateTime != 0 {
                // Position is the shape's top left in the monitor's (rotated) frame.
                let p = info.PointerPosition;
                up.pointer = Some((
                    p.Position.x + self.hot.0,
                    p.Position.y + self.hot.1,
                    p.Visible.as_bool(),
                ));
            }
            let copied = match (image, res.take()) {
                (true, Some(r)) => r.cast::<ID3D11Texture2D>().and_then(|tex| {
                    let staging = cap.staging_for(&tex)?;
                    cap.ctx.CopyResource(&staging, &tex);
                    Ok(Some(staging))
                }),
                _ => Ok(None),
            };
            // Released before the copy completes: Map below waits for it, and the desktop
            // image is held no longer than it takes to queue the copy.
            let staging = match cap.dupl.ReleaseFrame().and(copied) {
                Ok(Some(staging)) => staging,
                Ok(None) => return Ok(()),
                Err(e) => return Err(failed(&mut self.stats, e)),
            };
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            if let Err(e) = cap.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map)) {
                return Err(failed(&mut self.stats, e));
            }
            let (w, h, pitch) = (
                cap.width as usize,
                cap.height as usize,
                map.RowPitch as usize,
            );
            let src = std::slice::from_raw_parts(map.pData as *const u8, pitch * h);
            let frame = match cap.rotation {
                DXGI_MODE_ROTATION_ROTATE90
                | DXGI_MODE_ROTATION_ROTATE180
                | DXGI_MODE_ROTATION_ROTATE270 => {
                    let (rw, rh) = rotate(src, pitch, w, h, cap.rotation, &mut cap.rotated);
                    Frame {
                        width: rw as u32,
                        height: rh as u32,
                        stride: rw * 4,
                        bgra: &cap.rotated,
                    }
                }
                _ => Frame {
                    width: cap.width,
                    height: cap.height,
                    stride: pitch,
                    bgra: src,
                },
            };
            self.stats.busy += t.elapsed();
            self.stats.frames += 1;
            on_frame(&frame);
            cap.ctx.Unmap(&staging, 0);
        }
        self.need_full = false;
        Ok(())
    }

    /// Enumerates the monitors again and duplicates the active one, or the primary.
    fn build(&mut self) -> Result<(), Notice> {
        self.stats.builds += 1;
        self.layout = layout();
        // SAFETY: plain COM calls.
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.map_err(|e| failed(&mut self.stats, e))?;
        let outputs = enumerate(&factory);
        self.factory = Some(factory);
        self.monitors = outputs.iter().map(|o| o.monitor.clone()).collect();
        let Some(o) = outputs
            .iter()
            .find(|o| o.monitor.id == self.active)
            .or_else(|| outputs.iter().find(|o| o.monitor.primary))
            .or(outputs.first())
        else {
            return Err(Notice::NoMonitor);
        };
        self.active = o.monitor.id;
        // SAFETY: `o` comes from the factory enumerated just now.
        let cap = unsafe { duplicate(o) }.map_err(|e| failed(&mut self.stats, e))?;
        self.cap = Some(cap);
        self.need_full = true;
        Ok(())
    }
}

/// Every failure is retried the same way: E_INVALIDARG (device on the wrong adapter, or a
/// duplicate already open), NOT_CURRENTLY_AVAILABLE (too many duplicating processes),
/// UNSUPPORTED, SESSION_DISCONNECTED, ACCESS_LOST and ACCESS_DENIED included.
fn failed(stats: &mut Stats, e: windows::core::Error) -> Notice {
    stats.last_error = e.code().0;
    Notice::CaptureFailed
}

impl Capture {
    /// The staging texture, reused for every frame. Sized from the frame itself, which is
    /// unrotated, so a rotated mode cannot give it swapped dimensions.
    unsafe fn staging_for(
        &mut self,
        tex: &ID3D11Texture2D,
    ) -> windows::core::Result<ID3D11Texture2D> {
        // SAFETY: the out pointers are valid.
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut d);
            if let Some(s) = &self.staging
                && (d.Width, d.Height) == (self.width, self.height)
            {
                return Ok(s.clone());
            }
            d.MipLevels = 1;
            d.ArraySize = 1;
            d.Usage = D3D11_USAGE_STAGING;
            d.BindFlags = 0;
            d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            d.MiscFlags = 0;
            let mut staging = None;
            self.device.CreateTexture2D(&d, None, Some(&mut staging))?;
            self.staging = staging;
            (self.width, self.height) = (d.Width, d.Height);
            Ok(self.staging.clone().expect("CreateTexture2D succeeded"))
        }
    }
}

/// A D3D11 device on the adapter that owns the output, and its duplication.
unsafe fn duplicate(o: &Output) -> windows::core::Result<Capture> {
    // SAFETY: the out pointers are valid.
    unsafe {
        let (mut device, mut ctx) = (None, None);
        D3D11CreateDevice(
            &o.adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )?;
        let device: ID3D11Device = device.expect("D3D11CreateDevice succeeded");
        let dupl = o.output.DuplicateOutput(&device)?;
        let rotation = dupl.GetDesc().Rotation;
        Ok(Capture {
            dupl,
            device,
            ctx: ctx.expect("D3D11CreateDevice succeeded"),
            staging: None,
            width: 0,
            height: 0,
            rotation,
            shape: Vec::new(),
            rotated: Vec::new(),
        })
    }
}

fn enumerate(factory: &IDXGIFactory1) -> Vec<Output> {
    let names = friendly_names();
    let mut v = Vec::new();
    // SAFETY: plain COM calls; enumeration ends with DXGI_ERROR_NOT_FOUND.
    unsafe {
        for a in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(a) else {
                break;
            };
            for i in 0.. {
                let Ok(output) = adapter.EnumOutputs(i) else {
                    break;
                };
                let (Ok(desc), Ok(output)) = (output.GetDesc(), output.cast::<IDXGIOutput1>())
                else {
                    continue;
                };
                let gdi = wide(&desc.DeviceName);
                let Some(id) = gdi
                    .strip_prefix(r"\\.\DISPLAY")
                    .and_then(|n| n.parse().ok())
                else {
                    continue;
                };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let r = desc.DesktopCoordinates;
                let name = match names.iter().find(|(g, _)| *g == gdi) {
                    Some((_, n)) if !n.is_empty() => format!("{n} ({id})"),
                    _ => format!("Display {id}"),
                };
                v.push(Output {
                    monitor: Monitor {
                        id,
                        name,
                        width: (r.right - r.left) as u32,
                        height: (r.bottom - r.top) as u32,
                        x: r.left,
                        y: r.top,
                        primary: r.left == 0 && r.top == 0,
                    },
                    adapter: adapter.clone(),
                    output,
                });
            }
        }
    }
    v.sort_by_key(|o| o.monitor.id);
    v.dedup_by_key(|o| o.monitor.id);
    v.truncate(MAX_MONITORS);
    v
}

/// GDI device name to monitor name, from the display configuration.
fn friendly_names() -> Vec<(String, String)> {
    // SAFETY: the buffers match the counts, and each request's header gives its own size.
    unsafe {
        let (mut np, mut nm) = (0, 0);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_err() {
            return Vec::new();
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        let err = QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            None,
        );
        if err.is_err() {
            return Vec::new();
        }
        paths.truncate(np as usize);
        paths
            .iter()
            .filter_map(|p| {
                let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
                src.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of_val(&src) as u32,
                    adapterId: p.sourceInfo.adapterId,
                    id: p.sourceInfo.id,
                };
                let mut tgt = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
                tgt.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: size_of_val(&tgt) as u32,
                    adapterId: p.targetInfo.adapterId,
                    id: p.targetInfo.id,
                };
                if DisplayConfigGetDeviceInfo(&mut src.header) != 0
                    || DisplayConfigGetDeviceInfo(&mut tgt.header) != 0
                {
                    return None;
                }
                let mut name = wide(&tgt.monitorFriendlyDeviceName);
                let built_in = [
                    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
                    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
                    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED,
                ];
                if name.is_empty() && built_in.contains(&tgt.outputTechnology) {
                    name = "Built-in display".into();
                }
                Some((wide(&src.viewGdiDeviceName), name))
            })
            .collect()
    }
}

/// Every monitor's rectangle: catches mode, rotation and layout changes on any monitor.
fn layout() -> Vec<RECT> {
    unsafe extern "system" fn add(_: HMONITOR, _: HDC, r: *mut RECT, v: LPARAM) -> BOOL {
        // SAFETY: `v` is the Vec below, alive for the whole enumeration.
        unsafe { (*(v.0 as *mut Vec<RECT>)).push(*r) };
        true.into()
    }
    let mut v: Vec<RECT> = Vec::new();
    // SAFETY: the callback only runs during this call. On failure the list differs and the
    // capture is rebuilt, which is harmless.
    let _ =
        unsafe { EnumDisplayMonitors(None, None, Some(add), LPARAM(&mut v as *mut _ as isize)) };
    v
}

fn wide(s: &[u16]) -> String {
    String::from_utf16_lossy(&s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())])
}

/// Turns the unrotated duplication surface upright, with the mapping Microsoft's
/// DXGIDesktopDuplication sample uses. Returns the upright width and height.
// ponytail: one pixel at a time on the CPU; rotate in a GPU pass if rotated monitors are common.
fn rotate(
    src: &[u8],
    stride: usize,
    w: usize,
    h: usize,
    rotation: DXGI_MODE_ROTATION,
    out: &mut Vec<u8>,
) -> (usize, usize) {
    let quarter = matches!(
        rotation,
        DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270
    );
    let (ow, oh) = if quarter { (h, w) } else { (w, h) };
    out.resize(ow * oh * 4, 0);
    for y in 0..oh {
        for x in 0..ow {
            let (sx, sy) = match rotation {
                DXGI_MODE_ROTATION_ROTATE90 => (y, h - 1 - x),
                DXGI_MODE_ROTATION_ROTATE180 => (w - 1 - x, h - 1 - y),
                DXGI_MODE_ROTATION_ROTATE270 => (w - 1 - y, x),
                _ => (x, y),
            };
            let s = sy * stride + sx * 4;
            out[(y * ow + x) * 4..][..4].copy_from_slice(&src[s..s + 4]);
        }
    }
    (ow, oh)
}

/// Converts the three pointer types to RGBA. Pixels that invert the screen have no colour
/// of their own: they become black with a white edge, so a text cursor, which is all
/// inverting pixels, shows on light and dark backgrounds.
fn pointer_shape(si: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, buf: &[u8]) -> Option<Shape> {
    let (w, pitch) = (si.Width as usize, si.Pitch as usize);
    let rows = si.Height as usize;
    let h = if si.Type == MONOCHROME {
        rows / 2
    } else {
        rows
    };
    let bytes = if si.Type == MONOCHROME {
        w.div_ceil(8)
    } else {
        w * 4
    };
    if w == 0 || h == 0 || w > 512 || h > 512 || pitch < bytes || buf.len() < pitch * rows {
        return None;
    }
    let mut rgba = vec![0u8; w * h * 4];
    let mut invert = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let px = match si.Type {
                MONOCHROME => {
                    let bit = |row: usize| buf[row * pitch + x / 8] >> (7 - x % 8) & 1;
                    match (bit(y), bit(y + h)) {
                        (0, 0) => [0, 0, 0, 255],
                        (0, _) => [255, 255, 255, 255],
                        (_, 0) => [0; 4],
                        _ => {
                            invert[i] = true;
                            [0, 0, 0, 255]
                        }
                    }
                }
                COLOR => {
                    let p = &buf[y * pitch + x * 4..][..4];
                    [p[2], p[1], p[0], p[3]]
                }
                MASKED_COLOR => {
                    // Mask 0: replace the screen pixel. Otherwise XOR with it.
                    let p = &buf[y * pitch + x * 4..][..4];
                    match (p[3], p[0] | p[1] | p[2]) {
                        (0, _) => [p[2], p[1], p[0], 255],
                        (_, 0) => [0; 4],
                        _ => {
                            invert[i] = true;
                            [0, 0, 0, 255]
                        }
                    }
                }
                _ => return None,
            };
            rgba[i * 4..][..4].copy_from_slice(&px);
        }
    }
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let near = [(0, 1), (2, 1), (1, 0), (1, 2)].iter().any(|&(dx, dy)| {
                let (nx, ny) = ((x + dx).wrapping_sub(1), (y + dy).wrapping_sub(1));
                nx < w && ny < h && invert[ny * w + nx]
            });
            if rgba[i * 4 + 3] == 0 && near {
                rgba[i * 4..][..4].copy_from_slice(&[255; 4]);
            }
        }
    }
    let clamp = |v: i32, len: usize| v.clamp(0, len as i32 - 1) as u16;
    Some(Shape {
        hot_x: clamp(si.HotSpot.x, w),
        hot_y: clamp(si.HotSpot.y, h),
        width: w as u16,
        height: h as u16,
        rgba,
    })
}

/// Captures for `seconds`, showing each monitor in turn, and returns only numbers.
pub fn selftest(seconds: u64) -> String {
    let mut s = Screen::new();
    let start = Instant::now();
    let total = Duration::from_secs(seconds.max(1));
    let (mut frames, mut lit, mut sizes) = (0u32, 0.0, Vec::new());
    let (mut monitors, mut notices, mut pointers, mut shapes) = (Vec::new(), Vec::new(), 0, 0);
    while start.elapsed() < total {
        if !monitors.is_empty() {
            let slot = total.as_secs_f64() / monitors.len() as f64;
            let n = ((start.elapsed().as_secs_f64() / slot) as usize).min(monitors.len() - 1);
            s.select(monitors[n]);
        }
        let up = s.next(Duration::from_millis(100), &mut |f| {
            frames += 1;
            if !sizes.contains(&(f.width, f.height)) {
                sizes.push((f.width, f.height));
            }
            lit += non_black(f);
        });
        if let Some((m, _)) = up.monitors {
            monitors = m.iter().map(|m| m.id).collect();
            notices.push(format!(
                "monitors {:?}",
                m.iter()
                    .map(|m| format!("{}:{}x{}@{},{}", m.id, m.width, m.height, m.x, m.y))
                    .collect::<Vec<_>>()
            ));
        }
        notices.extend(up.notice.map(|n| format!("notice {n:?}")));
        pointers += up.pointer.is_some() as u32;
        shapes += up.shape.is_some() as u32;
    }
    let st = &s.stats;
    format!(
        "{}; frame sizes {:?}; frames {frames} in {:.1} s; capture {:.2} ms avg; \
         duplications {} (rebuilds {}); non-black {:.1}%; pointer updates {pointers}; \
         shapes {shapes}; last error {:#010x}",
        notices.join("; "),
        sizes,
        start.elapsed().as_secs_f64(),
        st.busy.as_secs_f64() * 1000.0 / f64::from(st.frames.max(1)),
        st.builds,
        st.builds.saturating_sub(1),
        lit * 100.0 / f64::from(frames.max(1)),
        st.last_error,
    )
}

/// The share of sampled pixels that are not near black.
fn non_black(f: &Frame<'_>) -> f64 {
    let (mut n, mut lit) = (0u32, 0u32);
    for y in (0..f.height as usize).step_by(7) {
        for x in (0..f.width as usize).step_by(7) {
            let p = &f.bgra[y * f.stride + x * 4..][..3];
            n += 1;
            lit += (p.iter().max() > Some(&16)) as u32;
        }
    }
    f64::from(lit) / f64::from(n.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_turns_the_surface_upright() {
        // A 3x2 surface whose pixels are numbered 0..6, row by row.
        let src: Vec<u8> = (0..6u8).flat_map(|v| [v, 0, 0, 0]).collect();
        let first = |v: &Vec<u8>| v.chunks(4).map(|p| p[0]).collect::<Vec<_>>();
        let mut out = Vec::new();
        let cases = [
            (DXGI_MODE_ROTATION_IDENTITY, (3, 2), vec![0, 1, 2, 3, 4, 5]),
            // As Microsoft's sample: surface (sx, sy) shows at (height - 1 - sy, sx).
            (DXGI_MODE_ROTATION_ROTATE90, (2, 3), vec![3, 0, 4, 1, 5, 2]),
            (DXGI_MODE_ROTATION_ROTATE180, (3, 2), vec![5, 4, 3, 2, 1, 0]),
            (DXGI_MODE_ROTATION_ROTATE270, (2, 3), vec![2, 5, 1, 4, 0, 3]),
        ];
        for (rot, size, want) in cases {
            assert_eq!(rotate(&src, 12, 3, 2, rot, &mut out), size, "{rot:?}");
            assert_eq!(first(&out), want, "{rot:?}");
        }
        // A padded stride is honoured.
        let padded: Vec<u8> = src.chunks(12).flat_map(|r| [r, &[9; 4]].concat()).collect();
        rotate(&padded, 16, 3, 2, DXGI_MODE_ROTATION_ROTATE180, &mut out);
        assert_eq!(first(&out), vec![5, 4, 3, 2, 1, 0]);
    }

    fn info(kind: u32, w: u32, h: u32, pitch: u32) -> DXGI_OUTDUPL_POINTER_SHAPE_INFO {
        DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: kind,
            Width: w,
            Height: h,
            Pitch: pitch,
            HotSpot: windows::Win32::Foundation::POINT { x: 1, y: 9 },
        }
    }

    #[test]
    fn monochrome_pointer() {
        // 3x2: AND rows then XOR rows, one byte each. Row 0: black, white, transparent.
        // Row 1: inverted, transparent, transparent.
        let buf = [0b0010_0000, 0b1110_0000, 0b0100_0000, 0b1000_0000];
        let s = pointer_shape(&info(MONOCHROME, 3, 4, 1), &buf).unwrap();
        assert_eq!((s.width, s.height, s.hot_x, s.hot_y), (3, 2, 1, 1));
        let px: Vec<&[u8]> = s.rgba.chunks(4).collect();
        assert_eq!(px[0], [0, 0, 0, 255]);
        assert_eq!(px[1], [255, 255, 255, 255]);
        assert_eq!(px[2], [0, 0, 0, 0]);
        assert_eq!(px[3], [0, 0, 0, 255], "inverted shows black");
        assert_eq!(px[4], [255; 4], "next to an inverted pixel: white edge");
        assert_eq!(px[5], [0; 4]);
    }

    #[test]
    fn colour_pointers() {
        // 2x1 BGRA with an 12-byte pitch.
        let buf = [10, 20, 30, 128, 1, 2, 3, 0, 0, 0, 0, 0];
        let s = pointer_shape(&info(COLOR, 2, 1, 12), &buf).unwrap();
        assert_eq!(s.rgba, [30, 20, 10, 128, 3, 2, 1, 0]);
        // Masked: opaque colour, transparent (XOR with black), and inverting.
        let buf = [10, 20, 30, 0, 0, 0, 0, 255, 255, 255, 255, 255];
        let s = pointer_shape(&info(MASKED_COLOR, 3, 1, 12), &buf).unwrap();
        assert_eq!(s.rgba, [30, 20, 10, 255, 255, 255, 255, 255, 0, 0, 0, 255]);
        assert!(
            pointer_shape(&info(COLOR, 4, 1, 12), &buf).is_none(),
            "short pitch"
        );
    }
}
