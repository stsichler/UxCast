//! `uxcast capture`: run the media pipelines without a receiver and report
//! frame rate, keyframes, bit rate and timing.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::clock;
use crate::media::alac::{FRAME_SAMPLES, SAMPLE_RATE};
use crate::media::{self, AudioConfig, AudioStream, VideoConfig, VideoStream};

const POLL: Duration = Duration::from_millis(500);

pub fn run(
    seconds: f64,
    video: Option<&VideoConfig>,
    audio: Option<&AudioConfig>,
    dump: Option<&Path>,
) -> Result<()> {
    media::init()?;
    video.map(VideoConfig::check).transpose()?;
    let run_time = Duration::from_secs_f64(seconds.max(0.0));
    std::thread::scope(|s| {
        let v = video.map(|cfg| s.spawn(move || capture_video(cfg, run_time, dump)));
        let a = audio.map(|cfg| s.spawn(move || capture_audio(cfg, run_time)));
        let v = v
            .map(|h| h.join().expect("video thread panicked"))
            .transpose();
        let a = a
            .map(|h| h.join().expect("audio thread panicked"))
            .transpose();
        for line in [v.context("video")?, a.context("audio")?]
            .into_iter()
            .flatten()
        {
            println!("{line}");
        }
        Ok(())
    })
}

fn capture_video(cfg: &VideoConfig, run_time: Duration, dump: Option<&Path>) -> Result<String> {
    let mut stream = VideoStream::start(cfg)?;
    let deadline = Instant::now() + run_time;
    let mut file = match dump {
        Some(p) => Some(BufWriter::new(
            File::create(p).with_context(|| format!("cannot create {}", p.display()))?,
        )),
        None => None,
    };
    let mut codec_data = Vec::new();
    let (mut frames, mut keyframes, mut bytes) = (0u64, 0u64, 0usize);
    let (mut first, mut last, mut max_gap) = (None, Duration::ZERO, Duration::ZERO);
    let expected = (run_time.as_secs_f64() * f64::from(cfg.fps)) as usize;
    let mut ages = Vec::with_capacity(expected.min(1 << 20) + 64);
    let (mut last_key, mut key_min, mut key_max) = (None::<u64>, u64::MAX, 0);
    while Instant::now() < deadline {
        if stream.closed(Duration::ZERO) {
            println!("screen sharing was stopped on the desktop, or the window closed");
            break;
        }
        let Some(f) = stream.next(POLL)? else {
            continue;
        };
        ages.push(clock::now().saturating_sub(f.time));
        if let Some(cd) = &f.codec_data {
            codec_data.clone_from(cd);
        }
        if let Some(w) = &mut file {
            media::write_annex_b(w, &codec_data, f)?;
        }
        match first {
            None => first = Some(f.time),
            Some(_) => max_gap = max_gap.max(f.time.saturating_sub(last)),
        }
        last = f.time;
        if f.keyframe {
            if let Some(k) = last_key {
                key_min = key_min.min(frames - k);
                key_max = key_max.max(frames - k);
            }
            last_key = Some(frames);
            keyframes += 1;
        }
        frames += 1;
        bytes += f.data.len();
    }
    if let Some(w) = &mut file {
        w.flush()?;
    }
    let span = last.saturating_sub(first.unwrap_or_default()).as_secs_f64();
    let fps = if span > 0.0 {
        (frames - 1) as f64 / span
    } else {
        0.0
    };
    let kbps = if span > 0.0 {
        bytes as f64 * 8.0 / span / 1000.0
    } else {
        0.0
    };
    let interval = match (key_min, key_max) {
        (u64::MAX, _) => "-".to_string(),
        (a, b) if a == b => a.to_string(),
        (a, b) => format!("{a}-{b}"),
    };
    Ok(format!(
        "video: {} {} {}x{}, {frames} frames in {span:.1} s ({fps:.1} fps), {keyframes} keyframes \
         (every {interval} frames), {kbps:.0} kbit/s, max gap {} ms, \
         latency {} ms (median, capture to encoded)",
        stream.codec().name(),
        stream.encoder_name(),
        cfg.width,
        cfg.height,
        max_gap.as_millis(),
        median(&mut ages).as_millis()
    ))
}

fn median(v: &mut [Duration]) -> Duration {
    v.sort();
    v.get(v.len() / 2).copied().unwrap_or_default()
}

fn capture_audio(cfg: &AudioConfig, run_time: Duration) -> Result<String> {
    let mut stream = AudioStream::start(cfg)?;
    let deadline = Instant::now() + run_time;
    let (mut frames, mut peak) = (0u64, 0u16);
    let mut first = None;
    let mut last = None;
    while Instant::now() < deadline {
        let Some(f) = stream.next(POLL)? else {
            continue;
        };
        peak = peak.max(
            f.samples
                .iter()
                .map(|s| s.unsigned_abs())
                .max()
                .unwrap_or(0),
        );
        first.get_or_insert((f.time, f.position));
        last = Some((f.time, f.position));
        frames += 1;
    }
    let (Some((t0, p0)), Some((t1, p1))) = (first, last) else {
        return Ok("audio: no frames".into());
    };
    // difference between the capture clock and the sample count
    let clock = t1.saturating_sub(t0).as_secs_f64();
    let samples = (p1 - p0) as f64 / f64::from(SAMPLE_RATE);
    let level = if peak == 0 {
        "silence".to_string()
    } else {
        format!("{:.1} dBFS", 20.0 * (f64::from(peak) / 32768.0).log10())
    };
    Ok(format!(
        "audio: {frames} frames ({FRAME_SAMPLES} samples), {:.1} s, clock vs. samples {:+.1} ms, peak {level}",
        samples + FRAME_SAMPLES as f64 / f64::from(SAMPLE_RATE),
        (clock - samples) * 1000.0
    ))
}
