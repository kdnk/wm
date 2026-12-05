// Modified by kdnk for wm on 2026-11-15. Original attribution is preserved in LICENSE.
//! Display cadence for a locked screen. AppKit screen lookup stays on the main thread.
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Instant;

use crossbeam_channel::Sender;
use dispatchr::queue;
use dispatchr::time::Time;
use objc2::rc::Retained;
use objc2::{AnyThread, DeclaredClass, MainThreadMarker, define_class, msg_send, sel};
use objc2_app_kit::NSScreen;
use objc2_foundation::{NSObject, NSObjectProtocol, NSRunLoop, NSRunLoopCommonModes};
use objc2_quartz_core::{CADisplayLink, CAFrameRateRange};
use parking_lot::Mutex;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use super::dispatch::DispatchExt;
use super::executor::Executor;
use super::screen::{NSScreenExt, ScreenId};

thread_local! {
    static LINKS: RefCell<HashMap<u64, Retained<CADisplayLink>>> = RefCell::new(HashMap::new());
}
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// The callback publishes only the latest timing. The presenter bridges the Core Animation and Rust clocks.
#[derive(Clone, Copy, Debug)]
pub struct DisplayTick {
    pub timestamp: f64,
    pub target_timestamp: f64,
}

#[derive(Default)]
struct LatestTick(Option<DisplayTick>);
impl LatestTick {
    fn publish(&mut self, timestamp: f64, target_timestamp: f64) {
        self.0 = Some(DisplayTick { timestamp, target_timestamp });
    }

    fn take(&mut self) -> Option<DisplayTick> { self.0.take() }
}

struct State {
    wake: Box<dyn Fn() + Send + Sync>,
    pending: AtomicBool,
    latest: Mutex<LatestTick>,
    cancelled: AtomicBool,
    paused: AtomicBool,
}

struct UnscheduledLink(Retained<CADisplayLink>);

// SAFETY: NSScreen creates the link on main but it has no callbacks until registered.
// Transfer it once, with no retained alias in wm. Its owner registers it on the
// current run loop and handles all subsequent link operations on that thread.
unsafe impl Send for UnscheduledLink {}

enum LinkCommand {
    Install(u64, Arc<State>, UnscheduledLink),
    Pause(u64, Arc<State>),
    Remove(u64),
}

impl LinkCommand {
    fn run(self) {
        LINKS.with(|links| match self {
            Self::Install(id, state, UnscheduledLink(link)) => {
                if state.cancelled.load(Ordering::Acquire) {
                    return;
                }
                link.setPaused(state.paused.load(Ordering::Acquire));
                unsafe {
                    link.addToRunLoop_forMode(&NSRunLoop::currentRunLoop(), NSRunLoopCommonModes)
                };
                links.borrow_mut().insert(id, link);
            }
            Self::Pause(id, state) => {
                if let Some(link) = links.borrow().get(&id) {
                    link.setPaused(state.paused.load(Ordering::Acquire));
                }
            }
            Self::Remove(id) => {
                if let Some(link) = links.borrow_mut().remove(&id) {
                    link.invalidate();
                }
            }
        });
    }
}

#[derive(Clone, Copy)]
enum LinkRunLoop {
    Main,
    Animation(&'static UnboundedSender<LinkCommand>),
}

impl LinkRunLoop {
    fn animation() -> Self {
        static WORKER: OnceLock<Option<UnboundedSender<LinkCommand>>> = OnceLock::new();
        WORKER
            .get_or_init(|| {
                let (tx, mut rx) = unbounded_channel::<LinkCommand>();
                match thread::Builder::new().name("wm-display-clock".into()).spawn(move || {
                    Executor::run(async move {
                        while let Some(command) = rx.recv().await {
                            command.run();
                        }
                    });
                }) {
                    Ok(_) => Some(tx),
                    Err(error) => {
                        tracing::warn!(%error, "Could not start animation display clock");
                        None
                    }
                }
            })
            .as_ref()
            .map_or(Self::Main, Self::Animation)
    }

    fn send(self, command: LinkCommand) {
        match self {
            Self::Main => queue::main().after_f_s(Time::NOW, command, LinkCommand::run),
            Self::Animation(worker) => {
                let _ = worker.send(command);
            }
        }
    }
}

define_class! {
    // NSObject has no subclassing requirements; the selector matches CADisplayLink's callback.
    #[unsafe(super(NSObject))]
    #[ivars = Arc<State>]
    struct DisplayLinkTarget;

    impl DisplayLinkTarget {
        #[unsafe(method(tick:))]
        fn tick(&self, link: &CADisplayLink) {
            let state = self.ivars();
            if state.cancelled.load(Ordering::Acquire) {
                link.invalidate();
                return;
            }
            let timestamp = link.timestamp();
            let target_timestamp = link.targetTimestamp();
            if state.paused.load(Ordering::Acquire) { return; }
            state.latest.lock().publish(timestamp, target_timestamp);
            if !state.pending.swap(true, Ordering::AcqRel) { (state.wake)(); }
        }
    }
}

/// Sendable handle to a display link owned by its run loop.
pub struct DisplayLink {
    id: u64,
    state: Arc<State>,
    run_loop: LinkRunLoop,
}

impl DisplayLink {
    pub fn for_display(display: u32, wake: Sender<()>) -> Self {
        Self::create(display, LinkRunLoop::animation(), move || {
            let _ = wake.try_send(());
        })
    }

    pub fn for_display_callback(display: u32, wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::create(display, LinkRunLoop::Main, wake)
    }

    fn create(
        display: u32,
        run_loop: LinkRunLoop,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(State {
            wake: Box::new(wake),
            pending: AtomicBool::new(false),
            latest: Mutex::default(),
            cancelled: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        });
        queue::main().after_f_s(
            Time::NOW,
            (id, display, state.clone(), run_loop),
            |(id, display, state, run_loop)| {
                if state.cancelled.load(Ordering::Acquire) {
                    return;
                }
                let mtm = MainThreadMarker::new().expect("main dispatch queue");
                let Some(screen) = NSScreen::screens(mtm)
                    .iter()
                    .find(|screen| screen.get_number() == Ok(ScreenId::new(display)))
                else {
                    return;
                };
                // Older macOS releases keep the same sampler with a timer clock.
                if !screen.respondsToSelector(sel!(displayLinkWithTarget:selector:)) {
                    return;
                }
                let target = DisplayLinkTarget::alloc().set_ivars(state.clone());
                let target: Retained<DisplayLinkTarget> = unsafe { msg_send![super(target), init] };
                // The target is retained by the link. It does not retain the link in return.
                let link = unsafe { screen.displayLinkWithTarget_selector(&target, sel!(tick:)) };
                let fps = screen.maximumFramesPerSecond() as f32;
                link.setPreferredFrameRateRange(CAFrameRateRange::new(30_f32.min(fps), fps, fps));
                let install = LinkCommand::Install(id, state, UnscheduledLink(link));
                match run_loop {
                    LinkRunLoop::Main => install.run(),
                    LinkRunLoop::Animation(_) => run_loop.send(install),
                }
            },
        );
        Self { id, state, run_loop }
    }

    pub fn set_paused(&self, paused: bool) {
        if self.state.paused.swap(paused, Ordering::AcqRel) == paused {
            return;
        }
        self.state.latest.lock().take();
        self.state.pending.store(false, Ordering::Release);
        self.run_loop.send(LinkCommand::Pause(self.id, self.state.clone()));
    }

    pub fn has_update(&self) -> bool { self.state.pending.load(Ordering::Acquire) }

    pub fn latest(&self) -> Option<(DisplayTick, Instant)> {
        self.state.pending.store(false, Ordering::Release);
        let tick = self.state.latest.lock().take()?;
        let now = Instant::now();
        let delta = tick.target_timestamp - objc2_quartz_core::CACurrentMediaTime();
        let target = if delta.is_finite() && delta.abs() < 1.0 {
            let duration = std::time::Duration::from_secs_f64(delta.abs());
            if delta >= 0.0 {
                now + duration
            } else {
                now - duration
            }
        } else {
            now
        };
        Some((tick, target))
    }
}

impl Drop for DisplayLink {
    fn drop(&mut self) {
        self.state.cancelled.store(true, Ordering::Release);
        self.run_loop.send(LinkCommand::Remove(self.id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_replaces_stale_ticks_and_never_replays_a_sample() {
        let mut ticks = LatestTick::default();
        assert!(ticks.take().is_none());
        for timestamp in [1.0, 2.0, 3.0] {
            ticks.publish(timestamp, timestamp + 0.008);
        }
        let newest = ticks.take().unwrap();
        assert_eq!(newest.timestamp, 3.0);
        assert_eq!(newest.target_timestamp, 3.008);
        assert!(ticks.take().is_none());
        ticks.publish(4.0, 4.008);
        assert_eq!(ticks.take().unwrap().timestamp, 4.0);
        assert!(ticks.take().is_none());
    }
}
