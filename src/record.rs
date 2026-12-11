//! Windows.Graphics.Capture frames -> cropped BGRA -> Media Foundation sink writer (H.264 / MP4).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::*;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::WinRT::Direct3D11::*;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::*;
use windows::Win32::UI::WindowsAndMessaging::IsWindow;

use crate::util;

#[derive(Clone, Copy, Debug)]
pub enum Target {
    /// Part of one monitor; `rect` in screen pixels, inside `mon`.
    Region { hmon: isize, mon: RECT, rect: RECT },
    Window { hwnd: isize },
    Monitor { hmon: isize, rect: RECT },
}

impl Target {
    pub fn region(r: RECT) -> Target {
        let m = util::monitor_of_rect(&r);
        Target::Region { hmon: m.handle.0 as isize, mon: m.rect, rect: util::intersect(&r, &m.rect) }
    }
    pub fn monitor(m: &util::Monitor) -> Target {
        Target::Monitor { hmon: m.handle.0 as isize, rect: m.rect }
    }
    pub fn window(h: HWND) -> Target {
        Target::Window { hwnd: h.0 as isize }
    }
    pub fn screen_rect(&self) -> RECT {
        match *self {
            Target::Region { rect, .. } | Target::Monitor { rect, .. } => rect,
            Target::Window { hwnd } => util::window_rect(HWND(hwnd as *mut _)),
        }
    }
}

pub struct Config {
    pub target: Target,
    pub out: PathBuf,
    pub fps: u32,
    pub max_seconds: Option<f64>,
}

#[derive(Debug)]
pub struct Stats {
    pub frames: u64,
    pub new_frames: u64,
    pub width: u32,
    pub height: u32,
    pub seconds: f64,
    pub path: PathBuf,
}

pub struct Recording {
    handle: JoinHandle<std::result::Result<Stats, String>>,
    pub finished: Arc<AtomicBool>,
}

impl Recording {
    pub fn join(self) -> std::result::Result<Stats, String> {
        self.handle.join().unwrap_or_else(|_| Err("recorder crashed".into()))
    }
}

/// Starts recording on a worker thread. Returns once frames are flowing (or setup failed).
pub fn start(cfg: Config, stop: Arc<AtomicBool>) -> std::result::Result<Recording, String> {
    let (tx, rx) = mpsc::channel::<()>();
    let finished = Arc::new(AtomicBool::new(false));
    let fin = finished.clone();
    let handle = std::thread::spawn(move || {
        let r = run(cfg, &stop, tx);
        fin.store(true, Ordering::SeqCst);
        r
    });
    match rx.recv() {
        Ok(()) => Ok(Recording { handle, finished }),
        Err(_) => Err(match handle.join() {
            Ok(Err(e)) => e,
            Ok(Ok(_)) => "recorder stopped before starting".into(),
            Err(_) => "recorder crashed".into(),
        }),
    }
}

fn ctx(what: &'static str) -> impl Fn(Error) -> String {
    move |e| format!("{what}: {}", e.message())
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

struct Encoder {
    writer: IMFSinkWriter,
    stream: u32,
}

impl Encoder {
    fn new(path: &PathBuf, w: u32, h: u32, fps: u32) -> std::result::Result<Encoder, String> {
        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 2).map_err(ctx("MFCreateAttributes"))?;
            let attrs = attrs.unwrap();
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1).map_err(ctx("attr"))?;

            let _ = std::fs::remove_file(path);
            let url = HSTRING::from(path.as_os_str());
            let writer = MFCreateSinkWriterFromURL(&url, None, &attrs).map_err(ctx("Create MP4 file"))?;

            // ~0.08 bits per pixel per frame: crisp text without huge files.
            let bitrate = ((w as f64 * h as f64 * fps as f64 * 0.08) as u32).clamp(2_000_000, 50_000_000);

            let out = MFCreateMediaType().map_err(ctx("MFCreateMediaType"))?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(ctx("out type"))?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(ctx("out type"))?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate).map_err(ctx("out type"))?;
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(ctx("out type"))?;
            out.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(ctx("out type"))?;
            out.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).map_err(ctx("out type"))?;
            out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).map_err(ctx("out type"))?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32).map_err(ctx("out type"))?;
            out.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32).map_err(ctx("out type"))?;
            out.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32).map_err(ctx("out type"))?;
            out.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32).map_err(ctx("out type"))?;
            let stream = writer.AddStream(&out).map_err(ctx("H.264 encoder"))?;

            let inp = MFCreateMediaType().map_err(ctx("MFCreateMediaType"))?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(ctx("in type"))?;
            inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).map_err(ctx("in type"))?;
            inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(ctx("in type"))?;
            inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(ctx("in type"))?;
            inp.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).map_err(ctx("in type"))?;
            inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).map_err(ctx("in type"))?;
            // Positive stride = rows top-down, as they come from D3D.
            inp.SetUINT32(&MF_MT_DEFAULT_STRIDE, w * 4).map_err(ctx("in type"))?;
            writer.SetInputMediaType(stream, &inp, None).map_err(ctx("Encoder input"))?;
            writer.BeginWriting().map_err(ctx("BeginWriting"))?;
            Ok(Encoder { writer, stream })
        }
    }

    fn write(&self, frame: &[u8], time: i64, dur: i64) -> Result<()> {
        unsafe {
            let buf = MFCreateMemoryBuffer(frame.len() as u32)?;
            let mut p: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(frame.as_ptr(), p, frame.len());
            buf.Unlock()?;
            buf.SetCurrentLength(frame.len() as u32)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&buf)?;
            s.SetSampleTime(time)?;
            s.SetSampleDuration(dur)?;
            self.writer.WriteSample(self.stream, &s)
        }
    }
}

fn run(cfg: Config, stop: &AtomicBool, ready: mpsc::Sender<()>) -> std::result::Result<Stats, String> {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(ctx("Media Foundation"))?;
        let r = record(&cfg, stop, ready);
        let _ = MFShutdown();
        r
    }
}

const MF_VERSION: u32 = 0x0002_0070;

unsafe fn record(cfg: &Config, stop: &AtomicBool, ready: mpsc::Sender<()>) -> std::result::Result<Stats, String> {
    // D3D device for the capture API.
    let mut device: Option<ID3D11Device> = None;
    let mut dctx: Option<ID3D11DeviceContext> = None;
    D3D11CreateDevice(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        Some(&mut dctx),
    )
    .map_err(ctx("Direct3D device"))?;
    let device = device.unwrap();
    let dctx = dctx.unwrap();
    let dxgi: IDXGIDevice = device.cast().map_err(ctx("DXGI device"))?;
    let rt_device: IDirect3DDevice =
        CreateDirect3D11DeviceFromDXGIDevice(&dxgi).and_then(|i| i.cast()).map_err(ctx("WinRT device"))?;

    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(ctx("Capture API"))?;
    let (item, crop): (GraphicsCaptureItem, Option<RECT>) = match cfg.target {
        Target::Window { hwnd } => {
            // The capture texture is window-rect sized (incl. invisible resize borders) with the
            // visible window packed at the top-left, so keep only the visible size.
            let v = util::window_rect(HWND(hwnd as *mut _));
            let r = RECT { left: 0, top: 0, right: util::rw(&v), bottom: util::rh(&v) };
            (interop.CreateForWindow(HWND(hwnd as *mut _)).map_err(ctx("Capture window"))?, Some(r))
        }
        Target::Monitor { hmon, .. } => {
            (interop.CreateForMonitor(HMONITOR(hmon as *mut _)).map_err(ctx("Capture screen"))?, None)
        }
        Target::Region { hmon, mon, rect } => {
            let r = RECT {
                left: rect.left - mon.left,
                top: rect.top - mon.top,
                right: rect.right - mon.left,
                bottom: rect.bottom - mon.top,
            };
            (interop.CreateForMonitor(HMONITOR(hmon as *mut _)).map_err(ctx("Capture screen"))?, Some(r))
        }
    };
    let size = item.Size().map_err(ctx("Capture size"))?;
    let crop = crop.unwrap_or(RECT { left: 0, top: 0, right: size.Width, bottom: size.Height });
    // H.264 wants even dimensions.
    let w = (util::rw(&crop).max(2) & !1) as u32;
    let h = (util::rh(&crop).max(2) & !1) as u32;

    let fmt = DirectXPixelFormat::B8G8R8A8UIntNormalized;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&rt_device, fmt, 2, size).map_err(ctx("Frame pool"))?;
    let session = pool.CreateCaptureSession(&item).map_err(ctx("Capture session"))?;
    let _ = session.SetIsCursorCaptureEnabled(true);

    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    device.CreateTexture2D(&desc, None, Some(&mut staging)).map_err(ctx("Staging texture"))?;
    let staging = staging.unwrap();

    let enc = Encoder::new(&cfg.out, w, h, cfg.fps)?;
    session.StartCapture().map_err(ctx("Start capture"))?;
    let _ = ready.send(());

    timeBeginPeriod(1);
    let fps = cfg.fps.max(1) as i64;
    let dur: i64 = 10_000_000 / fps;
    let mut frame = vec![0u8; (w * h * 4) as usize];
    let mut pool_size = size;
    let mut have = false;
    let mut t0: Option<Instant> = None;
    let mut last_idx: i64 = -1;
    let (mut frames, mut new_frames) = (0u64, 0u64);
    let mut result: std::result::Result<(), String> = Ok(());
    let window = match cfg.target {
        Target::Window { hwnd } => Some(HWND(hwnd as *mut _)),
        _ => None,
    };

    loop {
        let stopping = stop.load(Ordering::SeqCst);

        // Keep only the newest frame the compositor has handed us.
        let mut latest = None;
        while let Ok(f) = pool.TryGetNextFrame() {
            latest = Some(f);
        }
        if let Some(f) = latest {
            match grab(&f, &dctx, &staging, &crop, w, h, &mut frame) {
                Ok(content) => {
                    have = true;
                    new_frames += 1;
                    if content.Width != pool_size.Width || content.Height != pool_size.Height {
                        // Window was resized: reallocate so the next frames are whole.
                        pool_size = content;
                        let _ = pool.Recreate(&rt_device, fmt, 2, content);
                    }
                }
                Err(e) => {
                    result = Err(format!("Reading frame: {}", e.message()));
                    break;
                }
            }
            let _ = f.Close();
        }

        if have {
            let start = *t0.get_or_insert_with(Instant::now);
            let wall = start.elapsed().as_nanos() as i64 / 100 / dur;
            // Steady cadence; jump ahead only if we fell well behind.
            let idx = if wall > last_idx + 2 { wall } else { last_idx + 1 };
            if let Err(e) = enc.write(&frame, idx * dur, dur) {
                result = Err(format!("Encoding: {}", e.message()));
                break;
            }
            last_idx = idx;
            frames += 1;
        }

        if stopping {
            break;
        }
        if let Some(hw) = window {
            if !IsWindow(Some(hw)).as_bool() {
                break;
            }
        }
        if let (Some(max), Some(start)) = (cfg.max_seconds, t0) {
            if start.elapsed().as_secs_f64() >= max {
                break;
            }
        }

        match t0 {
            Some(start) => {
                let deadline = start + Duration::from_nanos(((last_idx + 1) * dur * 100) as u64);
                let now = Instant::now();
                if deadline > now {
                    std::thread::sleep(deadline - now);
                }
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    timeEndPeriod(1);

    let _ = session.Close();
    let _ = pool.Close();
    let fin = enc.writer.Finalize();
    let seconds = (last_idx + 1).max(0) as f64 * dur as f64 / 1e7;
    result?;
    if frames > 0 {
        fin.map_err(ctx("Finishing MP4"))?;
    }
    Ok(Stats { frames, new_frames, width: w, height: h, seconds, path: cfg.out.clone() })
}

/// Copies the crop out of a captured frame into `out` (w*h BGRA, top-down). Returns the frame's content size.
unsafe fn grab(
    f: &Direct3D11CaptureFrame,
    dctx: &ID3D11DeviceContext,
    staging: &ID3D11Texture2D,
    crop: &RECT,
    w: u32,
    h: u32,
    out: &mut [u8],
) -> Result<SizeInt32> {
    let content = f.ContentSize()?;
    let surface = f.Surface()?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
    let tex: ID3D11Texture2D = access.GetInterface()?;
    let mut td = D3D11_TEXTURE2D_DESC::default();
    tex.GetDesc(&mut td);

    let src_w = (td.Width as i32).min(content.Width);
    let src_h = (td.Height as i32).min(content.Height);
    let left = crop.left.clamp(0, src_w);
    let top = crop.top.clamp(0, src_h);
    let right = (crop.left + w as i32).clamp(left, src_w);
    let bottom = (crop.top + h as i32).clamp(top, src_h);
    let (cw, ch) = ((right - left) as usize, (bottom - top) as usize);

    if cw > 0 && ch > 0 {
        let bx = D3D11_BOX { left: left as u32, top: top as u32, front: 0, right: right as u32, bottom: bottom as u32, back: 1 };
        dctx.CopySubresourceRegion(staging, 0, 0, 0, 0, &tex, 0, Some(&bx));
    }
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    dctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
    let row = w as usize * 4;
    let src = m.pData as *const u8;
    for y in 0..h as usize {
        let dst = &mut out[y * row..(y + 1) * row];
        if y < ch {
            std::ptr::copy_nonoverlapping(src.add(y * m.RowPitch as usize), dst.as_mut_ptr(), cw * 4);
            dst[cw * 4..].fill(0);
        } else {
            dst.fill(0);
        }
    }
    dctx.Unmap(staging, 0);
    Ok(content)
}
