//! Frames (BGRA + timestamp) -> I420 -> OpenH264 -> MP4, on its own thread.
//! If the encoder falls behind, new frames are dropped rather than queued.

use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::Duration;

use mp4::{AvcConfig, MediaConfig, Mp4Config, Mp4Sample, Mp4Writer, TrackConfig, TrackType};
use openh264::encoder::{BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode, UsageType};
use openh264::formats::YUVSlices;
use openh264::OpenH264API;

const TIMESCALE: u32 = 90_000;

pub struct Frame {
    /// w*h*4 bytes, B G R A, top-down.
    pub bgra: Vec<u8>,
    /// Since recording start.
    pub t: Duration,
}

#[derive(Debug)]
pub struct Stats {
    pub frames: u64,
    pub dropped: u64,
    pub width: u32,
    pub height: u32,
    pub seconds: f64,
    pub path: PathBuf,
}

pub struct EncoderThread {
    tx: Option<SyncSender<Frame>>,
    join: Option<JoinHandle<Result<Stats, String>>>,
    dropped: u64,
    pub width: u32,
    pub height: u32,
}

impl EncoderThread {
    /// `w` and `h` must be even.
    pub fn spawn(path: PathBuf, w: u32, h: u32, fps: u32) -> EncoderThread {
        let (tx, rx) = sync_channel::<Frame>(3);
        let join = std::thread::spawn(move || run(rx, path, w, h, fps));
        EncoderThread { tx: Some(tx), join: Some(join), dropped: 0, width: w, height: h }
    }

    /// Returns false once the encoder has failed (call `finish` for the error).
    pub fn push(&mut self, f: Frame) -> bool {
        match self.tx.as_ref().map(|tx| tx.try_send(f)) {
            Some(Ok(())) => true,
            Some(Err(TrySendError::Full(_))) => {
                self.dropped += 1;
                true
            }
            _ => false,
        }
    }

    pub fn finish(mut self) -> Result<Stats, String> {
        drop(self.tx.take());
        let mut s = self.join.take().unwrap().join().map_err(|_| "encoder crashed".to_string())??;
        s.dropped = self.dropped;
        Ok(s)
    }
}

fn split_nals(annexb: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut start = None;
    while i + 3 <= annexb.len() {
        let sc = if annexb[i..].starts_with(&[0, 0, 1]) {
            3
        } else if annexb[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else {
            0
        };
        if sc > 0 {
            if let Some(s) = start {
                out.push(&annexb[s..i]);
            }
            i += sc;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        out.push(&annexb[s..]);
    }
    out.into_iter()
        .map(|n| {
            let mut n = n;
            while n.last() == Some(&0) {
                n = &n[..n.len() - 1];
            }
            n
        })
        .filter(|n| !n.is_empty())
        .collect()
}

/// BT.709 limited range, 2x2 chroma averaging.
fn bgra_to_i420(src: &[u8], w: usize, h: usize, y: &mut [u8], u: &mut [u8], v: &mut [u8]) {
    for row in 0..h {
        let s = &src[row * w * 4..(row + 1) * w * 4];
        let d = &mut y[row * w..(row + 1) * w];
        for x in 0..w {
            let (b, g, r) = (s[x * 4] as i32, s[x * 4 + 1] as i32, s[x * 4 + 2] as i32);
            d[x] = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
        }
    }
    let cw = w / 2;
    for cy in 0..h / 2 {
        let r0 = &src[(cy * 2) * w * 4..(cy * 2 + 1) * w * 4];
        let r1 = &src[(cy * 2 + 1) * w * 4..(cy * 2 + 2) * w * 4];
        for cx in 0..cw {
            let mut acc = [0i32; 3];
            for row in [r0, r1] {
                for k in 0..2 {
                    let p = (cx * 2 + k) * 4;
                    acc[0] += row[p] as i32;
                    acc[1] += row[p + 1] as i32;
                    acc[2] += row[p + 2] as i32;
                }
            }
            let (b, g, r) = (acc[0] / 4, acc[1] / 4, acc[2] / 4);
            u[cy * cw + cx] = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            v[cy * cw + cx] = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
        }
    }
}

struct Pending {
    data: Vec<u8>,
    t: u64,
    sync: bool,
}

fn run(rx: std::sync::mpsc::Receiver<Frame>, path: PathBuf, w: u32, h: u32, fps: u32) -> Result<Stats, String> {
    let bitrate = ((w as f64 * h as f64 * fps as f64 * 0.08) as u32).clamp(2_000_000, 50_000_000);
    let threads = std::thread::available_parallelism().map(|n| n.get().min(8)).unwrap_or(4) as u16;
    let cfg = EncoderConfig::new()
        .bitrate(BitRate::from_bps(bitrate))
        .max_frame_rate(FrameRate::from_hz(fps as f32))
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .complexity(Complexity::Low)
        .intra_frame_period(IntraFramePeriod::from_num_frames(fps * 2))
        .skip_frames(false)
        .adaptive_quantization(false)
        .background_detection(false)
        .num_threads(threads);
    let mut enc = Encoder::with_api_config(OpenH264API::from_source(), cfg).map_err(|e| format!("H.264 encoder: {e}"))?;

    let _ = std::fs::remove_file(&path);
    let file = File::create(&path).map_err(|e| format!("Create {}: {e}", path.display()))?;
    let mut mp4 = Mp4Writer::write_start(
        BufWriter::new(file),
        &Mp4Config {
            major_brand: (*b"isom").into(),
            minor_version: 512,
            compatible_brands: vec![(*b"isom").into(), (*b"iso2").into(), (*b"avc1").into(), (*b"mp41").into()],
            timescale: 1000,
        },
    )
    .map_err(|e| format!("MP4: {e}"))?;

    let (wu, hu) = (w as usize, h as usize);
    let mut y = vec![0u8; wu * hu];
    let mut u = vec![0u8; wu * hu / 4];
    let mut v = vec![0u8; wu * hu / 4];
    let mut track = false;
    let mut pending: Option<Pending> = None;
    let mut frames = 0u64;
    let mut last_t = 0u64;
    let frame_dur = (TIMESCALE / fps.max(1)) as u64;
    let mut base: Option<Duration> = None;

    let write = |mp4: &mut Mp4Writer<BufWriter<File>>, p: Pending, end: u64| -> Result<(), String> {
        let dur = end.saturating_sub(p.t).max(1) as u32;
        mp4.write_sample(1, &Mp4Sample { start_time: p.t, duration: dur, rendering_offset: 0, is_sync: p.sync, bytes: p.data.into() })
            .map_err(|e| format!("MP4 write: {e}"))
    };

    for f in rx {
        if f.bgra.len() != wu * hu * 4 {
            continue;
        }
        bgra_to_i420(&f.bgra, wu, hu, &mut y, &mut u, &mut v);
        let yuv = YUVSlices::new((&y, &u, &v), (wu, hu), (wu, wu / 2, wu / 2));
        let bs = enc.encode(&yuv).map_err(|e| format!("Encoding: {e}"))?;
        let ft = bs.frame_type();
        if matches!(ft, FrameType::Skip | FrameType::Invalid) {
            continue;
        }
        let annexb = bs.to_vec();
        let nals = split_nals(&annexb);
        if !track {
            let sps = nals.iter().find(|n| n[0] & 0x1f == 7);
            let pps = nals.iter().find(|n| n[0] & 0x1f == 8);
            let (Some(sps), Some(pps)) = (sps, pps) else { continue };
            mp4.add_track(&TrackConfig {
                track_type: TrackType::Video,
                timescale: TIMESCALE,
                language: "und".into(),
                media_conf: MediaConfig::AvcConfig(AvcConfig {
                    width: w as u16,
                    height: h as u16,
                    seq_param_set: sps.to_vec(),
                    pic_param_set: pps.to_vec(),
                }),
            })
            .map_err(|e| format!("MP4 track: {e}"))?;
            track = true;
        }
        let mut avcc = Vec::with_capacity(annexb.len() + 16);
        for n in nals.iter().filter(|n| !matches!(n[0] & 0x1f, 7 | 8 | 9)) {
            avcc.extend_from_slice(&(n.len() as u32).to_be_bytes());
            avcc.extend_from_slice(n);
        }
        // The file starts at the first frame we actually encode.
        let rel = f.t.saturating_sub(*base.get_or_insert(f.t));
        let t = (rel.as_secs_f64() * TIMESCALE as f64) as u64;
        let t = if frames > 0 { t.max(last_t + 1) } else { t };
        if let Some(p) = pending.take() {
            write(&mut mp4, p, t)?;
        }
        pending = Some(Pending { data: avcc, t, sync: matches!(ft, FrameType::IDR | FrameType::I) });
        last_t = t;
        frames += 1;
    }
    if let Some(p) = pending.take() {
        let end = p.t + frame_dur;
        write(&mut mp4, p, end)?;
        last_t = end;
    }
    if track {
        mp4.write_end().map_err(|e| format!("MP4 finish: {e}"))?;
    }
    Ok(Stats { frames, dropped: 0, width: w, height: h, seconds: last_t as f64 / TIMESCALE as f64, path })
}
