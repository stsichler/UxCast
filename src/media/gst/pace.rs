//! Element `uxcastpace`: hands on frames in time with the screen.
//!
//! Wayland desktops send a frame for each change, in step with the screen.
//! GStreamer's `videorate` and `imagefreeze` follow the clock instead, so some
//! frames came twice and others were lost. This element waits for the frames;
//! time only counts if none comes:
//!
//! - It picks frames for the wanted rate, every n-th one if that fits (see
//!   [`Pick`]). The last change is never lost: if nothing follows, a frame
//!   that came too early is handed on later. The source may have any frame
//!   rate; it and the pixel aspect ratio (1/1) are set here.
//! - With `repeat=true` it hands on each frame at once, and repeats the last
//!   one while no others come.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;

/// Make the element known to GStreamer.
pub fn register() -> Result<(), glib::BoolError> {
    gst::Element::register(None, "uxcastpace", gst::Rank::NONE, Pace::static_type())
}

/// Whether a screen with `hz` refreshes per second shows a whole number of them
/// for each of `fps` frames, give or take 2 %.
#[cfg(target_os = "linux")]
pub fn fits(hz: f64, fps: u32) -> bool {
    let fps = f64::from(fps);
    let refreshes = (hz / fps).round().max(1.0);
    (hz / refreshes - fps).abs() <= fps / 50.0
}

/// Picks frames for a wanted rate. Times are in nanoseconds.
///
/// Is the rate at which frames come a multiple of the wanted one, give or take
/// 2 %, each n-th frame is picked: 29.975 per second at 59.95 Hz. Otherwise, or
/// if frames come irregularly (G-Sync, FreeSync), the wanted rate is kept
/// independently of the screen, with the closest frame each time. (A receiver
/// with a screen of 60 Hz would show 28.8 per second, a fifth of 144 Hz, less
/// evenly.)
struct Pick {
    /// Wanted time from frame to frame.
    interval: i64,
    /// Arrival of the last frame.
    last: Option<i64>,
    /// Times between the last arrivals, a ring.
    gaps: [i64; Self::HISTORY],
    /// Number of `gaps` so far.
    count: usize,
    /// When the next picked frame should come.
    due: Option<i64>,
}

impl Pick {
    const HISTORY: usize = 64;
    /// Regular frames are off by less than this part of their period on average.
    const REGULAR: i64 = 10;

    fn new(interval: i64) -> Self {
        Self {
            interval,
            last: None,
            gaps: [0; Self::HISTORY],
            count: 0,
            due: None,
        }
    }

    /// Time between frames while the picture moves, at most `interval`, and
    /// whether they come regularly. Some may be missing.
    fn rhythm(&self) -> (i64, bool) {
        let mut sorted = self.gaps;
        let sorted = &mut sorted[..self.count.min(Self::HISTORY)];
        if sorted.is_empty() {
            return (self.interval, false);
        }
        let total: i64 = sorted.iter().sum();
        let middle = sorted.len() / 2;
        let median = (*sorted.select_nth_unstable(middle).1).max(1);
        let periods = |gap: i64| (gap + median / 2) / median;
        let all: i64 = sorted.iter().map(|&g| periods(g)).sum();
        let off: i64 = (sorted.iter())
            .map(|&g| (g - periods(g) * median).abs())
            .sum();
        let regular = off * Self::REGULAR < median * sorted.len() as i64;
        ((total / all.max(1)).clamp(1, self.interval), regular)
    }

    /// Whether to pick the frame that comes at `time`.
    fn arrive(&mut self, time: i64) -> bool {
        if let Some(last) = self.last.replace(time) {
            let gap = time - last;
            // After a longer one, the picture has stood still
            if (0..self.interval * 2).contains(&gap) {
                self.gaps[self.count % Self::HISTORY] = gap;
                self.count += 1;
            }
        }
        let early = self.rhythm().0 / 2;
        let pick = self.due.is_none_or(|due| time >= due - early);
        if pick {
            self.picked(time);
        }
        pick
    }

    /// The frame that came at `time` is handed on.
    fn picked(&mut self, time: i64) {
        let (period, regular) = self.rhythm();
        let step = (self.interval + period / 2) / period * period;
        let in_step = regular && (step - self.interval).abs() * 50 <= self.interval;
        self.due = Some(match self.due {
            // Keep the beat, but follow the screen if it drifts away
            Some(due) if in_step && (time - due).abs() < period * 3 / 2 => {
                due + step + (time - due).clamp(-period / 2, period / 2) / 8
            }
            _ if in_step => time + step,
            Some(due) if time < due + self.interval => due + self.interval,
            _ => time + self.interval,
        });
    }

    /// When it is too late for a better frame than the last one.
    fn limit(&self) -> i64 {
        self.due.map_or(0, |due| due + self.rhythm().0)
    }
}

struct State {
    /// `None`: repeat frames.
    pick: Option<Pick>,
    interval: i64,
    /// A frame that came too early, or the one to repeat.
    held: Option<gst::Buffer>,
    /// Running time at which to hand on `held`.
    wake: Option<i64>,
    /// Timestamp of the last frame handed on.
    last: i64,
    /// A frame came with a time far off (reported once).
    implausible: bool,
    stop: bool,
}

/// Frames older than this on arrival (ns) have a time from another clock.
const MAX_AGE: i64 = 500_000_000;
/// Nor can they come from the future, give or take this (ns).
const MAX_AHEAD: i64 = 1_000_000;

mod imp {
    use super::*;
    use std::sync::LazyLock;

    pub struct Pace {
        sink: gst::Pad,
        src: gst::Pad,
        settings: Mutex<Settings>,
        /// Locked while a frame is handed on, so that they keep their order.
        state: Mutex<State>,
        changed: Condvar,
        thread: Mutex<Option<JoinHandle<()>>>,
    }

    #[derive(Clone, Copy)]
    struct Settings {
        /// Wanted frames per second.
        fps: u32,
        repeat: bool,
        /// Ask the source for hardly more frames than that. GNOME then sends
        /// each n-th one if that fits; asked for all, it leaves out many.
        limit: bool,
    }

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    impl Pace {
        /// Running time of the pipeline.
        fn now(&self) -> Option<i64> {
            Some(self.obj().current_running_time()?.nseconds() as i64)
        }

        fn chain(&self, mut buffer: gst::Buffer) -> Result<gst::FlowSuccess, gst::FlowError> {
            let mut s = lock(&self.state);
            let now = self.now().unwrap_or(s.last);
            let mut time = buffer.pts().map_or(now, |t| t.nseconds() as i64);
            // The compositor's time; its arrival if that is not plausible
            // (another clock)
            if s.pick.is_some() && !(now - MAX_AGE..=now + MAX_AHEAD).contains(&time) {
                if !s.implausible {
                    s.implausible = true;
                    let ms = (now - time) / 1_000_000;
                    eprintln!("warning: frame time {ms} ms off, using the arrival instead");
                }
                time = now;
                buffer
                    .make_mut()
                    .set_pts(gst::ClockTime::from_nseconds(now as u64));
            }
            if let Some(pick) = &mut s.pick {
                if pick.arrive(time) {
                    (s.held, s.wake) = (None, None);
                    return self.src.push(buffer);
                }
                let wake = pick.limit();
                s.held = Some(buffer);
                self.wake_at(&mut s, wake);
                return Ok(gst::FlowSuccess::Ok);
            }
            // Never back in time: the last one may have been repeated while
            // this one was on its way
            if time <= s.last && s.held.is_some() {
                s.last += 1_000_000;
                let pts = gst::ClockTime::from_nseconds(s.last as u64);
                buffer.make_mut().set_pts(pts);
            } else {
                s.last = time;
            }
            s.held = Some(buffer.clone());
            let wake = now + s.interval * 2;
            let result = self.src.push(buffer);
            let wake = self.not_before_now(wake, s.interval);
            self.wake_at(&mut s, wake);
            result
        }

        /// `wake`, or later if handing on a frame took longer than that.
        fn not_before_now(&self, wake: i64, interval: i64) -> i64 {
            match self.now() {
                Some(now) if now >= wake => now + interval,
                _ => wake,
            }
        }

        fn wake_at(&self, s: &mut State, time: i64) {
            // A thread that waits for an earlier time looks again by itself
            if s.wake.replace(time).is_none_or(|before| before > time) {
                self.changed.notify_one();
            }
        }

        /// Hand on the held frame: no other came in time.
        fn no_frame(&self, s: &mut State, wake: i64) {
            s.wake = None;
            if let Some(pick) = &mut s.pick {
                if let Some(buffer) = s.held.take() {
                    pick.picked(buffer.pts().map_or(wake, |t| t.nseconds() as i64));
                    let _ = self.src.push(buffer);
                }
            } else if let Some(held) = &s.held {
                let mut buffer = held.copy();
                // Keep up with the clock if the stream was stuck
                s.last = (s.last + s.interval).max(wake - 2 * s.interval);
                let pts = gst::ClockTime::from_nseconds(s.last as u64);
                buffer.make_mut().set_pts(pts);
                // An error ends the stream, and whoever has it reports it
                if self.src.push(buffer).is_ok() {
                    s.wake = Some(self.not_before_now(wake + s.interval, s.interval));
                }
            }
        }

        /// Wait for the time to hand on held frames.
        fn run(&self) {
            let mut s = lock(&self.state);
            while !s.stop {
                let left = match (s.wake, self.now()) {
                    (None, _) => {
                        let woken = self.changed.wait(s);
                        s = woken.unwrap_or_else(PoisonError::into_inner);
                        continue;
                    }
                    (Some(wake), Some(now)) => wake - now,
                    (Some(_), None) => s.interval,
                };
                if left > 0 {
                    let left = Duration::from_nanos(left as u64);
                    let woken = self.changed.wait_timeout(s, left);
                    s = woken.unwrap_or_else(PoisonError::into_inner).0;
                } else if let Some(wake) = s.wake {
                    self.no_frame(&mut s, wake);
                }
            }
        }

        fn sink_event(&self, pad: &gst::Pad, event: gst::Event) -> bool {
            use gst::EventView::{Caps, Eos, FlushStop, Segment};
            let _order = event.is_serialized().then(|| {
                let mut s = lock(&self.state);
                match event.view() {
                    // Not across a change of format or time
                    Caps(_) | Segment(_) | FlushStop(_) => (s.held, s.wake) = (None, None),
                    Eos(_) => {
                        if s.pick.is_some() {
                            self.no_frame(&mut s, 0);
                        }
                        (s.held, s.wake) = (None, None);
                    }
                    _ => {}
                }
                s
            });
            if !self.repeats()
                && let Caps(caps) = event.view()
            {
                let caps = self.paced_caps(caps.caps_owned());
                return self.src.push_event(gst::event::Caps::new(&caps));
            }
            gst::Pad::event_default(pad, Some(&*self.obj()), event)
        }

        /// What the source may send for `caps`: any frame rate and pixel aspect
        /// ratio.
        fn open_caps(mut caps: gst::Caps) -> gst::Caps {
            for s in caps.make_mut().iter_mut() {
                s.remove_fields(["framerate", "pixel-aspect-ratio"]);
            }
            caps
        }

        /// What comes out for `caps` of the source.
        fn paced_caps(&self, mut caps: gst::Caps) -> gst::Caps {
            let fps = lock(&self.settings).fps as i32;
            for s in caps.make_mut().iter_mut() {
                s.set("framerate", gst::Fraction::new(fps, 1));
                s.set("pixel-aspect-ratio", gst::Fraction::new(1, 1));
            }
            caps
        }

        fn repeats(&self) -> bool {
            lock(&self.settings).repeat
        }

        fn answer_caps(q: &mut gst::query::Caps, caps: &gst::Caps) -> bool {
            match q.filter_owned() {
                Some(f) => {
                    q.set_result(&f.intersect_with_mode(caps, gst::CapsIntersectMode::First))
                }
                None => q.set_result(caps),
            }
            true
        }

        fn sink_query(&self, pad: &gst::Pad, query: &mut gst::QueryRef) -> bool {
            if !self.repeats() {
                match query.view_mut() {
                    gst::QueryViewMut::Caps(q) => {
                        let mut caps = Self::open_caps(self.src.peer_query_caps(None));
                        let Settings { fps, limit, .. } = *lock(&self.settings);
                        if limit {
                            // If the source refuses: any number
                            let any = caps.clone();
                            for s in caps.make_mut().iter_mut() {
                                let most = gst::Fraction::new(fps as i32 * 21, 20);
                                s.set("max-framerate", most);
                            }
                            caps.make_mut().append(any);
                        }
                        return Self::answer_caps(q, &caps);
                    }
                    gst::QueryViewMut::AcceptCaps(q) => {
                        let caps = self.paced_caps(q.caps_owned());
                        q.set_result(self.src.peer_query_accept_caps(&caps));
                        return true;
                    }
                    _ => {}
                }
            }
            gst::Pad::query_default(pad, Some(&*self.obj()), query)
        }

        fn src_query(&self, pad: &gst::Pad, query: &mut gst::QueryRef) -> bool {
            // `pipewiresrc` does not say that it is live; VA-API encoders would
            // then keep some frames back
            if let gst::QueryViewMut::Latency(q) = query.view_mut() {
                q.set(true, gst::ClockTime::ZERO, gst::ClockTime::NONE);
                return true;
            }
            if !self.repeats()
                && let gst::QueryViewMut::Caps(q) = query.view_mut()
            {
                let caps = self.paced_caps(self.sink.peer_query_caps(None));
                return Self::answer_caps(q, &caps);
            }
            gst::Pad::query_default(pad, Some(&*self.obj()), query)
        }

        fn start(&self) -> Result<(), gst::StateChangeError> {
            let Settings { fps, repeat, .. } = *lock(&self.settings);
            let interval = 1_000_000_000 / i64::from(fps.max(1));
            *lock(&self.state) = State::new(interval, repeat);
            if !repeat {
                // The source may ask what comes next for buffers
                self.sink.set_pad_flags(gst::PadFlags::PROXY_ALLOCATION);
            }
            let element = self.obj().clone();
            let thread = std::thread::Builder::new()
                .name("pace".into())
                .spawn(move || element.imp().run());
            *lock(&self.thread) = Some(thread.map_err(|_| gst::StateChangeError)?);
            Ok(())
        }

        fn stop(&self) {
            let mut s = lock(&self.state);
            (s.held, s.wake, s.stop) = (None, None, true);
            drop(s);
            self.changed.notify_one();
            if let Some(thread) = lock(&self.thread).take() {
                let _ = thread.join();
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Pace {
        const NAME: &'static str = "UxCastPace";
        type Type = super::Pace;
        type ParentType = gst::Element;

        fn with_class(class: &Self::Class) -> Self {
            let template = |name| class.pad_template(name).expect("declared below");
            let sink = gst::Pad::builder_from_template(&template("sink"))
                .chain_function(|_, parent, buffer| {
                    Self::catch_panic_pad_function(
                        parent,
                        || Err(gst::FlowError::Error),
                        |this| this.chain(buffer),
                    )
                })
                .event_function(|pad, parent, event| {
                    Self::catch_panic_pad_function(
                        parent,
                        || false,
                        |this| this.sink_event(pad, event),
                    )
                })
                .query_function(|pad, parent, query| {
                    Self::catch_panic_pad_function(
                        parent,
                        || false,
                        |this| this.sink_query(pad, query),
                    )
                })
                .flags(gst::PadFlags::PROXY_CAPS)
                .build();
            let src = gst::Pad::builder_from_template(&template("src"))
                .query_function(|pad, parent, query| {
                    Self::catch_panic_pad_function(
                        parent,
                        || false,
                        |this| this.src_query(pad, query),
                    )
                })
                .flags(gst::PadFlags::PROXY_CAPS)
                .build();
            Self {
                sink,
                src,
                settings: Mutex::new(Settings {
                    fps: 30,
                    repeat: false,
                    limit: false,
                }),
                state: Mutex::new(State::new(1, false)),
                changed: Condvar::new(),
                thread: Mutex::new(None),
            }
        }
    }

    impl ObjectImpl for Pace {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: LazyLock<[glib::ParamSpec; 3]> = LazyLock::new(|| {
                [
                    glib::ParamSpecUInt::builder("fps")
                        .minimum(1)
                        .default_value(30)
                        .build(),
                    glib::ParamSpecBoolean::builder("repeat").build(),
                    glib::ParamSpecBoolean::builder("limit").build(),
                ]
            });
            &*PROPERTIES
        }

        fn set_property(&self, _id: usize, value: &glib::Value, spec: &glib::ParamSpec) {
            let mut settings = lock(&self.settings);
            match spec.name() {
                "fps" => settings.fps = value.get().expect("checked by GLib"),
                "repeat" => settings.repeat = value.get().expect("checked by GLib"),
                _ => settings.limit = value.get().expect("checked by GLib"),
            }
        }

        fn property(&self, _id: usize, spec: &glib::ParamSpec) -> glib::Value {
            let settings = lock(&self.settings);
            match spec.name() {
                "fps" => settings.fps.to_value(),
                "repeat" => settings.repeat.to_value(),
                _ => settings.limit.to_value(),
            }
        }

        fn constructed(&self) {
            self.parent_constructed();
            let element = self.obj();
            element.add_pad(&self.sink).expect("new pad");
            element.add_pad(&self.src).expect("new pad");
        }
    }

    impl GstObjectImpl for Pace {}

    impl ElementImpl for Pace {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                gst::subclass::ElementMetadata::new(
                    "Frame pacer",
                    "Filter/Video",
                    "Hands on frames in time with the screen",
                    "UxCast",
                )
            });
            Some(&*METADATA)
        }

        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: LazyLock<[gst::PadTemplate; 2]> = LazyLock::new(|| {
                [
                    ("sink", gst::PadDirection::Sink),
                    ("src", gst::PadDirection::Src),
                ]
                .map(|(name, direction)| {
                    let caps = gst::Caps::new_any();
                    gst::PadTemplate::new(name, direction, gst::PadPresence::Always, &caps)
                        .expect("valid template")
                })
            });
            &*TEMPLATES
        }

        fn change_state(
            &self,
            transition: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            if transition == gst::StateChange::ReadyToPaused {
                self.start()?;
            }
            let result = self.parent_change_state(transition);
            // By now nothing is handed on any more
            if transition == gst::StateChange::PausedToReady {
                self.stop();
            }
            result
        }
    }
}

impl State {
    fn new(interval: i64, repeat: bool) -> Self {
        Self {
            pick: (!repeat).then(|| Pick::new(interval)),
            interval,
            held: None,
            wake: None,
            last: 0,
            implausible: false,
            stop: false,
        }
    }
}

glib::wrapper! {
    pub struct Pace(ObjectSubclass<imp::Pace>) @extends gst::Element, gst::Object;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::gst::Pipeline;
    use std::collections::BTreeMap;

    const SECOND: f64 = 1e9;

    /// 0 to 1, different for each `n`.
    fn random(n: i64) -> f64 {
        (n * 7919 % 1000) as f64 / 1e3
    }

    /// Up to 1 ms late.
    fn usual(n: i64) -> Option<f64> {
        Some(random(n))
    }

    /// How often which number of refreshes lies between two picked frames, in
    /// 20 s after the first. Frame `n` comes `late(n)` ms late or not at all.
    fn steps(hz: f64, fps: i64, late: impl Fn(i64) -> Option<f64>) -> BTreeMap<i64, u32> {
        let mut pick = Pick::new(1_000_000_000 / fps);
        let mut picked = Vec::new();
        let mut held = None;
        for n in 0..(hz * 21.0) as i64 {
            let Some(late) = late(n) else { continue };
            let time = ((n as f64 / hz + late / 1e3) * SECOND) as i64;
            // as the element does it when its time has come
            if let Some((n, t)) = held.take_if(|_| pick.limit() <= time) {
                pick.picked(t);
                picked.push(n);
            }
            if pick.arrive(time) {
                held = None;
                picked.push(n);
            } else {
                held = Some((n, time));
            }
        }
        picked.retain(|&n| n as f64 > hz);
        let mut steps = BTreeMap::new();
        for pair in picked.windows(2) {
            *steps.entry(pair[1] - pair[0]).or_default() += 1;
        }
        steps
    }

    #[test]
    fn every_nth_frame_if_it_fits() {
        for (hz, fps, n) in [
            (59.95, 30, 2),
            (59.95, 60, 1),
            (120.0, 30, 4),
            (119.88, 60, 2),
            (240.0, 30, 8),
            (30.0, 30, 1),
            (24.0, 30, 1),
        ] {
            let steps = steps(hz, fps, usual);
            assert!(steps.keys().eq([&n]), "{hz} Hz, {fps} fps: {steps:?}");
        }
    }

    #[test]
    fn otherwise_the_closest_frames_at_the_wanted_rate() {
        for (hz, fps, between) in [
            (144.0, 30, 4..=5),
            (165.0, 30, 5..=6),
            (75.0, 30, 2..=3),
            (50.0, 30, 1..=2),
        ] {
            let steps = steps(hz, fps, usual);
            assert!(
                steps.keys().all(|n| between.contains(n)),
                "{hz} Hz: {steps:?}"
            );
            let frames = steps.values().sum::<u32>() as i64;
            assert!((frames - fps * 20).abs() <= 2, "{hz} Hz: {frames} frames");
        }
    }

    /// With G-Sync, the mean rate may fit by chance: 80 to 160 Hz, 120 on
    /// average. 30 per second all the same, not a fixed number of frames.
    #[test]
    fn irregular_frames_at_the_wanted_rate() {
        let mut pick = Pick::new(1_000_000_000 / 30);
        let (mut time, mut picked) = (0, 0);
        for n in 0..1200 {
            time += 6_250_000 + n * 7919 % 1000 * 4167;
            picked += i64::from(pick.arrive(time));
            assert!(n < 64 || !pick.rhythm().1, "regular at frame {n}");
        }
        assert!((picked - time * 30 / 1_000_000_000).abs() <= 2, "{picked}");
    }

    /// Some programs miss a refresh now and then.
    #[test]
    fn missing_frames_do_not_matter_for_long() {
        let steps = steps(120.0, 30, |n| usual(n).filter(|_| n % 100 != 7));
        let usual = steps[&4];
        let others = steps.values().sum::<u32>() - usual;
        assert!(others <= 2 * 24 && usual > 500, "{steps:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn screens_that_fit() {
        for (hz, fps) in [(59.95, 30), (60.0, 60), (120.0, 30), (119.88, 60)] {
            assert!(fits(hz, fps), "{hz} Hz, {fps} fps");
        }
        for (hz, fps) in [
            (144.0, 30),
            (165.0, 30),
            (75.0, 30),
            (50.0, 30),
            (120.0, 50),
        ] {
            assert!(!fits(hz, fps), "{hz} Hz, {fps} fps");
        }
    }

    /// Like a Wayland screen: variable frame rate, odd pixel aspect ratio.
    #[test]
    fn any_source_gives_the_wanted_format() {
        crate::media::init().unwrap();
        let p = Pipeline::start(
            "videotestsrc is-live=true \
             ! video/x-raw,width=64,height=64,framerate=0/1,pixel-aspect-ratio=1/2147483647 \
             ! uxcastpace fps=30 ! video/x-raw,framerate=30/1,pixel-aspect-ratio=1/1 \
             ! appsink name=sink sync=false",
        )
        .unwrap();
        let sample = p.pull(Duration::from_secs(2)).unwrap().expect("a frame");
        let format = sample.caps().unwrap().structure(0).unwrap();
        assert_eq!(format.get("framerate"), Ok(gst::Fraction::new(30, 1)));
    }

    /// GNOME leaves out many frames if asked for all of them.
    #[test]
    fn missing_frames_do_not_change_the_rate() {
        let steps = steps(120.0, 30, |n| usual(n).filter(|_| random(n * 31 + 5) > 0.4));
        let frames = steps.values().sum::<u32>();
        assert!((597..=603).contains(&frames), "{frames}: {steps:?}");
        assert!(steps.keys().all(|n| (2..=6).contains(n)), "{steps:?}");
    }

    /// Two changes 5 ms apart, then none: both arrive, the second one when the
    /// next frame is due.
    #[test]
    fn the_last_change_is_not_lost() {
        crate::media::init().unwrap();
        let p = Pipeline::start(
            "appsrc name=src is-live=true format=time caps=video/x-raw \
             ! uxcastpace fps=30 ! appsink name=sink sync=false",
        )
        .unwrap();
        let src = p.pipeline.by_name("src").unwrap();
        let src = src.downcast::<gstreamer_app::AppSrc>().unwrap();
        // Not from the future: such times count as another clock's
        let now = p.pipeline.current_running_time().unwrap_or_default();
        let times = [now.saturating_sub(gst::ClockTime::from_mseconds(5)), now];
        for time in times {
            let mut buffer = gst::Buffer::with_size(1).unwrap();
            buffer.make_mut().set_pts(time);
            src.push_buffer(buffer).unwrap();
        }
        for time in times {
            let sample = p.pull(Duration::from_secs(2)).unwrap().expect("a frame");
            assert_eq!(sample.buffer().unwrap().pts(), Some(time));
        }
        assert!(p.pull(Duration::from_millis(100)).unwrap().is_none());
    }
}
