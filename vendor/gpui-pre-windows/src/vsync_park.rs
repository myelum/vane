use std::{
    ops::ControlFlow,
    sync::{
        LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex};

#[derive(Clone, Copy)]
pub(crate) struct WindowShow {
    pub(crate) visible: bool,
    pub(crate) minimized: bool,
}

pub(crate) fn vsync_wanted(mut windows: impl Iterator<Item = WindowShow>) -> bool {
    windows.any(|window| window.visible && !window.minimized)
}

const IDLE_TIMEOUT: Duration = Duration::from_millis(500);
pub(crate) const PARK_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VSyncNeed {
    /// A visible, non-minimized window has recent activity or presents.
    Run,
    /// A visible window is idle past `IDLE_TIMEOUT`; park up to `PARK_TIMEOUT`.
    ParkVisibleIdle,
    /// Every window is hidden or minimized; park indefinitely until signaled or stopped.
    ParkHidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameStart {
    Running,
    Signaled,
    TimedOut,
}

impl FrameStart {
    pub(crate) fn after_park(self) -> bool {
        self != FrameStart::Running
    }
}

#[derive(Clone, Copy)]
struct IdleGate {
    last_present: Instant,
    last_activity: Instant,
}

impl IdleGate {
    fn new(now: Instant) -> Self {
        Self {
            last_present: now,
            last_activity: now,
        }
    }

    fn is_idle(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_present) >= IDLE_TIMEOUT
            && now.saturating_duration_since(self.last_activity) >= IDLE_TIMEOUT
    }
}

fn classify_need(has_visible_window: bool, gate: &IdleGate, now: Instant) -> VSyncNeed {
    if !has_visible_window {
        VSyncNeed::ParkHidden
    } else if gate.is_idle(now) {
        VSyncNeed::ParkVisibleIdle
    } else {
        VSyncNeed::Run
    }
}

struct WakeState {
    pending: bool,
    gate: IdleGate,
}

pub(crate) static VSYNC_WAKE: LazyLock<VSyncWake> = LazyLock::new(VSyncWake::new);

pub(crate) struct VSyncWake {
    state: Mutex<WakeState>,
    condvar: Condvar,
    #[cfg(test)]
    parked: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl VSyncWake {
    fn new() -> Self {
        Self {
            state: Mutex::new(WakeState {
                pending: false,
                gate: IdleGate::new(Instant::now()),
            }),
            condvar: Condvar::new(),
            #[cfg(test)]
            parked: Mutex::new(None),
        }
    }

    pub(crate) fn signal(&self) {
        let mut state = self.state.lock();
        let now = Instant::now();
        state.gate.last_activity = now;
        state.pending = true;
        self.condvar.notify_all();
    }

    pub(crate) fn presented(&self) {
        let mut state = self.state.lock();
        let now = Instant::now();
        state.gate.last_present = now;
        state.pending = true;
        self.condvar.notify_all();
    }

    pub(crate) fn activity(&self) -> VSyncActivity<'_> {
        self.signal();
        VSyncActivity(self)
    }

    pub(crate) fn window_message(&self, polled_paint: bool) -> Option<VSyncActivity<'_>> {
        if polled_paint {
            None
        } else {
            Some(self.activity())
        }
    }

    fn consume_signal(&self) {
        self.state.lock().pending = false;
    }

    pub(crate) fn need(&self, has_visible_window: bool, now: Instant) -> VSyncNeed {
        classify_need(has_visible_window, &self.state.lock().gate, now)
    }

    fn park(&self, stop: &AtomicBool, timeout: Option<Duration>) -> FrameStart {
        let deadline = timeout.map(|dur| Instant::now() + dur);
        let mut state = self.state.lock();
        while !state.pending && !stop.load(Ordering::Acquire) {
            #[cfg(test)]
            if let Some(parked) = self.parked.lock().as_ref() {
                parked.send(()).unwrap();
            }
            if let Some(deadline) = deadline {
                let waited = self.condvar.wait_until(&mut state, deadline);
                if waited.timed_out() && !state.pending && !stop.load(Ordering::Acquire) {
                    return FrameStart::TimedOut;
                }
            } else {
                self.condvar.wait(&mut state);
            }
        }
        state.pending = false;
        FrameStart::Signaled
    }
}

pub(crate) struct VSyncActivity<'a>(&'a VSyncWake);

impl Drop for VSyncActivity<'_> {
    fn drop(&mut self) {
        self.0.signal();
    }
}

pub(crate) fn run_vsync_loop(
    wake: &VSyncWake,
    stop: &AtomicBool,
    visible_park_timeout: Duration,
    mut need: impl FnMut() -> VSyncNeed,
    mut frame: impl FnMut(FrameStart) -> ControlFlow<()>,
) {
    loop {
        wake.consume_signal();
        let start = match need() {
            VSyncNeed::Run => FrameStart::Running,
            VSyncNeed::ParkVisibleIdle => {
                let start = wake.park(stop, Some(visible_park_timeout));
                match start {
                    FrameStart::Signaled => log::debug!("VSync thread woke on a signal"),
                    _ => log::trace!("VSync thread woke after the visible-idle park timeout"),
                }
                start
            }
            VSyncNeed::ParkHidden => {
                let start = wake.park(stop, None);
                log::debug!("VSync thread woke from hidden park");
                start
            }
        };
        if stop.load(Ordering::Acquire) || frame(start).is_break() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        rc::Rc,
        sync::{Arc, mpsc},
    };

    const BOUND: Duration = Duration::from_secs(2);
    const NEVER: Duration = Duration::from_secs(3600);

    fn show(visible: bool, minimized: bool) -> WindowShow {
        WindowShow { visible, minimized }
    }

    #[test]
    fn vsync_is_not_wanted_while_every_window_is_hidden() {
        assert!(!vsync_wanted(std::iter::empty()));
        assert!(!vsync_wanted(
            [show(false, false), show(false, true)].into_iter()
        ));
    }

    #[test]
    fn vsync_is_wanted_while_one_window_is_visible_and_not_minimized() {
        assert!(vsync_wanted(
            [show(false, false), show(true, false)].into_iter()
        ));
    }

    #[test]
    fn vsync_is_not_wanted_for_a_visible_minimized_window() {
        assert!(!vsync_wanted([show(true, true)].into_iter()));
    }

    #[test]
    fn fresh_present_runs() {
        let start = Instant::now();
        let gate = IdleGate {
            last_present: start + Duration::from_millis(550),
            ..IdleGate::new(start)
        };
        assert_eq!(
            classify_need(true, &gate, start + Duration::from_millis(600)),
            VSyncNeed::Run
        );
    }

    #[test]
    fn idle_after_600ms_parks_visible_idle() {
        let start = Instant::now();
        assert_eq!(
            classify_need(true, &IdleGate::new(start), start + Duration::from_millis(600)),
            VSyncNeed::ParkVisibleIdle
        );
    }

    #[test]
    fn both_deadlines_must_expire() {
        let start = Instant::now();
        let mut gate = IdleGate::new(start);
        assert!(!gate.is_idle(start + IDLE_TIMEOUT - Duration::from_nanos(1)));
        assert!(gate.is_idle(start + IDLE_TIMEOUT));
        gate.last_activity = start + IDLE_TIMEOUT;
        assert!(!gate.is_idle(start + IDLE_TIMEOUT));
        assert!(!gate.is_idle(start));
    }

    #[test]
    fn animations_run_hidden_windows_park_hidden() {
        let start = Instant::now();
        let mut gate = IdleGate::new(start);
        for tick in 1..100 {
            gate.last_present = start + Duration::from_millis(tick * 16);
            assert_eq!(classify_need(true, &gate, gate.last_present), VSyncNeed::Run);
            assert_eq!(
                classify_need(false, &gate, gate.last_present),
                VSyncNeed::ParkHidden
            );
        }
    }

    #[test]
    fn a_signal_before_parking_is_not_lost() {
        let wake = Arc::new(VSyncWake::new());
        wake.signal();
        let (done_tx, done_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let start = wake.park(&AtomicBool::new(false), None);
            done_tx.send(start).unwrap();
        });
        assert_eq!(
            done_rx.recv_timeout(BOUND).expect("the signal was lost"),
            FrameStart::Signaled
        );
        thread.join().unwrap();
    }

    #[test]
    fn visible_idle_park_without_a_signal_times_out() {
        let wake = VSyncWake::new();
        let began = Instant::now();
        assert_eq!(
            wake.park(&AtomicBool::new(false), Some(Duration::from_millis(30))),
            FrameStart::TimedOut
        );
        let waited = began.elapsed();
        assert!(waited >= Duration::from_millis(30), "{waited:?}");
        assert!(waited < BOUND, "{waited:?}");
    }

    struct TestLoop {
        wake: Arc<VSyncWake>,
        stop: Arc<AtomicBool>,
        windows: Arc<Mutex<Vec<WindowShow>>>,
        parked: mpsc::Receiver<()>,
        frames: mpsc::Receiver<FrameStart>,
        resume: mpsc::Sender<()>,
        done: mpsc::Receiver<()>,
        now: Instant,
        thread: std::thread::JoinHandle<()>,
    }

    impl TestLoop {
        fn new() -> Self {
            Self::with_park_timeout(NEVER)
        }

        fn with_park_timeout(park_timeout: Duration) -> Self {
            let wake = Arc::new(VSyncWake::new());
            let stop = Arc::new(AtomicBool::new(false));
            let windows = Arc::new(Mutex::new(Vec::<WindowShow>::new()));
            let (parked_tx, parked_rx) = mpsc::channel();
            *wake.parked.lock() = Some(parked_tx);
            let (frame_tx, frame_rx) = mpsc::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let now = Instant::now();
            let thread = std::thread::spawn({
                let (wake, stop, windows) = (wake.clone(), stop.clone(), windows.clone());
                move || {
                    run_vsync_loop(
                        &wake,
                        &stop,
                        park_timeout,
                        || wake.need(vsync_wanted(windows.lock().iter().copied()), now),
                        |start| {
                            frame_tx.send(start).unwrap();
                            resume_rx.recv_timeout(BOUND).expect("frame did not finish");
                            ControlFlow::Continue(())
                        },
                    );
                    done_tx.send(()).unwrap();
                }
            });
            Self {
                wake,
                stop,
                windows,
                parked: parked_rx,
                frames: frame_rx,
                resume: resume_tx,
                done: done_rx,
                now,
                thread,
            }
        }

        fn wait_for_park(&self) {
            self.parked.recv_timeout(BOUND).expect("loop did not park");
            drop(
                self.wake
                    .state
                    .try_lock_for(BOUND)
                    .expect("loop did not release the park mutex"),
            );
            assert_eq!(self.frames.try_recv(), Err(mpsc::TryRecvError::Empty));
        }

        fn wait_for_frame(&self) -> FrameStart {
            self.frames
                .recv_timeout(BOUND)
                .expect("loop did not resume")
        }

        fn stop_while_parked(self) {
            self.stop.store(true, Ordering::Release);
            self.wake.signal();
            self.done.recv_timeout(BOUND).expect("loop did not stop");
            self.thread.join().unwrap();
            assert!(self.frames.try_recv().is_err());
        }
    }

    #[test]
    fn hidden_park_has_zero_spurious_timeout_wakeups() {
        let test = TestLoop::with_park_timeout(Duration::from_millis(20));
        test.wait_for_park();
        assert_eq!(
            test.frames.recv_timeout(Duration::from_millis(80)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "hidden park must wait indefinitely with zero periodic wakeups"
        );
        test.stop_while_parked();
    }

    #[test]
    fn registration_after_parking_wakes_the_loop() {
        let test = TestLoop::new();
        test.wait_for_park();
        test.windows.lock().push(show(true, false));
        test.wake.signal();
        test.wait_for_frame();

        test.windows.lock()[0].visible = false;
        test.resume.send(()).unwrap();
        test.wait_for_park();
        test.stop_while_parked();
    }

    #[test]
    fn window_message_after_parking_wakes_the_loop() {
        let test = TestLoop::new();
        test.wait_for_park();
        test.windows.lock().push(show(false, false));
        drop(test.wake.window_message(false));
        test.wait_for_frame();
        test.resume.send(()).unwrap();
        test.wait_for_park();

        test.windows.lock()[0].visible = true;
        test.wake.signal();
        test.wait_for_frame();
        test.windows.lock()[0].visible = false;
        test.resume.send(()).unwrap();
        test.wait_for_park();
        test.stop_while_parked();
    }

    #[test]
    fn visible_idle_dispatch_wakes() {
        let test = TestLoop::new();
        test.wait_for_park();
        test.windows.lock().push(show(true, false));
        test.wake.signal();
        test.wait_for_frame();
        expire_gate(&test.wake, test.now);
        test.resume.send(()).unwrap();
        test.wait_for_park();

        let activity = test.wake.activity();
        test.wait_for_frame();
        expire_gate(&test.wake, test.now);
        drop(activity);
        test.resume.send(()).unwrap();
        test.wait_for_frame();
        expire_gate(&test.wake, test.now);
        test.resume.send(()).unwrap();
        test.wait_for_park();
        test.stop_while_parked();
    }

    #[test]
    fn poll_does_not_extend_deadline() {
        let wake = VSyncWake::new();
        expire_gate(&wake, Instant::now());
        let gate = wake.state.lock().gate;
        drop(wake.window_message(true));
        assert_eq!(wake.state.lock().gate.last_activity, gate.last_activity);
        assert_eq!(wake.need(true, Instant::now()), VSyncNeed::ParkVisibleIdle);
        assert!(!wake.state.lock().pending);
        drop(wake.window_message(false));
        let last_activity = wake.state.lock().gate.last_activity;
        assert_eq!(wake.need(true, last_activity), VSyncNeed::Run);
        assert!(wake.state.lock().pending);
    }

    #[test]
    fn frame_waker_wakes_parked_loop() {
        let test = TestLoop::new();
        test.wait_for_park();
        test.windows.lock().push(show(true, false));
        test.wake.signal();
        test.wait_for_frame();
        expire_gate(&test.wake, test.now);
        test.resume.send(()).unwrap();
        test.wait_for_park();

        let frame_waker: Rc<dyn Fn()> = Rc::new({
            let wake = test.wake.clone();
            move || wake.signal()
        });
        frame_waker();
        test.wait_for_frame();
        expire_gate(&test.wake, test.now);
        test.resume.send(()).unwrap();
        test.wait_for_park();
        test.stop_while_parked();
    }

    #[test]
    fn present_wakes() {
        let test = TestLoop::new();
        test.wait_for_park();
        test.windows.lock().push(show(true, false));
        test.wake.presented();
        test.wait_for_frame();
        expire_gate(&test.wake, test.now);
        test.resume.send(()).unwrap();
        test.wait_for_park();
        test.stop_while_parked();
    }

    #[test]
    fn visible_idle_lost_wake_heals_within_timeout_and_parks_again() {
        let test = TestLoop::with_park_timeout(Duration::from_millis(30));
        test.wait_for_park();
        test.windows.lock().push(show(true, false));
        test.wake.signal();
        assert_eq!(test.wait_for_frame(), FrameStart::Signaled);
        expire_gate(&test.wake, test.now);
        test.resume.send(()).unwrap();
        test.wait_for_park();

        let began = Instant::now();
        assert_eq!(test.wait_for_frame(), FrameStart::TimedOut);
        assert!(began.elapsed() < BOUND);
        expire_gate(&test.wake, test.now);
        test.resume.send(()).unwrap();
        test.parked
            .recv_timeout(BOUND)
            .expect("a timed-out wake must not count as activity");
        test.stop.store(true, Ordering::Release);
        test.wake.signal();
        while let Ok(start) = test.frames.recv_timeout(Duration::from_millis(200)) {
            assert_eq!(start, FrameStart::TimedOut);
            test.resume.send(()).unwrap();
        }
        test.done.recv_timeout(BOUND).expect("loop did not stop");
        test.thread.join().unwrap();
    }

    #[test]
    fn activity_before_park_is_retained() {
        let wake = Arc::new(VSyncWake::new());
        let stop = Arc::new(AtomicBool::new(false));
        let (checked_tx, checked_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (frame_tx, frame_rx) = mpsc::channel();
        let thread = std::thread::spawn({
            let (wake, stop) = (wake.clone(), stop.clone());
            move || {
                run_vsync_loop(
                    &wake,
                    &stop,
                    NEVER,
                    || {
                        checked_tx.send(()).unwrap();
                        resume_rx
                            .recv_timeout(BOUND)
                            .expect("visibility check did not resume");
                        VSyncNeed::ParkHidden
                    },
                    |start| {
                        frame_tx.send(start).unwrap();
                        ControlFlow::Break(())
                    },
                );
            }
        });
        checked_rx
            .recv_timeout(BOUND)
            .expect("visibility was not checked");
        drop(wake.window_message(false));
        resume_tx.send(()).unwrap();
        assert_eq!(
            frame_rx
                .recv_timeout(BOUND)
                .expect("activity before parking was lost"),
            FrameStart::Signaled
        );
        thread.join().unwrap();
    }

    fn expire_gate(wake: &VSyncWake, now: Instant) {
        wake.state.lock().gate = IdleGate::new(now - Duration::from_millis(600));
    }

    #[test]
    fn stop_while_parked_ends_the_loop_within_the_bound() {
        let test = TestLoop::new();
        test.wait_for_park();
        test.stop_while_parked();
    }
}
