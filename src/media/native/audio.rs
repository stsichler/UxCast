//! System audio capture (WASAPI loopback of the default output) and a test
//! tone, as 44100 Hz / 16 bit / stereo PCM.

use std::f64::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE, PROPERTYKEY};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::{PCWSTR, implement};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

use super::{Agile, init};
use crate::media::alac::{CHANNELS, SAMPLE_RATE};
use crate::media::frames::{Pool, Unit};
use crate::media::screen_clock::Timer;
use crate::media::{AudioConfig, AudioSource};

/// Bytes of one sample of all channels.
const FRAME_BYTES: usize = CHANNELS * 2;

/// Sound that Windows keeps for us (100 ns units): 200 ms.
const WINDOWS_BUFFER: i64 = 2_000_000;

/// Size of buffers for pieces of sound (0.5 s): more than Windows keeps.
const BUFFER: usize = SAMPLE_RATE as usize / 2 * FRAME_BYTES;

/// Pieces of sound in use at once.
const BUFFERS: usize = 2;

/// How often to look for a new output while there is none.
const RETRY: Duration = Duration::from_secs(1);

pub struct Audio {
    source: Source,
    pool: Pool,
    /// Never set: the caller itself holds the buffers.
    stop: AtomicBool,
}

enum Source {
    System(Box<Agile<System>>),
    Test(Tone),
}

impl Audio {
    pub fn start(cfg: &AudioConfig) -> Result<Self> {
        init()?;
        let source = match cfg.source {
            AudioSource::Monitor => Source::System(Box::new(Agile(System::open()?))),
            AudioSource::Test => Source::Test(Tone::start()?),
        };
        Ok(Self {
            source,
            pool: Pool::new(BUFFERS, BUFFER),
            stop: AtomicBool::new(false),
        })
    }

    /// Next piece of sound, or `None` after `timeout`.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<Unit>> {
        let (pool, stop) = (&self.pool, &self.stop);
        let unit = |data: &[u8], time| pool.unit(data, time, false, stop);
        match &mut self.source {
            Source::System(system) => system.0.next(timeout, unit),
            Source::Test(tone) => Ok(tone.next(timeout, unit)),
        }
    }

    /// Delay of the output after the capture; not known.
    pub fn output_delay(&mut self) -> Duration {
        Duration::ZERO
    }
}

/// Wakes up the capture; set by Windows.
struct Event(HANDLE);

// SAFETY: events may be used from any thread
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    fn new() -> Result<Self> {
        // SAFETY: no pointers; the event is ours if valid
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(std::io::Error::last_os_error()).context("cannot create event");
        }
        Ok(Self(HANDLE(event)))
    }

    fn wait(&self, limit: Duration) {
        // Rounded up: not again and again for the last part of a millisecond
        let limit = limit.as_nanos().div_ceil(1_000_000).min(60_000);
        // SAFETY: valid event
        unsafe { WaitForSingleObject(self.0.0, limit as u32) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: ours, not used any more
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// What the capture waits for.
struct Changes {
    event: Event,
    /// Another output is the default one now.
    output: AtomicBool,
}

/// Hears from Windows when the default output changes.
#[implement(IMMNotificationClient)]
struct Listener(Arc<Changes>);

impl IMMNotificationClient_Impl for Listener_Impl {
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _device: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            self.0.output.store(true, Relaxed);
            // SAFETY: valid event
            unsafe { SetEvent(self.0.event.0.0) };
        }
        Ok(())
    }

    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

/// What the default output plays, whichever that is.
struct System {
    devices: IMMDeviceEnumerator,
    listener: IMMNotificationClient,
    changes: Arc<Changes>,
    /// `None` while there is no output.
    output: Option<Loopback>,
    /// When to look for an output again.
    retry: Instant,
}

impl System {
    fn open() -> Result<Self> {
        let changes = Arc::new(Changes {
            event: Event::new()?,
            output: AtomicBool::new(false),
        });
        let listener: IMMNotificationClient = Listener(changes.clone()).into();
        // SAFETY: plain values; the listener is removed on drop
        let devices: IMMDeviceEnumerator = unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("no Windows audio")?;
            devices.RegisterEndpointNotificationCallback(&listener)?;
            devices
        };
        let mut system = Self {
            devices,
            listener,
            changes,
            output: None,
            retry: Instant::now(),
        };
        let output = Loopback::open(&system.devices, &system.changes.event);
        system.output = Some(output.context("cannot capture system audio")?);
        Ok(system)
    }

    fn next(
        &mut self,
        timeout: Duration,
        unit: impl Fn(&[u8], Duration) -> Option<Unit>,
    ) -> Result<Option<Unit>> {
        let end = Instant::now() + timeout;
        loop {
            if self.changes.output.swap(false, Relaxed) {
                self.output = None;
                self.retry = Instant::now();
            }
            if self.output.is_none() && Instant::now() >= self.retry {
                self.output = Loopback::open(&self.devices, &self.changes.event).ok();
                self.retry = Instant::now() + RETRY;
            }
            if let Some(output) = &self.output {
                match output.next(&unit) {
                    Ok(Some(unit)) => return Ok(Some(unit)),
                    Ok(None) => {}
                    // Gone, or has another format now
                    Err(_) => {
                        self.output = None;
                        self.retry = Instant::now() + RETRY;
                    }
                }
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.changes.event.wait(left);
        }
    }
}

impl Drop for System {
    fn drop(&mut self) {
        // SAFETY: registered in `open`
        let _ = unsafe {
            self.devices
                .UnregisterEndpointNotificationCallback(&self.listener)
        };
    }
}

/// What one output plays.
struct Loopback {
    capture: IAudioClient,
    captured: IAudioCaptureClient,
    /// Plays silence: Windows delivers nothing while no program plays.
    silence: IAudioClient,
    silent: IAudioRenderClient,
    /// Size of the buffer for silence.
    room: u32,
}

impl Loopback {
    fn open(devices: &IMMDeviceEnumerator, event: &Event) -> Result<Self> {
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * FRAME_BYTES as u32,
            nBlockAlign: FRAME_BYTES as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // Windows converts from and to the format of the output
        let convert = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let listen = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        // SAFETY: valid pointers; the event lives as long as `System`
        unsafe {
            let device = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("no audio output")?;
            let client = |flags| -> Result<IAudioClient> {
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let shared = AUDCLNT_SHAREMODE_SHARED;
                client.Initialize(shared, flags, WINDOWS_BUFFER, 0, &format, None)?;
                Ok(client)
            };
            let silence = client(convert)?;
            let capture = client(convert | listen)?;
            capture.SetEventHandle(event.0)?;
            let loopback = Self {
                captured: capture.GetService()?,
                silent: silence.GetService()?,
                room: silence.GetBufferSize()?,
                capture,
                silence,
            };
            loopback.play_silence()?;
            loopback.silence.Start()?;
            loopback.capture.Start()?;
            Ok(loopback)
        }
    }

    fn play_silence(&self) -> Result<()> {
        // SAFETY: the buffer needs no data if it is marked as silent
        unsafe {
            let free = self.room - self.silence.GetCurrentPadding()?.min(self.room);
            if free > 0 {
                self.silent.GetBuffer(free)?;
                let silent = AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
                self.silent.ReleaseBuffer(free, silent)?;
            }
        }
        Ok(())
    }

    /// The next piece of sound, if there is one already.
    fn next(&self, unit: impl Fn(&[u8], Duration) -> Option<Unit>) -> Result<Option<Unit>> {
        static SILENCE: [u8; BUFFER] = [0; BUFFER];
        self.play_silence()?;
        let (mut data, mut frames, mut flags, mut time) = (std::ptr::null_mut(), 0, 0, 0);
        // SAFETY: valid pointers; the data is ours until it is released
        unsafe {
            if self.captured.GetNextPacketSize()? == 0 {
                return Ok(None);
            }
            self.captured
                .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut time))?;
            if frames == 0 {
                return Ok(None);
            }
            let len = (frames as usize * FRAME_BYTES).min(BUFFER);
            let sound = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                &SILENCE[..len]
            } else {
                std::slice::from_raw_parts(data, len)
            };
            // Time of the first sample, of the same clock as ours
            let time = if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
                let length = f64::from(frames) / f64::from(SAMPLE_RATE);
                crate::clock::now().saturating_sub(Duration::from_secs_f64(length))
            } else {
                Duration::from_nanos(time * 100)
            };
            let unit = unit(sound, time);
            self.captured.ReleaseBuffer(frames)?;
            Ok(unit)
        }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        // SAFETY: plain values
        unsafe {
            let _ = self.capture.Stop();
            let _ = self.silence.Stop();
        }
    }
}

/// A sine tone, as if captured.
struct Tone {
    timer: Timer,
    start: Duration,
    /// Samples (per channel) so far.
    position: u64,
}

impl Tone {
    const HERTZ: f64 = 440.0;
    const VOLUME: f64 = 0.2;
    /// Samples (per channel) in a piece of sound: 10 ms.
    const PIECE: usize = SAMPLE_RATE as usize / 100;

    fn start() -> Result<Self> {
        Ok(Self {
            timer: Timer::new().context("Windows too old: no precise timers")?,
            start: crate::clock::now(),
            position: 0,
        })
    }

    fn time(&self, position: u64) -> Duration {
        self.start + Duration::from_nanos(position * 1_000_000_000 / u64::from(SAMPLE_RATE))
    }

    fn next(
        &mut self,
        timeout: Duration,
        unit: impl Fn(&[u8], Duration) -> Option<Unit>,
    ) -> Option<Unit> {
        // It is complete when its last sample was "heard"
        let due = self.time(self.position + Self::PIECE as u64);
        let left = due.saturating_sub(crate::clock::now());
        if !left.is_zero() {
            self.timer.wait(left.min(timeout));
        }
        if left > timeout {
            return None;
        }
        let mut data = [0; Self::PIECE * FRAME_BYTES];
        for (i, frame) in data.chunks_exact_mut(FRAME_BYTES).enumerate() {
            let seconds = (self.position + i as u64) as f64 / f64::from(SAMPLE_RATE);
            let value = (seconds * Self::HERTZ * TAU).sin() * Self::VOLUME * f64::from(i16::MAX);
            for sample in frame.chunks_exact_mut(2) {
                sample.copy_from_slice(&(value as i16).to_le_bytes());
            }
        }
        let time = self.time(self.position);
        self.position += Self::PIECE as u64;
        unit(&data, time)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::AudioStream;
    use crate::media::alac::FRAME_SAMPLES;

    /// Sound comes all the time, also while nothing plays, and with times of
    /// our clock.
    #[test]
    fn system_audio_flows() {
        let source = AudioSource::Monitor;
        let Ok(mut stream) = AudioStream::start(&AudioConfig { source }) else {
            eprintln!("no audio output, skipped");
            return;
        };
        let mut next = || {
            let frame = stream.next(Duration::from_secs(2)).unwrap();
            frame.expect("audio within 2 s")
        };
        for _ in 0..20 {
            next();
        }
        let (first, mut last) = (next(), next());
        let operations = crate::heap_count::heap_operations(|| {
            for _ in 0..200 {
                last = next();
            }
        });
        assert_eq!(operations, 0);
        let age = crate::clock::now().as_secs_f64() - last.time.as_secs_f64();
        assert!((-0.01..0.2).contains(&age), "last frame is {age} s old");
        let samples = (last.position - first.position) as f64;
        assert_eq!(samples, (201 * FRAME_SAMPLES) as f64);
        let drift = (last.time - first.time).as_secs_f64() - samples / f64::from(SAMPLE_RATE);
        assert!(drift.abs() < 0.02, "clock and samples differ by {drift} s");
    }
}
