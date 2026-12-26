//! Screen capture and H.264/H.265 encoding.
//!
//! A thread takes the newest picture at each frame time, in step with the
//! screen ([`ScreenClock`]), scales it into a frame from the encoder's pool
//! and hands it over. If the encoder or the network falls behind, raw frames
//! are dropped, encoded ones never (that would break the stream).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Error, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::Interface;

use super::encoder::{self, Encoder, FineTicks, Found, Mft, Outlet};
use super::scale::Scaler;
use super::screen::{self, Change, Device, Screen, TestPattern};
use super::window::WindowCapture;
use super::{Agile, ComThread, from_mf_time, join_within, mf_time};
use crate::media::FRAME_BUFFER;
use crate::media::bitstream::Codec;
use crate::media::frames::{Pool, Unit};
use crate::media::monitors::Target;
use crate::media::screen_clock::{self, ScreenClock};
use crate::media::video::{FIRST_FRAME_TIMEOUT, VideoConfig, VideoSource};

/// Encoded frames that can wait for the network.
const ENCODED_QUEUE: u64 = 8;

/// Buffers for encoded frames: the queue, one being filled, and two that the
/// caller holds.
const UNIT_BUFFERS: usize = ENCODED_QUEUE as usize + 3;

/// Raw frames the encoder can hold.
const RAW_FRAMES: u32 = 8;

/// Limit for filling all queues at the start.
const FILL_TIMEOUT: Duration = Duration::from_secs(2);

/// Limit for opening capture and encoder.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// Limit for ending the threads; one that hangs in a driver is left behind.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Frames dropped while [`Video::fill_queues`] fills the queues.
const DROPPED_FRAMES: u32 = 3;

/// A way to capture and encode.
pub struct Attempt {
    pub codec: Codec,
    pub encoder: Encoder,
    /// What to capture. A window may have another title by the next attempt.
    target: Target,
    /// What it means if it does not work.
    pub warning: String,
}

/// What is captured; the capture itself belongs to each [`Video`].
pub struct Capture(Target);

impl Capture {
    /// Whether the window was closed; Windows does not end other captures.
    pub fn closed(&self, _wait: Duration) -> bool {
        self.0.closed()
    }
}

/// The ways to capture and encode, best first.
pub fn open(cfg: &VideoConfig) -> Result<(Capture, Vec<Attempt>)> {
    super::init()?;
    let all = cfg.candidates()?;
    let mut found = Vec::new();
    for &(codec, encoder) in &all {
        if let Some(f) = encoder::find(encoder, codec)? {
            found.push((codec, encoder, f.adapter));
        }
    }
    if found.is_empty() {
        let names: Vec<_> = all.iter().map(|(c, e)| e.name(*c)).collect();
        bail!("no video encoder found ({})", names.join(", "));
    }
    let target = Target::find(&cfg.part)?;
    if let Ok(screen) = screen::adapter_of(target.monitor()) {
        prefer_adapter(&mut found, screen);
    }
    let attempts = found.into_iter().map(|(codec, encoder, _)| Attempt {
        codec,
        encoder,
        target,
        warning: format!("encoder {} does not work", encoder.name(codec)),
    });
    Ok((Capture(target), attempts.collect()))
}

/// Move the encoders of the screen's adapter to the front of their codec:
/// frames for others take a detour through system memory.
fn prefer_adapter(found: &mut [(Codec, Encoder, Option<u64>)], screen: u64) {
    for same_codec in found.chunk_by_mut(|a, b| a.0 == b.0) {
        same_codec.sort_by_key(|(_, _, adapter)| *adapter != Some(screen));
    }
}

/// What the capture thread and the caller share.
struct Shared {
    stop: AtomicBool,
    /// The first error of a thread.
    failed: Mutex<Option<Error>>,
    /// Encoded frames waiting for the caller.
    waiting: AtomicU64,
    /// Frames the encoder asked for (asynchronous encoders).
    wanted: Mutex<u32>,
    /// `wanted` rose.
    asked: Condvar,
    /// Ask the encoder for a keyframe.
    keyframe: AtomicBool,
    /// While set, report each dropped raw frame here.
    overruns: Mutex<Option<SyncSender<()>>>,
}

impl Shared {
    fn fail(&self, e: Error) {
        let mut failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        if failed.is_none() && !self.stop.load(Relaxed) {
            *failed = Some(e);
        }
    }

    fn take_error(&self) -> Option<Error> {
        self.failed.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// The encoder asks for a frame.
    fn ask(&self) {
        *self.wanted.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.asked.notify_one();
    }

    /// Wait until the encoder asks for a frame, at most for `limit`. Returns
    /// whether it did.
    fn asked_within(&self, limit: Duration) -> bool {
        let wanted = self.wanted.lock().unwrap_or_else(|e| e.into_inner());
        let result = self.asked.wait_timeout_while(wanted, limit, |w| *w == 0);
        *result.unwrap_or_else(|e| e.into_inner()).0 > 0
    }

    /// The encoder gets a frame that it asked for.
    fn answer(&self) {
        *self.wanted.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    }

    fn overrun(&self) {
        if let Some(tx) = &*self.overruns.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = tx.try_send(());
        }
    }
}

/// A running capture with encoder.
pub struct Video {
    units: Option<Receiver<Unit>>,
    shared: Arc<Shared>,
    capture: Option<JoinHandle<()>>,
    /// The keyframe found by [`Self::fill_queues`].
    first: Option<Unit>,
    /// Time spent in [`Self::next`] since the last frame.
    waited: Duration,
}

impl Video {
    pub fn start(cfg: &VideoConfig, attempt: &Attempt) -> Result<Self> {
        super::init()?;
        let found = encoder::find(attempt.encoder, attempt.codec)?.context("encoder is gone")?;
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            failed: Mutex::new(None),
            waiting: AtomicU64::new(0),
            wanted: Mutex::new(0),
            asked: Condvar::new(),
            keyframe: AtomicBool::new(false),
            overruns: Mutex::new(None),
        });
        // Room for all buffers, so sending never waits
        let (units_tx, units) = sync_channel(UNIT_BUFFERS);
        let (ready_tx, ready) = sync_channel(1);
        let (cfg, codec, found) = (cfg.clone(), attempt.codec, Agile(found));
        let (encoder, target) = (attempt.encoder, attempt.target);
        let s = shared.clone();
        let capture = std::thread::Builder::new()
            .name("uxcast-video".into())
            .spawn(move || {
                let found = found;
                // both dropped after the session
                let _ticks = FineTicks::needed_by(encoder);
                let com = ComThread::join();
                let session = com
                    .as_ref()
                    .map_err(|e| anyhow!("{e}"))
                    .and_then(|_| Session::start(&cfg, target, codec, &found.0, &s, units_tx));
                let mut session = match session {
                    Ok(session) => {
                        let _ = ready_tx.send(Ok(()));
                        session
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                if let Err(e) = session.run(&cfg) {
                    s.fail(e);
                }
            })?;
        let video = Self {
            units: Some(units),
            shared,
            capture: Some(capture),
            first: None,
            waited: Duration::ZERO,
        };
        match ready.recv_timeout(START_TIMEOUT) {
            Ok(started) => started.map(|()| video),
            Err(RecvTimeoutError::Timeout) => bail!("capture or encoder hangs at the start"),
            Err(RecvTimeoutError::Disconnected) => bail!("capture thread ended"),
        }
    }

    /// Next encoded frame as a byte stream, or `None` after `timeout`.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<Unit>> {
        if let Some(unit) = self.first.take() {
            return Ok(Some(unit));
        }
        let units = self.units.as_ref().context("stopped")?;
        match units.recv_timeout(timeout) {
            Ok(unit) => {
                self.shared.waiting.fetch_sub(1, Relaxed);
                self.waited = Duration::ZERO;
                Ok(Some(unit))
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(e) = self.shared.take_error() {
                    return Err(e);
                }
                // Frames come all the time, even if the screen stands still
                self.waited += timeout;
                if self.waited > FIRST_FRAME_TIMEOUT {
                    bail!("no video frame within 5 s (capture or encoder hangs)");
                }
                Ok(None)
            }
            Err(RecvTimeoutError::Disconnected) => Err(self
                .shared
                .take_error()
                .unwrap_or_else(|| anyhow!("capture ended"))),
        }
    }

    /// Let all queues fill up once, as if the network stalled. Then all
    /// buffers exist, also those of encoder and graphics driver, and memory
    /// use stays the same from now on. Starts over with a new keyframe.
    pub fn fill_queues(&mut self) -> Result<()> {
        let (tx, overruns) = sync_channel(DROPPED_FRAMES as usize);
        *self
            .shared
            .overruns
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(tx);
        let end = Instant::now() + FILL_TIMEOUT;
        for _ in 0..DROPPED_FRAMES {
            let left = end.saturating_duration_since(Instant::now());
            if overruns.recv_timeout(left).is_err() {
                break;
            }
        }
        *self
            .shared
            .overruns
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        while self.next(Duration::ZERO)?.is_some() {}
        let mut next = || {
            let unit = self.next(FIRST_FRAME_TIMEOUT)?;
            unit.context("no video frame within 5 s")
        };
        // Skip what was captured before the dropped frames: no gap later on
        let drained = crate::clock::now();
        while next()?.time < drained {}
        // A keyframe captured after asking for it is ours
        let asked = crate::clock::now();
        self.shared.keyframe.store(true, Relaxed);
        let mut next = || {
            let unit = self.next(FIRST_FRAME_TIMEOUT)?;
            unit.context("no video frame within 5 s")
        };
        let until = Instant::now() + FILL_TIMEOUT;
        loop {
            let unit = next()?;
            if unit.keyframe && (unit.time >= asked || Instant::now() > until) {
                self.first = Some(unit);
                return Ok(());
            }
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        // gives the buffers back that a thread may wait for
        self.first = None;
        self.units = None;
        if let Some(t) = self.capture.take() {
            join_within(&t, STOP_TIMEOUT);
        }
    }
}

/// What is captured.
enum Source {
    Screen(Screen),
    Window(WindowCapture),
    Test(TestPattern),
}

impl Source {
    fn picture(&self) -> &ID3D11Texture2D {
        match self {
            Source::Screen(s) => s.picture(),
            Source::Window(w) => w.picture(),
            Source::Test(t) => t.picture(),
        }
    }

    fn size(&self) -> (u32, u32) {
        match self {
            Source::Screen(s) => s.size(),
            Source::Window(w) => w.size(),
            Source::Test(t) => t.size(),
        }
    }

    /// Take the newest picture.
    fn update(&mut self, device: &Device) -> Result<Change> {
        match self {
            Source::Screen(s) => s.update(device, 0),
            Source::Window(w) => w.update(device),
            Source::Test(t) => {
                t.update(device);
                Ok(Change::Nothing)
            }
        }
    }
}

/// Frames for the encoder through system memory: for an encoder on another
/// adapter, or in software.
struct ViaMemory {
    /// Scaled frame in graphics memory.
    frame: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    size: (u32, u32),
}

/// The way of encoded frames from the encoder to the caller.
struct Output {
    outlet: Outlet,
    pool: Pool,
    units: SyncSender<Unit>,
}

impl Output {
    /// Pass on the next encoded frame. Returns whether there was one, or
    /// `None` when stopped.
    fn pass_on(&mut self, shared: &Shared) -> Result<Option<bool>> {
        let pool = &self.pool;
        let unit = self
            .outlet
            .next(|data, t, key| pool.unit(data, from_mf_time(t), key, &shared.stop))?;
        let Some(unit) = unit else {
            return Ok(Some(false));
        };
        let Some(unit) = unit else {
            return Ok(None);
        };
        shared.waiting.fetch_add(1, Relaxed);
        Ok(self.units.try_send(unit).is_ok().then_some(true))
    }
}

/// Everything of a running capture; lives on the capture thread.
struct Session {
    device: Device,
    source: Source,
    scaler: Scaler,
    mft: Mft,
    /// Frames for the encoder, reused when it lets go of them.
    frames: IMFVideoSampleAllocatorEx,
    memory: Option<ViaMemory>,
    shared: Arc<Shared>,
    /// Passes on encoded frames, if this thread does so (synchronous
    /// encoders); else the event thread has it.
    output: Option<Output>,
    events: Option<JoinHandle<()>>,
    clock: ScreenClock,
}

impl Session {
    fn start(
        cfg: &VideoConfig,
        target: Target,
        codec: Codec,
        found: &Found,
        shared: &Arc<Shared>,
        units: SyncSender<Unit>,
    ) -> Result<Self> {
        let output = (cfg.width, cfg.height);
        let (device, source) = match (cfg.source, target) {
            (VideoSource::Screen, Target::Monitor(monitor)) => {
                let (d, s) = Screen::open(monitor)?;
                (d, Source::Screen(s))
            }
            (VideoSource::Screen, Target::Window(window)) => {
                let (d, w) = WindowCapture::open(window)?;
                (d, Source::Window(w))
            }
            (VideoSource::Test, _) => {
                let (d, t) = TestPattern::open(output)?;
                (d, Source::Test(t))
            }
        };
        let scaler = new_scaler(&device, &source, cfg)?;
        // SAFETY: valid pointers; the allocator is ours
        let (manager, frames) = unsafe {
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("no device manager")?;
            if device.video {
                manager.ResetDevice(&device.device, token)?;
            }
            let mut p = std::ptr::null_mut();
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut p)?;
            (manager, IMFVideoSampleAllocatorEx::from_raw(p))
        };
        // In graphics memory if the encoder is on the screen's adapter
        let same = found.adapter.is_none_or(|a| a == device.adapter);
        let mut mft = None;
        if same && found.adapter.is_some() && device.video {
            mft = Mft::start(found, codec, cfg, Some(&manager)).ok();
        }
        let gpu = mft.is_some();
        let mut mft = match mft {
            Some(m) => m,
            None => Mft::start(found, codec, cfg, None)?,
        };
        let memory = if gpu {
            None
        } else {
            let (format, height) = scaler.output_format(cfg.height);
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: cfg.width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let frame = device.texture(&desc)?;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let staging = device.texture(&desc)?;
            Some(ViaMemory {
                frame,
                staging,
                size: output,
            })
        };
        // SAFETY: plain values
        unsafe {
            if gpu {
                frames.SetDirectXManager(&manager)?;
            }
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1)?;
            let attributes = attributes.context("no attributes")?;
            let bind = D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0;
            attributes.SetUINT32(&MF_SA_D3D11_BINDFLAGS, bind as u32)?;
            frames
                .InitializeSampleAllocatorEx(
                    RAW_FRAMES,
                    RAW_FRAMES,
                    &attributes,
                    &encoder::video_type(&MFVideoFormat_NV12, cfg)?,
                )
                .context("cannot allocate frames for the encoder")?;
        }
        let output = Output {
            outlet: mft.outlet.take().context("no output")?,
            pool: Pool::new(UNIT_BUFFERS, FRAME_BUFFER),
            units,
        };
        let mut session = Self {
            device,
            source,
            scaler,
            mft,
            frames,
            memory,
            shared: shared.clone(),
            output: Some(output),
            events: None,
            clock: ScreenClock::new().context("Windows too old: no precise timers")?,
        };
        if let Some(events) = session.mft.events.clone() {
            let output = session.output.take().context("no output")?;
            let agile = Agile((output, events));
            let shared = shared.clone();
            let thread = std::thread::Builder::new()
                .name("uxcast-encoder".into())
                .spawn(move || {
                    // dropped after the encoder
                    let _com = ComThread::join();
                    let mut agile = agile;
                    let (output, events) = &mut agile.0;
                    if let Err(e) = handle_events(events, output, &shared) {
                        shared.fail(e);
                    }
                })?;
            session.events = Some(thread);
        }
        Ok(session)
    }

    /// Capture until asked to stop.
    fn run(&mut self, cfg: &VideoConfig) -> Result<()> {
        let mut due = crate::clock::now();
        while !self.shared.stop.load(Relaxed) {
            // looked up each time: the screen may change its mode
            let refresh = screen_clock::refresh_period();
            let step = refresh.and_then(|r| Some((r, screen_clock::in_step(r, cfg.fps)?)));
            let period = step.map_or(Duration::from_secs(1) / cfg.fps.max(1), |(_, step)| step);
            due += period;
            let now = crate::clock::now();
            if now > due + period {
                // fell behind, e.g. the network held us up
                due = now;
            }
            let time = if let Some((refresh, _)) = step {
                due = self.clock.wait_in_step(due, refresh);
                due
            } else {
                self.clock.wait_until(due);
                crate::clock::now()
            };
            match self.source.update(&self.device)? {
                Change::Nothing => {}
                Change::Size => self.scaler.resize(self.source.size()),
                Change::Picture => {
                    self.scaler = new_scaler(&self.device, &self.source, cfg)?;
                }
            }
            if self.shared.waiting.load(Relaxed) >= ENCODED_QUEUE {
                self.shared.overrun();
                continue;
            }
            // SAFETY: plain values
            let Ok(sample) = (unsafe { self.frames.AllocateSample() }) else {
                // the encoder holds all frames
                self.shared.overrun();
                continue;
            };
            // Before waiting for the encoder, which may still work on the last
            // frame: one after the other is too slow for 60 frames per second
            // if frames go through system memory
            self.fill(&sample)?;
            // Sometimes one frame takes the encoder longer
            if self.mft.events.is_some() && !self.shared.asked_within(period / 2) {
                self.shared.overrun();
                continue;
            }
            // SAFETY: plain values
            unsafe {
                sample.SetSampleTime(mf_time(time))?;
                sample.SetSampleDuration(mf_time(period))?;
            }
            if self.shared.keyframe.swap(false, Relaxed) {
                self.mft.force_keyframe()?;
            }
            if self.mft.events.is_some() {
                self.shared.answer();
            }
            self.mft.input(&sample)?;
            if let Some(output) = &mut self.output {
                while output.pass_on(&self.shared)?.unwrap_or(false) {}
            }
        }
        Ok(())
    }

    /// Scale the newest picture into `sample`.
    fn fill(&mut self, sample: &IMFSample) -> Result<()> {
        // SAFETY: valid pointers; the copy stays within the buffers
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            let Some(memory) = &self.memory else {
                let dxgi: IMFDXGIBuffer = buffer.cast()?;
                let mut texture = std::ptr::null_mut();
                dxgi.GetResource(&ID3D11Texture2D::IID, &mut texture)?;
                let texture = ID3D11Texture2D::from_raw(texture);
                let slice = dxgi.GetSubresourceIndex()?;
                return self.scaler.blit(&self.device, &texture, slice);
            };
            self.scaler.blit(&self.device, &memory.frame, 0)?;
            let c = &self.device.context;
            c.CopyResource(&memory.staging, &memory.frame);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            c.Map(&memory.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let copied = copy_nv12(&buffer, &mapped, memory.size);
            c.Unmap(&memory.staging, 0);
            copied
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let Some(events) = self.events.take() else {
            return;
        };
        // Threads of the encoder may still work on frames; shutting it down
        // now would crash them (seen with NVIDIA). The event thread ends
        // when they are done.
        self.shared.stop.store(true, Relaxed);
        if self.mft.drain().is_ok() && join_within(&events, STOP_TIMEOUT / 2) {
            return;
        }
        // ends the event thread's wait for events
        // SAFETY: plain values
        unsafe {
            if let Ok(s) = self.mft.transform().cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
        }
        join_within(&events, STOP_TIMEOUT / 4);
    }
}

fn new_scaler(device: &Device, source: &Source, cfg: &VideoConfig) -> Result<Scaler> {
    Scaler::new(
        device,
        source.picture(),
        source.size(),
        (cfg.width, cfg.height),
        cfg.zoom,
        cfg.fps,
    )
}

/// Copy an NV12 frame of `size` from mapped graphics memory into `buffer`.
///
/// # Safety
/// `mapped` must be a mapped NV12 texture of `size`.
unsafe fn copy_nv12(
    buffer: &IMFMediaBuffer,
    mapped: &D3D11_MAPPED_SUBRESOURCE,
    size: (u32, u32),
) -> Result<()> {
    let (w, h) = (size.0 as usize, size.1 as usize);
    // SAFETY: both sides hold h * 3 / 2 rows of w bytes at their pitch
    unsafe {
        let copy = |to: *mut u8, pitch: isize| {
            for row in 0..h * 3 / 2 {
                let from = mapped
                    .pData
                    .cast::<u8>()
                    .add(row * mapped.RowPitch as usize);
                std::ptr::copy_nonoverlapping(from, to.offset(row as isize * pitch), w);
            }
        };
        if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
            let (mut to, mut pitch) = (std::ptr::null_mut(), 0);
            buffer2d.Lock2D(&mut to, &mut pitch)?;
            copy(to, pitch as isize);
            buffer2d.Unlock2D()?;
            buffer.SetCurrentLength(buffer2d.GetContiguousLength()?)?;
        } else {
            let mut to = std::ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            copy(to, w as isize);
            buffer.Unlock()?;
            buffer.SetCurrentLength((w * h * 3 / 2) as u32)?;
        }
    }
    Ok(())
}

/// Serve an asynchronous encoder until it is drained: count the frames it
/// asks for, pass on what it encoded.
fn handle_events(
    events: &IMFMediaEventGenerator,
    output: &mut Output,
    shared: &Shared,
) -> Result<()> {
    loop {
        // There is no such wait with a time limit. Shutting down the encoder
        // ends it, and `Video::next` notices if an encoder goes silent.
        // SAFETY: plain values
        let event = match unsafe { events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) } {
            Ok(e) => e,
            Err(_) if shared.stop.load(Relaxed) => return Ok(()),
            Err(e) => return Err(e).context("encoder failed"),
        };
        // SAFETY: plain value
        let kind = MF_EVENT_TYPE(unsafe { event.GetType()? } as i32);
        if kind == METransformNeedInput {
            shared.ask();
        } else if kind == METransformHaveOutput {
            // Once stopped, take the rest out all the same: the encoder
            // is to become idle (see `Session::drop`)
            if shared.stop.load(Relaxed) {
                output.outlet.next(|_, _, _| ())?;
            } else {
                output.pass_on(shared)?;
            }
        } else if kind == METransformDrainComplete {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::MutexGuard;

    use super::*;
    use crate::media::VideoStream;
    use crate::media::video::CodecChoice;

    /// One test at a time: graphics cards allow only a few encoding sessions.
    fn alone() -> MutexGuard<'static, ()> {
        static ENCODERS: Mutex<()> = Mutex::new(());
        ENCODERS.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn start(encoder: Encoder, codec: Codec) -> Option<VideoStream> {
        crate::media::init().unwrap();
        if encoder::find(encoder, codec).unwrap().is_none() {
            eprintln!("{encoder:?} {codec:?} not available, skipped");
            return None;
        }
        let codec = match codec {
            Codec::H264 => CodecChoice::H264,
            Codec::H265 => CodecChoice::H265,
        };
        let cfg = VideoConfig {
            source: VideoSource::Test,
            codec,
            encoder,
            keyframe_interval: 20,
            ..Default::default()
        };
        Some(VideoStream::start(&cfg).unwrap())
    }

    #[test]
    fn encoder_of_the_screens_adapter_first() {
        use {Codec::*, Encoder::*};
        let (nvidia, intel) = (Some(1), Some(2));
        let all = [
            (H265, Nvenc, nvidia),
            (H265, Qsv, intel),
            (H264, Nvenc, nvidia),
            (H264, Qsv, intel),
            (H264, Software, None),
        ];
        let order = |screen| {
            let mut found = all;
            prefer_adapter(&mut found, screen);
            found.map(|(_, e, _)| e)
        };
        assert_eq!(order(1), [Nvenc, Qsv, Nvenc, Qsv, Software]);
        assert_eq!(order(2), [Qsv, Nvenc, Qsv, Nvenc, Software]);
        assert_eq!(order(3), order(1), "screen on an adapter without encoder");
    }

    /// Each keyframe can be decoded on its own, frames come evenly, and our
    /// code works on preallocated buffers.
    fn check(encoder: Encoder, codec: Codec) {
        let _alone = alone();
        let Some(mut s) = start(encoder, codec) else {
            return;
        };
        let first = s.next(Duration::from_secs(2)).unwrap().unwrap();
        assert!(first.keyframe && first.codec_data.is_some());
        let (mut last, mut keyframes) = (first.time, 0);
        let mut frames = |n| {
            for _ in 0..n {
                let f = s.next(Duration::from_secs(2)).unwrap();
                let f = f.expect("frame within 2 s");
                assert!(f.time > last, "times increase");
                last = f.time;
                keyframes += u32::from(f.keyframe);
            }
        };
        frames(15);
        assert_eq!(crate::heap_count::heap_operations(|| frames(60)), 0);
        assert!(keyframes >= 3, "{keyframes} keyframes");
    }

    #[test]
    fn nvenc_h264() {
        check(Encoder::Nvenc, Codec::H264);
    }

    #[test]
    fn nvenc_h265() {
        check(Encoder::Nvenc, Codec::H265);
    }

    #[test]
    fn qsv_h264() {
        check(Encoder::Qsv, Codec::H264);
    }

    #[test]
    fn qsv_h265() {
        check(Encoder::Qsv, Codec::H265);
    }

    #[test]
    fn amf() {
        check(Encoder::Amf, Codec::H264);
        check(Encoder::Amf, Codec::H265);
    }

    #[test]
    fn software() {
        check(Encoder::Software, Codec::H264);
    }

    /// Encoders have threads of their own, which must be done before the
    /// encoder goes: else the process crashes now and then. Hence many
    /// rounds, each ending at another moment. Run it alone:
    /// `STOP_ENCODER=nvenc-h265 uxcast-….exe --ignored stopping`
    #[test]
    #[ignore = "takes a minute"]
    fn stopping_again_and_again() {
        let (attempt, cfg) = (attempt_from_env(), screen_cfg());
        let end = Instant::now() + Duration::from_secs(50);
        let (mut rounds, mut slowest) = (0, Duration::ZERO);
        while Instant::now() < end {
            let mut video = Video::start(&cfg, &attempt).unwrap();
            for _ in 0..5 + rounds % 7 {
                let unit = video.next(Duration::from_secs(2)).unwrap();
                assert!(unit.is_some(), "frame within 2 s");
            }
            std::thread::sleep(Duration::from_millis(rounds * 3 % 34));
            let start = Instant::now();
            drop(video);
            slowest = slowest.max(start.elapsed());
            rounds += 1;
            println!("round {rounds}, slowest stop {slowest:?}");
        }
        assert!(slowest < STOP_TIMEOUT / 2, "{slowest:?}");
    }

    /// Shows when frames are missing, e.g. while the screen is locked:
    /// `STOP_ENCODER=qsv-h265 GAPS_SECONDS=40 uxcast-….exe --ignored --nocapture gaps`
    #[test]
    #[ignore = "for measurements"]
    fn gaps() {
        let seconds = std::env::var("GAPS_SECONDS").map_or(10, |s| s.parse().unwrap());
        let mut video = Video::start(&screen_cfg(), &attempt_from_env()).unwrap();
        let start = crate::clock::now();
        let (mut last, mut frames, mut missing) = (start, 0, 0);
        let mut second = 0;
        while last < start + Duration::from_secs(seconds) {
            let unit = video.next(Duration::from_secs(5)).unwrap().unwrap();
            let done = crate::clock::now();
            let gap = unit.time.saturating_sub(last);
            if gap > Duration::from_millis(50) && frames > 0 {
                missing += 1;
            }
            (last, frames) = (unit.time, frames + 1);
            let now = (last.saturating_sub(start)).as_secs();
            if now > second {
                let latency = done.saturating_sub(unit.time);
                println!("{second:3} s: {frames} frames, {missing} gaps, latency {latency:?}");
                (second, frames, missing) = (now, 0, 0);
            }
        }
    }

    /// The encoder in `STOP_ENCODER`, e.g. `nvenc-h265`.
    fn attempt_from_env() -> Attempt {
        let name = std::env::var("STOP_ENCODER").unwrap_or("nvenc-h265".into());
        let (encoder, codec) = name.split_once('-').expect("ENCODER-CODEC");
        Attempt {
            encoder: <Encoder as clap::ValueEnum>::from_str(encoder, true).unwrap(),
            codec: if codec == "h264" {
                Codec::H264
            } else {
                Codec::H265
            },
            target: Target::Monitor(None),
            warning: String::new(),
        }
    }

    fn screen_cfg() -> VideoConfig {
        VideoConfig {
            source: VideoSource::Screen,
            ..Default::default()
        }
    }

    /// While the network stalls, only raw frames are dropped; ending the
    /// stream then does not hang.
    #[test]
    fn stall() {
        let _alone = alone();
        let Some(mut s) = start(Encoder::Software, Codec::H264) else {
            return;
        };
        for _ in 0..2 {
            std::thread::sleep(Duration::from_secs(1));
            for _ in 0..30 {
                let f = s.next(Duration::from_secs(2)).unwrap();
                assert!(f.is_some(), "frame within 2 s");
            }
        }
        std::thread::sleep(Duration::from_secs(1));
        let start = Instant::now();
        drop(s);
        assert!(start.elapsed() < STOP_TIMEOUT, "{:?}", start.elapsed());
    }
}
