//! ScreenCaptureKit stream -> AVAssetWriter. Frames arrive on a serial queue and are
//! appended as-is (they are already cropped/scaled by the stream configuration).

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass, Message};
use objc2_av_foundation::*;
use objc2_core_foundation::{CFRetained, CGPoint, CGRect};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::kCVPixelFormatType_32BGRA;
use objc2_foundation::*;
use objc2_screen_capture_kit::*;

use super::Target;

#[derive(Default, Clone, Debug)]
pub struct Status {
    pub error: Option<String>,
    pub finished: bool,
    pub stream_stopped: bool,
    pub frames: u64,
    pub width: u32,
    pub height: u32,
}

static STATUS: Mutex<Status> = Mutex::new(Status {
    error: None,
    finished: false,
    stream_stopped: false,
    frames: 0,
    width: 0,
    height: 0,
});
static FRAMES: AtomicU64 = AtomicU64::new(0);
static STOPPING: AtomicBool = AtomicBool::new(false);

struct Rec {
    stream: Retained<SCStream>,
    writer: Retained<AVAssetWriter>,
    input: Retained<AVAssetWriterInput>,
    _output: Retained<StreamOutput>,
}
// The writer is only touched from the frame queue once capture is running.
unsafe impl Send for Rec {}

static REC: Mutex<Option<Rec>> = Mutex::new(None);

fn queue() -> &'static DispatchRetained<DispatchQueue> {
    static Q: OnceLock<DispatchRetained<DispatchQueue>> = OnceLock::new();
    Q.get_or_init(|| DispatchQueue::new("screenrec.frames", None))
}

pub fn status() -> Status {
    let mut s = STATUS.lock().unwrap().clone();
    s.frames = FRAMES.load(Ordering::SeqCst);
    s
}

fn set_error(e: String) {
    STATUS.lock().unwrap().error = Some(e);
}

fn ns_err(e: &NSError) -> String {
    e.localizedDescription().to_string()
}

pub struct OutputIvars {
    writer: Retained<AVAssetWriter>,
    input: Retained<AVAssetWriterInput>,
    started: Cell<bool>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "SRStreamOutput"]
    #[ivars = OutputIvars]
    struct StreamOutput;

    unsafe impl NSObjectProtocol for StreamOutput {}

    unsafe impl SCStreamOutput for StreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sb: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind != SCStreamOutputType::Screen || STOPPING.load(Ordering::SeqCst) || !frame_complete(sb) {
                return;
            }
            let iv = self.ivars();
            unsafe {
                if !iv.started.get() {
                    if !iv.writer.startWriting() {
                        set_error(iv.writer.error().map(|e| ns_err(&e)).unwrap_or_else(|| "could not start writing".into()));
                        return;
                    }
                    iv.writer.startSessionAtSourceTime(sb.presentation_time_stamp());
                    iv.started.set(true);
                }
                if iv.input.isReadyForMoreMediaData() && iv.input.appendSampleBuffer(sb) {
                    FRAMES.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    }

    unsafe impl SCStreamDelegate for StreamOutput {
        /// e.g. the captured window was closed.
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, _error: &NSError) {
            STATUS.lock().unwrap().stream_stopped = true;
        }
    }
);

impl StreamOutput {
    fn new(writer: Retained<AVAssetWriter>, input: Retained<AVAssetWriterInput>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars { writer, input, started: Cell::new(false) });
        unsafe { msg_send![super(this), init] }
    }
}

/// Idle/blank frames carry no new image; only append complete ones.
fn frame_complete(sb: &CMSampleBuffer) -> bool {
    unsafe {
        let Some(arr) = sb.sample_attachments_array(false) else { return false };
        let arr: &NSArray<NSDictionary<NSString, AnyObject>> = &*(CFRetained::as_ptr(&arr).as_ptr() as *const _);
        let Some(d) = arr.firstObject() else { return false };
        let Some(v) = d.objectForKey(SCStreamFrameInfoStatus) else { return false };
        match v.downcast::<NSNumber>() {
            Ok(n) => n.integerValue() == SCFrameStatus::Complete.0,
            Err(_) => false,
        }
    }
}

/// Builds the stream and writer asynchronously; progress shows up in `status()`.
pub fn start(target: Target, out: PathBuf, fps: u32, scale: f64) {
    let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let res = match unsafe { content.as_ref() } {
            Some(c) => unsafe { build(c, target, &out, fps, scale) },
            None => Err(unsafe { error.as_ref() }.map(ns_err).unwrap_or_else(|| "no shareable content".into())),
        };
        match res {
            Ok(rec) => {
                let started = RcBlock::new(|err: *mut NSError| {
                    if let Some(e) = unsafe { err.as_ref() } {
                        set_error(format!("Start capture: {}", ns_err(e)));
                    }
                });
                unsafe { rec.stream.startCaptureWithCompletionHandler(Some(&started)) };
                *REC.lock().unwrap() = Some(rec);
            }
            Err(e) => set_error(e),
        }
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
}

unsafe fn build(c: &SCShareableContent, target: Target, out: &PathBuf, fps: u32, scale: f64) -> Result<Rec, String> {
    let me = std::process::id() as i32;
    let own: Vec<Retained<SCRunningApplication>> = c.applications().iter().filter(|a| a.processID() == me).collect();
    let display_by_id = |id: u32| c.displays().iter().find(|d| d.displayID() == id);

    let (filter, size, source) = match target {
        Target::Window { id, .. } => {
            let w = c.windows().iter().find(|w| w.windowID() == id).ok_or("that window is gone")?;
            let f = w.frame();
            (SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &w), f.size, None)
        }
        Target::Display { display, .. } => {
            let d = display_by_id(display).ok_or("that display is gone")?;
            let f = SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                SCContentFilter::alloc(),
                &d,
                &NSArray::from_retained_slice(&own),
                &NSArray::new(),
            );
            (f, d.frame().size, None)
        }
        Target::Region { display, rect } => {
            let d = display_by_id(display).ok_or("that display is gone")?;
            let df = d.frame();
            let f = SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                SCContentFilter::alloc(),
                &d,
                &NSArray::from_retained_slice(&own),
                &NSArray::new(),
            );
            let src = CGRect::new(CGPoint::new(rect.origin.x - df.origin.x, rect.origin.y - df.origin.y), rect.size);
            (f, rect.size, Some(src))
        }
    };
    let w = (((size.width * scale).round() as usize).max(2)) & !1;
    let h = (((size.height * scale).round() as usize).max(2)) & !1;

    let cfg = SCStreamConfiguration::new();
    cfg.setWidth(w);
    cfg.setHeight(h);
    cfg.setMinimumFrameInterval(CMTime::new(1, fps as i32));
    cfg.setPixelFormat(kCVPixelFormatType_32BGRA);
    cfg.setShowsCursor(true);
    cfg.setQueueDepth(6);
    if let Some(src) = source {
        cfg.setSourceRect(src);
    }

    let _ = std::fs::remove_file(out);
    let url = NSURL::fileURLWithPath(&NSString::from_str(&out.to_string_lossy()));
    let writer = AVAssetWriter::initWithURL_fileType_error(AVAssetWriter::alloc(), &url, AVFileTypeMPEG4.ok_or("no MPEG-4 support")?)
        .map_err(|e| format!("Create MP4: {}", ns_err(&e)))?;

    let bitrate = ((w * h) as f64 * fps as f64 * 0.08).clamp(2e6, 50e6) as i64;
    let num = |v: i64| NSNumber::new_i64(v);
    let compression = NSDictionary::<NSString, AnyObject>::from_retained_objects(
        &[
            AVVideoAverageBitRateKey.ok_or("AVFoundation")?,
            AVVideoExpectedSourceFrameRateKey.ok_or("AVFoundation")?,
            AVVideoMaxKeyFrameIntervalKey.ok_or("AVFoundation")?,
        ],
        &[num(bitrate).into(), num(fps as i64).into(), num(fps as i64 * 2).into()],
    );
    let codec_ref: &AnyObject = AVVideoCodecTypeH264.ok_or("no H.264")?;
    let codec: Retained<AnyObject> = codec_ref.retain();
    let settings = NSDictionary::<NSString, AnyObject>::from_retained_objects(
        &[
            AVVideoCodecKey.ok_or("AVFoundation")?,
            AVVideoWidthKey.ok_or("AVFoundation")?,
            AVVideoHeightKey.ok_or("AVFoundation")?,
            AVVideoCompressionPropertiesKey.ok_or("AVFoundation")?,
        ],
        &[codec, num(w as i64).into(), num(h as i64).into(), compression.into()],
    );
    let input = AVAssetWriterInput::initWithMediaType_outputSettings(
        AVAssetWriterInput::alloc(),
        AVMediaTypeVideo.ok_or("AVFoundation")?,
        Some(&settings),
    );
    input.setExpectsMediaDataInRealTime(true);
    if !writer.canAddInput(&input) {
        return Err("the encoder refused these settings".into());
    }
    writer.addInput(&input);

    let output = StreamOutput::new(writer.clone(), input.clone());
    let stream = SCStream::initWithFilter_configuration_delegate(
        SCStream::alloc(),
        &filter,
        &cfg,
        Some(ProtocolObject::from_ref(&*output)),
    );
    stream
        .addStreamOutput_type_sampleHandlerQueue_error(ProtocolObject::from_ref(&*output), SCStreamOutputType::Screen, Some(queue()))
        .map_err(|e| format!("Stream output: {}", ns_err(&e)))?;

    {
        let mut s = STATUS.lock().unwrap();
        s.width = w as u32;
        s.height = h as u32;
    }
    Ok(Rec { stream, writer, input, _output: output })
}

/// Stops capture, then finishes the file on the frame queue (after any in-flight frame).
pub fn stop() {
    STOPPING.store(true, Ordering::SeqCst);
    let Some(rec) = REC.lock().unwrap().take() else {
        STATUS.lock().unwrap().finished = true;
        return;
    };
    let stream = rec.stream.clone();
    let rec = Mutex::new(Some(rec));
    let done = RcBlock::new(move |_err: *mut NSError| {
        if let Some(rec) = rec.lock().unwrap().take() {
            queue().exec_async(move || finish_writer(rec));
        }
    });
    unsafe { stream.stopCaptureWithCompletionHandler(Some(&done)) };
}

fn finish_writer(rec: Rec) {
    unsafe {
        if rec.writer.status() != AVAssetWriterStatus::Writing {
            STATUS.lock().unwrap().finished = true;
            return;
        }
        rec.input.markAsFinished();
        let done = RcBlock::new(|| {
            STATUS.lock().unwrap().finished = true;
        });
        rec.writer.finishWritingWithCompletionHandler(&done);
        // Keep the writer alive until it calls back.
        std::mem::forget(rec);
    }
}
