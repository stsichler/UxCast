//! How long the default output takes until a sample is heard. System audio is
//! captured before that, while players show the picture in step with what is
//! heard; the sound is stamped that much later. On Linux it is the delay that
//! ALSA reports for the device behind the default output.
//!
//! The delay drops while a period plays and rises when the next one is
//! written. Read along with the captured sound, it would always be taken at
//! the same point of that cycle (right before the write, where it is
//! lowest); an own thread reads it at times that do not fit the cycle and
//! averages.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;

/// Reads averaged (3 s).
const READS: usize = 32;
/// Time between reads: no multiple of usual periods (5–25 ms).
const EVERY: Duration = Duration::from_millis(97);

pub struct OutputDelay {
    shared: Option<Arc<Shared>>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Shared {
    /// Average delay in µs, 0 while unknown.
    micros: AtomicU64,
    stop: Mutex<bool>,
    stopped: Condvar,
}

impl OutputDelay {
    /// Follow the delay of the default output; zero if it is not an ALSA
    /// device.
    pub fn of_default_output() -> Self {
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("output delay".into())
            .spawn(move || {
                if let Some((card, device, sub)) = alsa_device() {
                    let dir = format!("/proc/asound/card{card}/pcm{device}p/sub{sub}");
                    let dir = PathBuf::from(dir);
                    s.follow(&dir.join("status"), &dir.join("hw_params"));
                }
            })
            .ok();
        Self {
            shared: Some(shared),
            thread,
        }
    }

    /// No delay (test sound).
    pub fn none() -> Self {
        Self {
            shared: None,
            thread: None,
        }
    }

    /// Average of the last reads; zero while unknown.
    pub fn get(&self) -> Duration {
        self.shared.as_ref().map_or(Duration::ZERO, |s| {
            Duration::from_micros(s.micros.load(Ordering::Relaxed))
        })
    }
}

impl Drop for OutputDelay {
    fn drop(&mut self) {
        if let Some(s) = &self.shared {
            *s.stop.lock().unwrap_or_else(PoisonError::into_inner) = true;
            s.stopped.notify_all();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Shared {
    /// Read the delay until stopped, at least once.
    fn follow(&self, status: &Path, params: &Path) {
        let mut reads = [Duration::ZERO; READS];
        let mut count = 0;
        let mut stop = self.stop.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            // Not while the device stands still
            if let Some(delay) = read_delay(status, params) {
                reads[count % READS] = delay;
                count += 1;
                let n = count.min(READS);
                let average = reads[..n].iter().sum::<Duration>() / n as u32;
                self.micros
                    .store(average.as_micros() as u64, Ordering::Relaxed);
            }
            if *stop {
                break;
            }
            stop = self
                .stopped
                .wait_timeout(stop, EVERY)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// ALSA card, device and subdevice of the default output, as PulseAudio (or
/// PipeWire in its place) lists it. Not with GStreamer's device monitor: it
/// prefers PipeWire's device provider, which can crash when stopped soon
/// after the start (PipeWire 1.6).
fn alsa_device() -> Option<(u32, u32, u32)> {
    let provider = gst::DeviceProviderFactory::by_name("pulsedeviceprovider")?;
    provider.start().ok()?;
    let found = provider.devices().into_iter().find_map(|device| {
        if device.device_class() != "Audio/Sink" {
            return None;
        }
        let p = device.properties()?;
        if !p.get::<bool>("is-default").unwrap_or(false) {
            return None;
        }
        let number = |name| text(&p, name)?.parse().ok();
        Some((
            number("alsa.card")?,
            number("alsa.device")?,
            number("alsa.subdevice").unwrap_or(0),
        ))
    });
    provider.stop();
    found
}

/// A property as text, whatever its type.
fn text(s: &gst::StructureRef, name: &str) -> Option<String> {
    let value = s.value(name).ok()?.transform::<String>().ok()?;
    value.get::<String>().ok()
}

/// Delay of a running device: samples written but not yet played.
fn read_delay(status: &Path, params: &Path) -> Option<Duration> {
    let mut buf = [0; 1024];
    let status = read(status, &mut buf)?;
    if field(status, "state")? != "RUNNING" {
        return None;
    }
    let frames: u64 = field(status, "delay")?.parse().ok()?;
    let mut buf = [0; 1024];
    let params = read(params, &mut buf)?;
    // "48000 (48000/1)"
    let rate: u64 = field(params, "rate")?.split(' ').next()?.parse().ok()?;
    (rate > 0).then(|| Duration::from_micros(frames * 1_000_000 / rate))
}

/// A whole small file, without heap.
fn read<'a>(path: &Path, buf: &'a mut [u8]) -> Option<&'a str> {
    let mut file = File::open(path).ok()?;
    let mut len = 0;
    loop {
        match file.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(_) => return None,
        }
        if len == buf.len() {
            break;
        }
    }
    std::str::from_utf8(&buf[..len]).ok()
}

/// Value of a line `name: value` (ALSA pads the name with spaces).
fn field<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == name).then(|| value.trim())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = "state: RUNNING\n\
        owner_pid   : 1234\n\
        trigger_time: 100.5\n\
        tstamp      : 200.5\n\
        delay       : 2048\n\
        avail       : 30000\n";

    fn files(dir: &Path, status: &str) -> (PathBuf, PathBuf) {
        std::fs::create_dir_all(dir).unwrap();
        let files = (dir.join("status"), dir.join("hw_params"));
        std::fs::write(&files.0, status).unwrap();
        std::fs::write(
            &files.1,
            "access: MMAP_INTERLEAVED\nrate: 48000 (48000/1)\n",
        )
        .unwrap();
        files
    }

    #[test]
    fn delay_of_a_running_device() {
        let dir = std::env::temp_dir().join(format!("uxcast-speaker-{}", std::process::id()));
        let (status, params) = files(&dir, STATUS);
        assert_eq!(
            read_delay(&status, &params),
            Some(Duration::from_micros(42_666))
        );
        // Stopped before: reads once. Reads go on while streaming.
        let shared = Shared::default();
        *shared.stop.lock().unwrap() = true;
        let heap = crate::heap_count::heap_operations(|| shared.follow(&status, &params));
        assert_eq!(heap, 0, "heap operations");
        assert_eq!(shared.micros.load(Ordering::Relaxed), 42_666);
        std::fs::write(&status, "closed\n").unwrap();
        assert_eq!(read_delay(&status, &params), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unknown_device_has_no_delay() {
        assert_eq!(OutputDelay::none().get(), Duration::ZERO);
        let missing = Path::new("/nonexistent/uxcast");
        let shared = Shared::default();
        *shared.stop.lock().unwrap() = true;
        shared.follow(&missing.join("status"), &missing.join("hw_params"));
        assert_eq!(shared.micros.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn stops_at_once() {
        crate::media::init().unwrap();
        let delay = OutputDelay::of_default_output();
        let start = std::time::Instant::now();
        drop(delay);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }
}
