//! Wayland: the desktop's own screen-share dialog (xdg-desktop-portal) picks a screen or
//! window, then frames come over PipeWire. Before recording starts we keep the latest frame
//! (for the area picker); once a sink is set, frames are cropped and sent to the encoder.

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ashpd::desktop::screencast::{CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType, StartCastOptions};
use ashpd::desktop::{CreateSessionOptions, ResponseError, Session};
use pipewire as pw;
use pw::spa;
use pw::spa::param::video::VideoFormat;
use pw::spa::pod::Pod;

use super::encode::{EncoderThread, Frame};
use super::Rect;

pub struct Portal {
    pub fd: OwnedFd,
    pub node: u32,
    #[allow(dead_code)]
    pub size: Option<(i32, i32)>,
    pub position: Option<(i32, i32)>,
    pub monitor: bool,
    _proxy: Screencast,
    _session: Session<Screencast>,
}

/// Shows the system picker. Ok(None) = the user cancelled.
pub fn open_portal() -> Result<Option<Portal>, String> {
    pollster::block_on(async {
        let e = |what: &str, err: ashpd::Error| format!("Screen sharing portal ({what}): {err}");
        let proxy = Screencast::new().await.map_err(|err| e("connect", err))?;
        let session = proxy.create_session(CreateSessionOptions::default()).await.map_err(|err| e("session", err))?;
        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(CursorMode::EMBEDDED)
                    .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                    .set_multiple(false),
            )
            .await
            .map_err(|err| e("select", err))?;
        let req = proxy.start(&session, None, StartCastOptions::default()).await;
        let streams = match req.and_then(|r| r.response()) {
            Ok(s) => s,
            Err(ashpd::Error::Response(ResponseError::Cancelled)) => return Ok(None),
            Err(err) => return Err(e("start", err)),
        };
        let s = streams.streams().first().ok_or("nothing was shared")?;
        let (node, size, position) = (s.pipe_wire_node_id(), s.size(), s.position());
        let monitor = s.source_type().map(|t| t.contains(SourceType::MONITOR)).unwrap_or(true);
        let fd = proxy
            .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
            .await
            .map_err(|err| e("pipewire", err))?;
        Ok(Some(Portal {
            fd,
            node,
            size,
            position,
            monitor,
            _proxy: proxy,
            _session: session,
        }))
    })
}

pub struct Image {
    pub w: i32,
    pub h: i32,
    pub bgra: Vec<u8>,
}

pub struct Sink {
    pub enc: EncoderThread,
    pub crop: Rect,
    pub t0: Instant,
}

#[derive(Default)]
pub struct Shared {
    pub latest: Mutex<Option<Image>>,
    pub sink: Mutex<Option<Sink>>,
    pub stop: AtomicBool,
    pub ended: AtomicBool,
    pub error: Mutex<Option<String>>,
}

struct Fmt {
    info: spa::param::video::VideoInfoRaw,
}

fn format_pod(fps: u32) -> Vec<u8> {
    let obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(spa::param::format::FormatProperties::MediaType, Id, spa::param::format::MediaType::Video),
        spa::pod::property!(spa::param::format::FormatProperties::MediaSubtype, Id, spa::param::format::MediaSubtype::Raw),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle { width: 1920, height: 1080 },
            spa::utils::Rectangle { width: 1, height: 1 },
            spa::utils::Rectangle { width: 16384, height: 16384 }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: fps, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 1000, denom: 1 }
        ),
    );
    spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
        .map(|r| r.0.into_inner())
        .unwrap_or_default()
}

/// Runs the PipeWire stream until `shared.stop`. Blocks; run it on its own thread.
pub fn run_stream(fd: OwnedFd, node: u32, fps: u32, shared: Arc<Shared>) {
    if let Err(e) = stream(fd, node, fps, &shared) {
        *shared.error.lock().unwrap() = Some(e);
    }
    shared.ended.store(true, Ordering::SeqCst);
}

fn stream(fd: OwnedFd, node: u32, fps: u32, shared: &Arc<Shared>) -> Result<(), String> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("PipeWire: {e}"))?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| format!("PipeWire: {e}"))?;
    let core = context.connect_fd_rc(fd, None).map_err(|e| format!("PipeWire connect: {e}"))?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "screenrec",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|e| format!("PipeWire stream: {e}"))?;

    let sh = shared.clone();
    let _listener = stream
        .add_local_listener_with_user_data(Fmt { info: Default::default() })
        .param_changed(|_, fmt, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let _ = fmt.info.parse(param);
        })
        .process(move |stream, fmt| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else { return };
            let (w, h) = (fmt.info.size().width as i32, fmt.info.size().height as i32);
            let swap = matches!(fmt.info.format(), VideoFormat::RGBx | VideoFormat::RGBA);
            let chunk = d.chunk();
            let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
            let stride = if chunk.stride() > 0 { chunk.stride() as usize } else { w as usize * 4 };
            let Some(src) = d.data() else { return };
            if w <= 0 || h <= 0 || size == 0 || offset + stride * (h as usize - 1) + w as usize * 4 > src.len() {
                return;
            }
            let src = &src[offset..];
            let mut sink = sh.sink.lock().unwrap();
            match sink.as_mut() {
                None => {
                    let mut img = vec![0u8; (w * h * 4) as usize];
                    copy_rows(src, stride, Rect { x: 0, y: 0, w, h }, w, h, swap, &mut img);
                    *sh.latest.lock().unwrap() = Some(Image { w, h, bgra: img });
                }
                Some(s) => {
                    let (ow, oh) = (s.enc.width as i32, s.enc.height as i32);
                    let mut out = vec![0u8; (ow * oh * 4) as usize];
                    copy_rows(src, stride, Rect { x: s.crop.x, y: s.crop.y, w: ow, h: oh }, w, h, swap, &mut out);
                    let t = s.t0.elapsed();
                    s.enc.push(Frame { bgra: out, t });
                }
            }
        })
        .register()
        .map_err(|e| format!("PipeWire listener: {e}"))?;

    let pod = format_pod(fps);
    let mut params = [Pod::from_bytes(&pod).ok_or("bad format pod")?];
    stream
        .connect(
            spa::utils::Direction::Input,
            Some(node),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| format!("PipeWire connect stream: {e}"))?;

    let ml = mainloop.clone();
    let sh = shared.clone();
    let timer = mainloop.loop_().add_timer(move |_| {
        if sh.stop.load(Ordering::SeqCst) {
            ml.quit();
        }
    });
    let _ = timer.update_timer(Some(Duration::from_millis(50)), Some(Duration::from_millis(50)));
    mainloop.run();
    Ok(())
}

/// Copies the `want` rect of a w*h source into `out` (want.w*want.h BGRA), black outside.
fn copy_rows(src: &[u8], stride: usize, want: Rect, w: i32, h: i32, swap: bool, out: &mut [u8]) {
    let r = want.intersect(&Rect { x: 0, y: 0, w, h });
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    let ox = (r.x - want.x) as usize;
    let oy = (r.y - want.y) as usize;
    for y in 0..r.h as usize {
        let s = &src[(r.y as usize + y) * stride + r.x as usize * 4..][..r.w as usize * 4];
        let d = &mut out[((oy + y) * want.w as usize + ox) * 4..][..r.w as usize * 4];
        d.copy_from_slice(s);
        for p in d.chunks_exact_mut(4) {
            if swap {
                p.swap(0, 2);
            }
            p[3] = 255;
        }
    }
}
