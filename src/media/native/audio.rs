//! System audio capture (WASAPI loopback of the default output), as 44100 Hz / 16 bit / stereo PCM.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE, PROPERTYKEY};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::{PCWSTR, implement};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

use super::marks::{Marks, State};
use super::{Agile, init};
use crate::media::alac::{CHANNELS, SAMPLE_RATE};
use crate::media::frames::{Pool, Unit};
use crate::media::screen_clock::Timer;
use crate::media::tone::Tone;
use crate::media::{AudioConfig, AudioSource};

/// Bytes of one sample of all channels, as we deliver it.
const FRAME_BYTES: usize = CHANNELS * 2;

/// `WAVE_FORMAT_IEEE_FLOAT`.
const FLOAT: u16 = 3;

/// Sound that Windows keeps for us (100 ns units): 200 ms.
const WINDOWS_BUFFER: i64 = 2_000_000;

/// Size of buffers for pieces of sound (0.5 s): more than Windows keeps.
const BUFFER: usize = SAMPLE_RATE as usize / 2 * FRAME_BYTES;

/// Pieces of sound in use at once.
const BUFFERS: usize = 2;

/// How often to look for a new output while there is none.
const RETRY: Duration = Duration::from_secs(1);

/// How long the start may wait for the delay of the output. Usually 0.3 s.
const MEASURE: Duration = Duration::from_secs(2);

pub struct Audio {
    source: Source,
    pool: Pool,
}

enum Source {
    System(Box<Agile<System>>),
    Test(Tone, Timer),
}

impl Audio {
    pub fn start(cfg: &AudioConfig) -> Result<Self> {
        init()?;
        let source = match cfg.source {
            AudioSource::Monitor => Source::System(Box::new(Agile(System::open()?))),
            AudioSource::Test => {
                let timer = Timer::new().context("Windows too old: no precise timers")?;
                Source::Test(Tone::start(), timer)
            }
        };
        Ok(Self {
            source,
            pool: Pool::new(BUFFERS, BUFFER),
        })
    }

    /// Next piece of sound, or `None` after `timeout`.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<Unit>> {
        let pool = &self.pool;
        let unit = |data: &[u8], time| pool.unit(data, time, false, None);
        match &mut self.source {
            Source::System(system) => system.0.next(timeout, unit),
            Source::Test(tone, timer) => Ok(tone.next(timeout, |t| timer.wait(t), unit)),
        }
    }

    /// Nothing to add: the times are already those of hearing.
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
        let output = Loopback::open_default(&system.devices, &system.changes.event);
        let output = system
            .output
            .insert(output.context("cannot capture system audio")?);
        // Later the times would jump
        output.measure(&system.changes.event, MEASURE)?;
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
                self.output = Loopback::open_default(&self.devices, &self.changes.event).ok();
                self.retry = Instant::now() + RETRY;
            }
            if let Some(output) = &mut self.output {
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
    /// Plays silence: Windows delivers nothing while no program plays. At
    /// first it plays the marks.
    silence: IAudioClient,
    silent: IAudioRenderClient,
    /// Size of the buffer for silence.
    room: u32,
    /// Tells when the marks are heard, in `ticks` per second.
    clock: IAudioClock,
    ticks: u64,
    marks: Marks,
    /// Captured sound as we deliver it.
    sound: Box<[u8; BUFFER]>,
}

impl Loopback {
    fn open_default(devices: &IMMDeviceEnumerator, event: &Event) -> Result<Self> {
        // SAFETY: plain values
        let device = unsafe { devices.GetDefaultAudioEndpoint(eRender, eConsole) };
        Self::open(&device.context("no audio output")?, event)
    }

    fn open(device: &IMMDevice, event: &Event) -> Result<Self> {
        // Floating point: the marks are not lost if the volume is low
        let frame = (CHANNELS * size_of::<f32>()) as u16;
        let format = WAVEFORMATEX {
            wFormatTag: FLOAT,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * u32::from(frame),
            nBlockAlign: frame,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        // Windows converts from and to the format of the output
        let convert = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let listen = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        // SAFETY: valid pointers; the event lives as long as `System`
        unsafe {
            let client = |flags| -> Result<IAudioClient> {
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let shared = AUDCLNT_SHAREMODE_SHARED;
                client.Initialize(shared, flags, WINDOWS_BUFFER, 0, &format, None)?;
                Ok(client)
            };
            let silence = client(convert)?;
            let capture = client(convert | listen)?;
            capture.SetEventHandle(event.0)?;
            let clock: IAudioClock = silence.GetService()?;
            let mut loopback = Self {
                captured: capture.GetService()?,
                silent: silence.GetService()?,
                room: silence.GetBufferSize()?,
                capture,
                silence,
                ticks: clock.GetFrequency()?,
                clock,
                marks: Marks::new(),
                sound: Box::new([0; BUFFER]),
            };
            loopback.play_silence()?;
            loopback.silence.Start()?;
            loopback.capture.Start()?;
            Ok(loopback)
        }
    }

    /// Wait until the delay of the output is known, at most for `limit`.
    fn measure(&mut self, event: &Event, limit: Duration) -> Result<()> {
        let end = Instant::now() + limit;
        while self.marks.state() == State::Measuring {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            event.wait(left);
            while self.read(|_, _| ())?.is_some() {}
        }
        Ok(())
    }

    fn play_silence(&mut self) -> Result<()> {
        // SAFETY: the buffer has room for `free` samples of all channels, and
        // needs no data if it is marked as silent
        unsafe {
            let free = self.room - self.silence.GetCurrentPadding()?.min(self.room);
            if free > 0 {
                let data = self.silent.GetBuffer(free)?;
                let mut flags = AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
                if self.marks.state() == State::Measuring {
                    let len = free as usize * CHANNELS;
                    self.marks
                        .play(std::slice::from_raw_parts_mut(data.cast(), len));
                    flags = 0;
                }
                self.silent.ReleaseBuffer(free, flags)?;
            }
        }
        Ok(())
    }

    /// When the first mark was heard, in seconds of our clock.
    fn began(&self) -> Option<f64> {
        let (mut position, mut time) = (0, 0);
        // SAFETY: valid pointers
        unsafe { self.clock.GetPosition(&mut position, Some(&mut time)) }.ok()?;
        (position > 0).then_some(time as f64 / 1e7 - position as f64 / self.ticks as f64)
    }

    /// Look for the marks in captured sound.
    fn find_marks(&mut self, samples: &[f32], time: u64, flags: u32) {
        static ONCE: Once = Once::new();
        if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 {
            self.marks.restart();
        }
        match self.began() {
            Some(began) if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0 => {
                self.marks.capture(samples, time as f64 / 1e7, began);
            }
            _ => self.marks.restart(),
        }
        if self.marks.state() == State::Failed {
            ONCE.call_once(|| {
                crate::status::warning!(
                    "cannot measure the delay of the audio output; sound can be out of step"
                );
            });
        }
    }

    /// The next piece of sound, if there is one already.
    fn next(&mut self, unit: impl Fn(&[u8], Duration) -> Option<Unit>) -> Result<Option<Unit>> {
        Ok(self.read(unit)?.flatten())
    }

    /// Pass the next piece of sound and its time to `take`, if there is one.
    fn read<T>(&mut self, take: impl FnOnce(&[u8], Duration) -> T) -> Result<Option<T>> {
        static SILENCE: [f32; BUFFER / 2] = [0.0; BUFFER / 2];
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
            let len = (frames as usize * CHANNELS).min(SILENCE.len());
            let samples = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                &SILENCE[..len]
            } else {
                std::slice::from_raw_parts(data.cast::<f32>(), len)
            };
            if self.marks.state() == State::Measuring {
                self.find_marks(samples, time, flags);
            }
            for (bytes, sample) in self.sound.chunks_exact_mut(2).zip(samples) {
                // Limits the value, too
                let value = (sample * 32768.0).round() as i16;
                bytes.copy_from_slice(&value.to_le_bytes());
            }
            // Time of the first sample, of the same clock as ours
            let time = if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
                let length = f64::from(frames) / f64::from(SAMPLE_RATE);
                crate::clock::now().saturating_sub(Duration::from_secs_f64(length))
            } else {
                let late = match self.marks.state() {
                    State::Late(seconds) => (seconds * 1e9) as i64,
                    State::Measuring | State::Failed => 0,
                };
                Duration::from_nanos((time * 100).saturating_add_signed(-late))
            };
            let taken = take(&self.sound[..len * 2], time);
            self.captured.ReleaseBuffer(frames)?;
            Ok(Some(taken))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::AudioStream;
    use crate::media::alac::FRAME_SAMPLES;

    /// Prints the delay of each output. By hand: the outputs differ.
    #[test]
    #[ignore = "to look at"]
    fn delay_of_each_output() {
        init().unwrap();
        // SAFETY: plain values
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let outputs = devices
                .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
                .unwrap();
            for i in 0..outputs.GetCount().unwrap() {
                let device = outputs.Item(i).unwrap();
                let id = device.GetId().unwrap().to_string().unwrap();
                let (event, start) = (Event::new().unwrap(), Instant::now());
                let mut output = Loopback::open(&device, &event).unwrap();
                output.measure(&event, MEASURE).unwrap();
                println!(
                    "{id}: {:?} after {:?}",
                    output.marks.state(),
                    start.elapsed()
                );
            }
        }
    }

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
