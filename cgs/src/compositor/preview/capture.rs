// Modified by kdnk for wm on 2026-11-14. Original attribution is preserved in LICENSE.
use std::collections::HashMap;
use std::cell::OnceCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, ClassType, DeclaredClass, define_class, msg_send, sel};
use objc2_core_foundation::{CFDictionary, CFRetained};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::*;
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSProcessInfo, NSString,
    ns_string,
};
use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use objc2_screen_capture_kit::*;

use super::gpu::Gpu;
use super::{
    CaptureMode, CaptureResolution, Preview, PreviewError, PreviewResult, PreviewSource,
    PreviewStats, SourceStatus, Wake,
};

// The owner reads snapshot alpha under a read-only lock. Retaining the sample
// pins the CV pool entry until presentation completes. Retaining only the
// IOSurface or texture does not pin the entry.
pub(super) struct Sample(pub CFRetained<CMSampleBuffer>);
unsafe impl Send for Sample {}
// Shared references only clone the retain or release after a command completes;
// the immutable sample and its attachments are never mutated.
unsafe impl Sync for Sample {}

#[derive(Clone, Copy, PartialEq)]
enum Lifecycle {
    Starting,
    Running,
    Updating,
    Stopping,
    Stopped,
    Failed,
}
struct Mailbox {
    lifecycle: Lifecycle,
    control_pending: bool,
    dimensions: (usize, usize),
    interval: Duration,
    source_rect: Option<objc2_core_foundation::CGRect>,
    filter_generation: u64,
    latest: Option<Sample>,
    status: SourceStatus,
    last: Option<Instant>,
    sequence: u64,
    replaced: u64,
    closed: bool,
    started: Instant,
    first_frame_us: u64,
    last_callback_us: u64,
    capture_to_gpu_us: u64,
}
impl Mailbox {
    fn publish(&mut self, sample: &CMSampleBuffer) -> bool {
        if !unsafe { sample.is_valid() } {
            return false;
        }
        // Validate storage before accepting; idle buffers need not have images.
        let Some(image) = (unsafe { sample.image_buffer() }) else {
            return false;
        };
        if CVPixelBufferGetPixelFormatType(&image) != kCVPixelFormatType_32BGRA {
            return false;
        }
        let sample = Sample(unsafe { CFRetained::retain(std::ptr::NonNull::from(sample)) });
        if self.latest.replace(sample).is_some() {
            self.replaced += 1;
        }
        if self.sequence == 0 {
            self.first_frame_us = self.started.elapsed().as_micros() as u64;
        }
        self.sequence += 1;
        self.last = Some(Instant::now());
        self.status = SourceStatus::Complete { age: std::time::Duration::ZERO };
        true
    }
}
impl Default for Mailbox {
    fn default() -> Self {
        Self {
            lifecycle: Lifecycle::Starting,
            control_pending: false,
            dimensions: (0, 0),
            interval: Duration::ZERO,
            source_rect: None,
            filter_generation: 0,
            latest: None,
            status: SourceStatus::Starting,
            last: None,
            sequence: 0,
            replaced: 0,
            closed: false,
            started: Instant::now(),
            first_frame_us: 0,
            last_callback_us: 0,
            capture_to_gpu_us: 0,
        }
    }
}
struct OutputState {
    mailbox: Arc<Mutex<Mailbox>>,
    wake: Arc<Wake>,
}
define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = OutputState]
    struct Output;
    unsafe impl NSObjectProtocol for Output {}
    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn sample(&self, _: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            let callback_start = Instant::now();
            if kind != SCStreamOutputType::Screen {
                return;
            }
            // SCK's sample attachments are a CFArray of CFDictionary. Status is
            // an NSNumber; absent/unknown metadata is never treated as a frame.
            let status = unsafe {
                sample.sample_attachments_array(false).and_then(|a| {
                    if a.count() == 0 {
                        return None;
                    }
                    let dict = &*a.value_at_index(0).cast::<CFDictionary>();
                    let value = dict.value(
                        (SCStreamFrameInfoStatus as *const objc2_foundation::NSString).cast(),
                    );
                    (!value.is_null()).then(|| (&*value.cast::<NSNumber>()).integerValue())
                })
            };
            let state = self.ivars();
            let mut mailbox = state.mailbox.lock().unwrap();
            if mailbox.closed {
                return;
            }
            match status {
                Some(0) if unsafe { sample.is_valid() } => {
                    if !mailbox.publish(sample) {
                        return;
                    }
                }
                Some(1) => {
                    if matches!(mailbox.status, SourceStatus::Idle { .. }) {
                        return;
                    }
                    mailbox.status = SourceStatus::Idle {
                        age: mailbox.last.map(|t| t.elapsed()),
                    };
                }
                Some(2 | 3) => {
                    if matches!(mailbox.status, SourceStatus::Blank) {
                        return;
                    }
                    mailbox.status = SourceStatus::Blank;
                }
                Some(5) => mailbox.status = SourceStatus::Stopped,
                _ => return,
            }
            mailbox.last_callback_us = callback_start.elapsed().as_micros() as u64;
            drop(mailbox);
            state.wake.notify();
        }
    }
    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn stopped(&self, _: &SCStream, error: &NSError) {
            let state = self.ivars();
            let mut mailbox = state.mailbox.lock().unwrap();
            if mailbox.closed {
                return;
            }
            mailbox.lifecycle = Lifecycle::Failed;
            mailbox.status = SourceStatus::Failed(error.to_string());
            drop(mailbox);
            state.wake.notify();
        }
    }
);

// Discovery returns immutable framework descriptions. Retained metadata crosses
// queues through a mutex; only read-only framework properties are accessed.
// Mutable capture state lives in mailboxes, not these shared descriptions.
#[derive(Clone)]
struct Content {
    shareable: Retained<SCShareableContent>,
    windows: Arc<HashMap<u32, WindowDescription>>,
}
impl Content {
    fn new(shareable: Retained<SCShareableContent>) -> Self {
        let windows = unsafe { shareable.windows() }
            .iter()
            .filter_map(WindowDescription::new)
            .map(|window| (window.id, window))
            .collect();
        Self { shareable, windows: Arc::new(windows) }
    }

    fn contains(&self, id: u32, pid: i32) -> bool {
        self.windows.get(&id).is_some_and(|window| window.pid == pid)
    }
}
unsafe impl Send for Content {}
#[derive(Default)]
struct Discovery {
    result: Option<Result<Content, String>>,
    pending: bool,
}

// Share discovery across displays and quick reopenings. This retains only
// immutable metadata, never streams or pixel buffers, and runs no idle timer.
#[derive(Default)]
struct Inventory {
    content: Option<(Instant, Content)>,
    pending: bool,
    waiters: Vec<(std::sync::Weak<Mutex<Discovery>>, std::sync::Weak<Wake>)>,
}
static INVENTORY: std::sync::LazyLock<Mutex<Inventory>> = std::sync::LazyLock::new(Mutex::default);
pub(super) fn prepare() { request_inventory(None, &[], false); }
fn request_inventory(
    waiter: Option<(&Arc<Mutex<Discovery>>, &Arc<Wake>)>,
    requested: &[PreviewSource],
    fresh: bool,
) {
    let mut inventory = INVENTORY.lock().unwrap();
    if !fresh {
        if let Some((time, content)) = &inventory.content {
            let current = time.elapsed() < std::time::Duration::from_secs(5)
                && requested.iter().all(|p| {
                    content.contains(p.window_id, p.process_id)
                });
            // Start known identities immediately, even when discovery must
            // refresh. Each source still checks the caller's owning PID. Missing
            // IDs stay pending until fresh discovery returns; stale metadata is
            // never used to manufacture an SCWindow for an unknown source.
            if let Some((discovery, wake)) = waiter {
                let mut discovery = discovery.lock().unwrap();
                discovery.pending = !current;
                discovery.result = Some(Ok(content.clone()));
                drop(discovery);
                wake.notify();
            }
            if current {
                return;
            }
        }
    }
    if let Some((discovery, wake)) = waiter {
        inventory.waiters.retain(|(d, _)| d.strong_count() != 0);
        inventory.waiters.push((Arc::downgrade(discovery), Arc::downgrade(wake)));
    }
    if inventory.pending {
        return;
    }
    inventory.pending = true;
    drop(inventory);
    let callback = RcBlock::new(|content: *mut SCShareableContent, error: *mut NSError| {
        let result = unsafe { Retained::retain(content) }.map(Content::new).ok_or_else(|| {
            unsafe { error.as_ref() }
                .map(ToString::to_string)
                .unwrap_or_else(|| "content discovery returned no content".into())
        });
        let mut inventory = INVENTORY.lock().unwrap();
        inventory.content = result.as_ref().ok().map(|c| (Instant::now(), c.clone()));
        inventory.pending = false;
        let waiters = std::mem::take(&mut inventory.waiters);
        drop(inventory);
        for (discovery, wake) in waiters {
            if let Some(discovery) = discovery.upgrade() {
                let mut discovery = discovery.lock().unwrap();
                discovery.result = Some(result.clone());
                discovery.pending = false;
            }
            if let Some(wake) = wake.upgrade() {
                wake.notify();
            }
        }
    });
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(false, false, &callback);
    }
}

#[derive(Clone)]
pub(super) struct Frame {
    texture: Rc<OnceCell<Retained<ProtocolObject<dyn MTLTexture>>>>,
    pub sample: Arc<Sample>,
    pub uv: [f32; 4],
    pub sequence: u64,
    pub display_time: f64,
    pub bytes: usize,
    pub(super) dimensions: (usize, usize),
    pub(super) native_pixel_size: Option<(usize, usize)>,
    pub(super) received: Instant,
}
impl Frame {
    pub fn metal_texture(
        &self,
        device: &ProtocolObject<dyn MTLDevice>,
    ) -> PreviewResult<&ProtocolObject<dyn MTLTexture>> {
        if self.texture.get().is_none() {
            let image = unsafe { self.sample.0.image_buffer() }
                .ok_or_else(|| PreviewError::Capture("missing image".into()))?;
            let surface = CVPixelBufferGetIOSurface(Some(&image))
                .ok_or_else(|| PreviewError::Capture("frame is not IOSurface-backed".into()))?;
            let texture = import_texture(device, &image, &surface)?;
            let _ = self.texture.set(texture);
        }
        self.texture
            .get()
            .map(|texture| &**texture)
            .ok_or_else(|| PreviewError::Metal("missing imported texture".into()))
    }
}

fn import_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    image: &CVPixelBuffer,
    surface: &objc2_io_surface::IOSurfaceRef,
) -> PreviewResult<Retained<ProtocolObject<dyn MTLTexture>>> {
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::BGRA8Unorm,
            CVPixelBufferGetWidth(image),
            CVPixelBufferGetHeight(image),
            false,
        )
    };
    descriptor.setStorageMode(MTLStorageMode::Shared);
    descriptor.setUsage(MTLTextureUsage::ShaderRead);
    device.newTextureWithDescriptor_iosurface_plane(&descriptor, surface, 0)
        .ok_or_else(|| PreviewError::Metal("IOSurface texture import failed".into()))
}

static FRAME_SEQUENCE: AtomicU64 = AtomicU64::new(1);
static WAITERS: Mutex<Vec<std::sync::Weak<Wake>>> = Mutex::new(Vec::new());
static STREAMS: AtomicUsize = AtomicUsize::new(0);
static LIVE_STREAMS: AtomicUsize = AtomicUsize::new(0);
static CAPTURE_BYTES: AtomicUsize = AtomicUsize::new(0);
const PROCESS_CAPTURE_BYTES: usize = 512 * 1024 * 1024;
pub(super) fn reserved_bytes() -> usize { CAPTURE_BYTES.load(Ordering::Acquire) }
struct StreamLease {
    bytes: AtomicUsize,
    stream: std::sync::atomic::AtomicBool,
}
impl StreamLease {
    // Reservations survive asynchronous stop and close, just like stream admission.
    // Keep the high-water reservation until retirement so an old configuration's
    // surfaces and GPU readers cannot be undercounted during an upgrade.
    fn reserve(&self, bytes: usize) -> bool {
        let previous = self.bytes.load(Ordering::Acquire);
        if bytes <= previous {
            return true;
        }
        let extra = bytes - previous;
        if CAPTURE_BYTES
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(extra).filter(|n| *n <= PROCESS_CAPTURE_BYTES)
            })
            .is_err()
        {
            return false;
        }
        self.bytes.store(bytes, Ordering::Release);
        true
    }

    fn acquire(speculative: bool) -> Option<Arc<Self>> {
        STREAMS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                // Leave two process-wide jobs for newly visible/selected sources.
                (n < if speculative { 14 } else { 16 }).then_some(n + 1)
            })
            .ok()
            .map(|_| {
                Arc::new(Self {
                    bytes: AtomicUsize::new(0),
                    stream: std::sync::atomic::AtomicBool::new(false),
                })
            })
    }
}
impl Drop for StreamLease {
    fn drop(&mut self) {
        CAPTURE_BYTES.fetch_sub(self.bytes.load(Ordering::Acquire), Ordering::AcqRel);
        STREAMS.fetch_sub(1, Ordering::AcqRel);
        if self.stream.load(Ordering::Acquire) {
            LIVE_STREAMS.fetch_sub(1, Ordering::AcqRel);
        }
        let waiters = std::mem::take(&mut *WAITERS.lock().unwrap());
        for waiter in waiters {
            if let Some(wake) = waiter.upgrade() {
                wake.notify();
            }
        }
    }
}
enum StreamOp {
    Start,
    Stop,
    UpdateConfig {
        dimensions: (usize, usize),
        interval: Duration,
        source_rect: objc2_core_foundation::CGRect,
    },
    UpdateFilter {
        filter: Retained<SCContentFilter>,
        generation: u64,
    },
}
unsafe impl Send for StreamOp {}

// Immutable handles are used only on this serial queue. The output's mutable
// state is confined to its mailbox. A completion pins the stream/output/lease
// until it runs; a close during start/update chains stop after that completion.
struct StreamControl {
    stream: Retained<SCStream>,
    _output: Retained<Output>,
    _lease: Arc<StreamLease>,
    mailbox: Arc<Mutex<Mailbox>>,
    wake: Arc<Wake>,
    queue: DispatchRetained<DispatchQueue>,
}
unsafe impl Send for StreamControl {}
unsafe impl Sync for StreamControl {}
impl StreamControl {
    fn submit(self: &Arc<Self>, action: Lifecycle, success: Lifecycle, op: StreamOp) {
        let control = self.clone();
        self.queue.exec_async(move || {
            objc2::rc::autoreleasepool(|_| control.run(action, success, op))
        });
    }

    fn retire(self: &Arc<Self>) {
        let mut m = self.mailbox.lock().unwrap();
        if m.control_pending || m.lifecycle == Lifecycle::Stopped {
            return;
        }
        m.control_pending = true;
        m.lifecycle = Lifecycle::Stopping;
        drop(m);
        self.submit(Lifecycle::Stopping, Lifecycle::Stopped, StreamOp::Stop);
    }

    fn run(self: Arc<Self>, action: Lifecycle, success: Lifecycle, op: StreamOp) {
        {
            let mut m = self.mailbox.lock().unwrap();
            if m.closed && action != Lifecycle::Stopping {
                m.control_pending = false;
                drop(m);
                self.retire();
                return;
            }
        }
        let applied_config = match &op {
            StreamOp::UpdateConfig { dimensions, interval, source_rect } => {
                Some((*dimensions, *interval, *source_rect))
            }
            _ => None,
        };
        let applied_generation = match &op {
            StreamOp::UpdateFilter { generation, .. } => Some(*generation),
            _ => None,
        };
        let completion = Mutex::new(Some(self.clone()));
        let callback = RcBlock::new(move |error: *mut NSError| {
            let Some(control) = completion.lock().unwrap().take() else {
                return;
            };
            let mut m = control.mailbox.lock().unwrap();
            m.control_pending = false;
            if let Some(error) = unsafe { error.as_ref() } {
                m.lifecycle = Lifecycle::Failed;
                m.status = SourceStatus::Failed(error.to_string());
            } else if m.lifecycle != Lifecycle::Failed {
                m.lifecycle = success;
                if let Some((size, interval, source_rect)) = applied_config {
                    m.dimensions = size;
                    m.interval = interval;
                    m.source_rect = Some(source_rect);
                }
                if let Some(generation) = applied_generation {
                    m.filter_generation = generation;
                }
            }
            let closed = m.closed;
            drop(m);
            if closed && action != Lifecycle::Stopping {
                control.retire();
            } else if !closed {
                control.wake.notify();
            }
        });
        unsafe {
            match op {
                StreamOp::Start => {
                    self.stream.startCaptureWithCompletionHandler(Some(&callback))
                }
                StreamOp::Stop => {
                    self.stream.stopCaptureWithCompletionHandler(Some(&callback))
                }
                StreamOp::UpdateConfig { dimensions, interval, source_rect } => {
                    self.stream.updateConfiguration_completionHandler(
                        &display_configuration(dimensions, interval, source_rect),
                        Some(&callback),
                    )
                }
                StreamOp::UpdateFilter { filter, .. } => {
                    self.stream.updateContentFilter_completionHandler(&filter, Some(&callback))
                }
            }
        }
    }
}

struct SnapshotLoopControl {
    filter: Retained<SCContentFilter>,
    _lease: Arc<StreamLease>,
    mailbox: Arc<Mutex<Mailbox>>,
    wake: Arc<Wake>,
    queue: DispatchRetained<DispatchQueue>,
}
unsafe impl Send for SnapshotLoopControl {}
unsafe impl Sync for SnapshotLoopControl {}
impl SnapshotLoopControl {
    fn step(self: Arc<Self>) {
        let (dimensions, interval) = {
            let mut m = self.mailbox.lock().unwrap();
            if m.closed || m.lifecycle != Lifecycle::Running {
                m.control_pending = false;
                return;
            }
            (m.dimensions, m.interval)
        };
        let config = configuration(dimensions, interval);
        let keep_filter = self.filter.clone();
        let keep_config = config.clone();
        let started = Instant::now();
        let next = self.clone();
        let callback = RcBlock::new(move |sample: *mut CMSampleBuffer, _error: *mut NSError| {
            let _retained = (&keep_filter, &keep_config);
            let delay = {
                let mut m = next.mailbox.lock().unwrap();
                if m.closed || m.lifecycle != Lifecycle::Running {
                    m.control_pending = false;
                    return;
                }
                if let Some(sample) = unsafe { sample.as_ref() } {
                    let begin = Instant::now();
                    if m.publish(sample) {
                        m.last_callback_us = begin.elapsed().as_micros() as u64;
                    }
                }
                m.interval.saturating_sub(started.elapsed())
            };
            next.wake.notify();
            let scheduled = next.clone();
            if delay.is_zero() {
                next.queue.exec_async(move || {
                    objc2::rc::autoreleasepool(|_| scheduled.step());
                });
            } else {
                let _ = next.queue.after(delay.try_into().unwrap(), move || {
                    objc2::rc::autoreleasepool(|_| scheduled.step());
                });
            }
        });
        unsafe {
            SCScreenshotManager::captureSampleBufferWithFilter_configuration_completionHandler(
                &self.filter,
                &config,
                Some(&callback),
            );
        }
    }
}

enum LiveControl {
    DisplayStream {
        control: Arc<StreamControl>,
        display_id: u32,
        desired_source_rect: objc2_core_foundation::CGRect,
        pending_filter: Option<(u64, Retained<SCContentFilter>)>,
        needs_reopen: bool,
    },
    SnapshotLoop(Arc<SnapshotLoopControl>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DesiredLiveKind {
    None,
    DisplayStream,
    SnapshotLoop,
}

fn desired_live_kind(mode: CaptureMode, has_display_target: bool) -> DesiredLiveKind {
    match mode {
        CaptureMode::Live if has_display_target => DesiredLiveKind::DisplayStream,
        CaptureMode::Live | CaptureMode::LiveMoving => DesiredLiveKind::SnapshotLoop,
        CaptureMode::Snapshot | CaptureMode::Inactive => DesiredLiveKind::None,
    }
}

fn rect_close(a: objc2_core_foundation::CGRect, b: objc2_core_foundation::CGRect) -> bool {
    (a.origin.x - b.origin.x).abs() <= 0.5
        && (a.origin.y - b.origin.y).abs() <= 0.5
        && (a.size.width - b.size.width).abs() <= 0.5
        && (a.size.height - b.size.height).abs() <= 0.5
}

struct Slot {
    provisional: bool,
    _lease: Arc<StreamLease>,
    request: PreviewSource,
    native_dimensions: (usize, usize),
    control: Option<LiveControl>,
    mailbox: Arc<Mutex<Mailbox>>,
    frame: Option<Frame>,
    // Texture views of at most three capture surfaces. These retain IOSurfaces,
    // not pool samples. Old views are dropped on configuration changes.
    textures: Vec<(u32, Retained<ProtocolObject<dyn MTLTexture>>)>,
    dimensions: (usize, usize),
    desired: (usize, usize),
}
impl Drop for Slot {
    fn drop(&mut self) {
        let mut mailbox = self.mailbox.lock().unwrap();
        mailbox.closed = true;
        mailbox.latest = None;
        drop(mailbox);
        if let Some(LiveControl::DisplayStream { control, .. }) = &self.control {
            control.retire();
        }
    }
}

impl Slot {
    fn reservation(&self, dimensions: (usize, usize)) -> usize {
        let stream = self.control.is_some();
        capture_bytes(dimensions, stream).max(capture_bytes(self.dimensions, stream))
    }

    fn drive(&mut self) {
        let Some(control) = &mut self.control else { return };
        match control {
            LiveControl::DisplayStream {
                control,
                desired_source_rect,
                pending_filter,
                ..
            } => {
                let mut m = self.mailbox.lock().unwrap();
                if m.control_pending {
                    return;
                }
                if self.dimensions != m.dimensions && m.dimensions != (0, 0) {
                    self.dimensions = m.dimensions;
                    self.textures.clear();
                    // Keep the last valid frame while a new-size buffer is pending.
                }
                let previous = m.lifecycle;
                let config_changed = m.dimensions != self.desired
                    || m.interval != self.request.frame_interval
                    || m.source_rect.is_none_or(|r| !rect_close(r, *desired_source_rect));
                let filter_changed = pending_filter
                    .as_ref()
                    .is_some_and(|(generation, _)| *generation != m.filter_generation);
                let (action, success, op) = if matches!(previous, Lifecycle::Running | Lifecycle::Stopped)
                    && filter_changed
                {
                    let (generation, filter) = pending_filter.take().unwrap();
                    (
                        Lifecycle::Updating,
                        previous,
                        StreamOp::UpdateFilter { filter, generation },
                    )
                } else if matches!(previous, Lifecycle::Running | Lifecycle::Stopped)
                    && config_changed
                {
                    (
                        Lifecycle::Updating,
                        previous,
                        StreamOp::UpdateConfig {
                            dimensions: self.desired,
                            interval: self.request.frame_interval,
                            source_rect: *desired_source_rect,
                        },
                    )
                } else if previous == Lifecycle::Stopped
                    && (self.request.mode.is_live() || self.frame.is_none())
                {
                    (Lifecycle::Starting, Lifecycle::Running, StreamOp::Start)
                } else if previous == Lifecycle::Running
                    && self.request.mode == CaptureMode::Snapshot
                    && self.frame.is_some()
                {
                    (Lifecycle::Stopping, Lifecycle::Stopped, StreamOp::Stop)
                } else {
                    return;
                };
                m.lifecycle = action;
                m.control_pending = true;
                drop(m);
                control.submit(action, success, op);
            }
            LiveControl::SnapshotLoop(control) => {
                let mut m = self.mailbox.lock().unwrap();
                if self.dimensions != self.desired && self.desired != (0, 0) {
                    self.dimensions = self.desired;
                    self.textures.clear();
                }
                m.dimensions = self.desired;
                m.interval = self.request.frame_interval;
                if self.request.mode.is_live() {
                    if m.lifecycle == Lifecycle::Stopped {
                        m.lifecycle = Lifecycle::Running;
                        if !m.control_pending {
                            m.control_pending = true;
                            drop(m);
                            let runner = control.clone();
                            control.queue.exec_async(move || {
                                objc2::rc::autoreleasepool(|_| runner.step());
                            });
                        }
                    }
                } else if m.lifecycle == Lifecycle::Running && self.frame.is_some() {
                    m.lifecycle = Lifecycle::Stopped;
                }
            }
        }
    }
}

// Filter/configuration are immutable and transferred once to this capture job.
// Admission happens on the owner before this job can allocate its first frame.
struct Bootstrap {
    mailbox: Arc<Mutex<Mailbox>>,
    wake: Arc<Wake>,
    filter: Retained<SCContentFilter>,
    config: Retained<SCStreamConfiguration>,
    lease: Arc<StreamLease>,
    snapshot: bool,
}
unsafe impl Send for Bootstrap {}
impl Bootstrap {
    fn run(self) {
        let Self {
            mailbox,
            wake,
            filter,
            config,
            lease,
            snapshot,
        } = self;
        {
            let m = mailbox.lock().unwrap();
            if m.closed || m.sequence != 0 {
                return;
            }
        }
        let pending = Arc::downgrade(&mailbox);
        let timeout_wake = Arc::downgrade(&wake);
        let _ = DispatchQueue::global_queue(dispatch2::GlobalQueueIdentifier::QualityOfService(
            dispatch2::DispatchQoS::UserInitiated,
        ))
        .after(
            std::time::Duration::from_secs(2).try_into().unwrap(),
            move || {
                if let Some(mailbox) = pending.upgrade() {
                    let mut m = mailbox.lock().unwrap();
                    if !m.closed && m.sequence == 0 && m.lifecycle != Lifecycle::Failed {
                        m.lifecycle = Lifecycle::Failed;
                        m.status = SourceStatus::Failed(
                            "no initial capture frame within 2 seconds".into(),
                        );
                        drop(m);
                        if let Some(wake) = timeout_wake.upgrade() {
                            wake.notify();
                        }
                    }
                }
            },
        );

        let initial = mailbox.clone();
        let ready = wake.clone();
        let keep_filter = filter.clone();
        let keep_config = config.clone();
        let keep_lease = lease.clone();
        let callback = RcBlock::new(move |sample: *mut CMSampleBuffer, error: *mut NSError| {
            let _retained = (&keep_filter, &keep_config, &keep_lease);
            let mut m = initial.lock().unwrap();
            if m.closed || m.sequence != 0 {
                return;
            }
            let valid = unsafe { sample.as_ref() }.is_some_and(|sample| m.publish(sample));
            if !valid && snapshot {
                m.lifecycle = Lifecycle::Failed;
                m.status = SourceStatus::Failed(
                    unsafe { error.as_ref() }
                        .map(ToString::to_string)
                        .unwrap_or_else(|| "initial sample unavailable".into()),
                );
            }
            drop(m);
            ready.notify();
        });
        unsafe {
            SCScreenshotManager::captureSampleBufferWithFilter_configuration_completionHandler(
                &filter,
                &config,
                Some(&callback),
            );
        }
    }
}

// These immutable window descriptions and unstarted streams use AnyThread APIs.
// Opened crosses queues exactly once, before it contains any frame/Metal texture;
// after transfer the owner alone controls the stream. Samples still use mailboxes.
#[derive(Clone)]
struct WindowDescription {
    window: Retained<SCWindow>,
    id: u32,
    pid: i32,
}
impl WindowDescription {
    fn new(window: Retained<SCWindow>) -> Option<Self> {
        let id = unsafe { window.windowID() };
        let pid = unsafe { window.owningApplication()?.processID() };
        Some(Self { window, id, pid })
    }
}
unsafe impl Send for WindowDescription {}

#[derive(Default)]
struct DirectDiscovery {
    started: bool,
    result: Option<Vec<WindowDescription>>,
}
// This private initializer was validated on macOS 27. Other releases use normal
// SCK discovery. It only constructs metadata: capture still uses authorized SCK.
fn direct_discovery_supported() -> bool {
    NSProcessInfo::processInfo().operatingSystemVersion().majorVersion == 27
        && unsafe { msg_send![SCWindow::class(), instancesRespondToSelector: sel!(initWithDict:)] }
}
fn direct_windows(requested: &[(u32, i32)]) -> Vec<WindowDescription> {
    use objc2::runtime::AnyObject;
    use objc2_core_foundation::CFArray;
    use objc2_core_graphics::CGWindowListCreateDescriptionFromArray;
    objc2::exception::catch(std::panic::AssertUnwindSafe(|| {
        // Core Graphics expects an array of integer window IDs stored as
        // opaque pointer values. Null callbacks keep CF from retaining them.
        let mut ids: Vec<_> = requested
            .iter()
            .map(|&(id, _)| id as usize as *const std::ffi::c_void)
            .collect();
        let list = unsafe {
            CFArray::new(None, ids.as_mut_ptr(), ids.len() as isize, std::ptr::null())
                .and_then(|ids| CGWindowListCreateDescriptionFromArray(Some(&ids)))
        };
        let Some(list) = list else { return Vec::new() };
        // CFArray/CFDictionary are toll-free bridged. The retained CF list owns
        // every dictionary throughout this read-only traversal.
        let list =
            unsafe { &*(&*list as *const _ as *const NSArray<NSDictionary<NSString, AnyObject>>) };
        let mut windows = Vec::with_capacity(requested.len());
        for entry in list {
            let Some(id) = entry.objectForKey(ns_string!("kCGWindowNumber")) else {
                continue;
            };
            let Some(pid) = entry.objectForKey(ns_string!("kCGWindowOwnerPID")) else {
                continue;
            };
            let (Some(id_number), Some(pid_number)) =
                (id.downcast_ref::<NSNumber>(), pid.downcast_ref::<NSNumber>())
            else {
                continue;
            };
            let identity = (id_number.unsignedIntValue(), pid_number.intValue());
            if !requested.contains(&identity) {
                continue;
            }
            let Some(bounds) = entry.objectForKey(ns_string!("kCGWindowBounds")) else {
                continue;
            };
            let Some(bounds) = bounds.downcast_ref::<NSDictionary>() else {
                continue;
            };
            let Some(x) = bounds.objectForKey(ns_string!("X")) else {
                continue;
            };
            let Some(y) = bounds.objectForKey(ns_string!("Y")) else {
                continue;
            };
            let Some(width) = bounds.objectForKey(ns_string!("Width")) else {
                continue;
            };
            let Some(height) = bounds.objectForKey(ns_string!("Height")) else {
                continue;
            };
            let Some(layer) = entry.objectForKey(ns_string!("kCGWindowLayer")) else {
                continue;
            };
            let active = NSNumber::new_bool(true);
            let on_screen = entry.objectForKey(ns_string!("kCGWindowIsOnscreen"));
            let dict = NSDictionary::<NSString, AnyObject>::from_slices(
                &[
                    ns_string!("SCWindowID"),
                    ns_string!("SCRunningApplicationPID"),
                    ns_string!("SCWindowLayer"),
                    ns_string!("SCWindowName"),
                    ns_string!("SCWindowBoundOriginX"),
                    ns_string!("SCWindowBoundOriginY"),
                    ns_string!("SCWindowBoundWidth"),
                    ns_string!("SCWindowBoundHeight"),
                    ns_string!("SCWindowIsOnScreen"),
                    ns_string!("SCWindowIsActive"),
                ],
                &[
                    &id,
                    &pid,
                    &layer,
                    ns_string!(""),
                    &x,
                    &y,
                    &width,
                    &height,
                    on_screen.as_deref().unwrap_or(&active),
                    &active,
                ],
            );
            let window: Option<Retained<SCWindow>> =
                unsafe { msg_send![SCWindow::alloc(), initWithDict: &*dict] };
            if let Some(window) = window {
                if unsafe {
                    window.windowID() == identity.0
                        && window
                            .owningApplication()
                            .is_some_and(|app| app.processID() == identity.1)
                } {
                    windows.push(WindowDescription {
                        window,
                        id: identity.0,
                        pid: identity.1,
                    });
                }
            }
        }
        windows
    }))
    .unwrap_or_default()
}

struct Opened {
    slot: Slot,
    setup_us: [u64; 3],
}
unsafe impl Send for Opened {}
struct Opening {
    provisional: bool,
    window_id: u32,
    process_id: i32,
    result: Arc<Mutex<Option<Result<Opened, String>>>>,
}
fn cg_window_bounds(
    window_id: u32,
    process_id: i32,
) -> Option<objc2_core_foundation::CGRect> {
    use objc2::runtime::AnyObject;
    use objc2_core_foundation::{CFArray, CGPoint, CGRect, CGSize};
    use objc2_core_graphics::CGWindowListCreateDescriptionFromArray;
    let mut id = window_id as usize as *const std::ffi::c_void;
    let list = unsafe {
        CFArray::new(None, &mut id, 1, std::ptr::null())
            .and_then(|ids| CGWindowListCreateDescriptionFromArray(Some(&ids)))
    }?;
    let list =
        unsafe { &*(&*list as *const _ as *const NSArray<NSDictionary<NSString, AnyObject>>) };
    for entry in list {
        let Some(pid) = entry.objectForKey(ns_string!("kCGWindowOwnerPID")) else {
            continue;
        };
        if pid.downcast_ref::<NSNumber>().is_none_or(|n| n.intValue() != process_id) {
            continue;
        }
        let Some(bounds_obj) = entry.objectForKey(ns_string!("kCGWindowBounds")) else {
            continue;
        };
        let Some(bounds) = bounds_obj.downcast_ref::<NSDictionary>() else {
            continue;
        };
        let coord = |key: &NSString| {
            bounds
                .objectForKey(key)
                .and_then(|v| v.downcast_ref::<NSNumber>().map(|n| n.doubleValue()))
        };
        if let (Some(x), Some(y), Some(width), Some(height)) = (
            coord(ns_string!("X")),
            coord(ns_string!("Y")),
            coord(ns_string!("Width")),
            coord(ns_string!("Height")),
        ) {
            return Some(CGRect::new(CGPoint::new(x, y), CGSize::new(width, height)));
        }
    }
    None
}

fn display_local_source_rect(
    window_frame: objc2_core_foundation::CGRect,
    display_frame: objc2_core_foundation::CGRect,
) -> Option<objc2_core_foundation::CGRect> {
    const TOLERANCE: f64 = 1.0;
    if window_frame.size.width <= 0.0 || window_frame.size.height <= 0.0 {
        return None;
    }
    let win_min_x = window_frame.origin.x;
    let win_min_y = window_frame.origin.y;
    let win_max_x = win_min_x + window_frame.size.width;
    let win_max_y = win_min_y + window_frame.size.height;
    let disp_min_x = display_frame.origin.x;
    let disp_min_y = display_frame.origin.y;
    let disp_max_x = disp_min_x + display_frame.size.width;
    let disp_max_y = disp_min_y + display_frame.size.height;
    if win_min_x < disp_min_x - TOLERANCE
        || win_min_y < disp_min_y - TOLERANCE
        || win_max_x > disp_max_x + TOLERANCE
        || win_max_y > disp_max_y + TOLERANCE
    {
        return None;
    }
    let x = (win_min_x - disp_min_x).max(0.0);
    let y = (win_min_y - disp_min_y).max(0.0);
    let width = window_frame.size.width.min((display_frame.size.width - x).max(0.0));
    let height = window_frame.size.height.min((display_frame.size.height - y).max(0.0));
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    Some(objc2_core_foundation::CGRect::new(
        objc2_core_foundation::CGPoint::new(x, y),
        objc2_core_foundation::CGSize::new(width, height),
    ))
}

fn display_target_for_window(
    shareable: &SCShareableContent,
    window_frame: objc2_core_foundation::CGRect,
) -> Option<(Retained<SCDisplay>, u32, objc2_core_foundation::CGRect)> {
    for display in unsafe { shareable.displays() }.iter() {
        let disp_frame = unsafe { display.frame() };
        if let Some(local) = display_local_source_rect(window_frame, disp_frame) {
            let display_id = unsafe { display.displayID() };
            return Some((display, display_id, local));
        }
    }
    None
}

fn build_display_exclusion_filter(
    shareable: &SCShareableContent,
    display: &SCDisplay,
    window_id: u32,
) -> Retained<SCContentFilter> {
    let excluded: Vec<_> = unsafe { shareable.windows() }
        .iter()
        .filter(|w| unsafe { w.windowID() } != window_id)
        .collect();
    let excluded = NSArray::from_retained_slice(&excluded);
    let filter = unsafe {
        SCContentFilter::initWithDisplay_excludingWindows(
            SCContentFilter::alloc(),
            display,
            &excluded,
        )
    };
    unsafe { filter.setIncludeMenuBar(false) };
    filter
}

fn display_exclusion_filter_for_display(
    shareable: &SCShareableContent,
    display_id: u32,
    window_id: u32,
) -> Option<Retained<SCContentFilter>> {
    let display = unsafe { shareable.displays() }
        .iter()
        .find(|d| unsafe { d.displayID() } == display_id)?;
    Some(build_display_exclusion_filter(shareable, &display, window_id))
}

fn open_source(
    window: WindowDescription,
    request: PreviewSource,
    lease: Arc<StreamLease>,
    queue: DispatchRetained<DispatchQueue>,
    controls: DispatchRetained<DispatchQueue>,
    wake: Arc<Wake>,
    native: Option<(usize, usize)>,
    bootstrap: bool,
    content: Option<(u64, Content)>,
) -> Result<(Opened, Option<Bootstrap>), String> {
    let mut setup_us = [0; 3];
    let begin = Instant::now();
    let filter = unsafe {
        SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window.window)
    };
    let size = unsafe { filter.contentRect().size };
    let scale = unsafe { filter.pointPixelScale() } as f64;
    let native_dimensions = (
        (size.width * scale).ceil() as usize,
        (size.height * scale).ceil() as usize,
    );
    setup_us[0] = begin.elapsed().as_micros() as u64;
    let dimensions = capture_dimensions(&request, native.unwrap_or(native_dimensions), None);
    let bytes = capture_bytes(dimensions, request.mode.is_live());
    if dimensions.0 == 0 || dimensions.1 == 0 || bytes > 256 * 1024 * 1024 {
        return Err(format!(
            "capture memory limit: {}x{}, {} reserved bytes",
            dimensions.0, dimensions.1, bytes,
        ));
    }
    if !lease.reserve(bytes) {
        return Err("process capture memory limit".into());
    }
    let mailbox = Arc::new(Mutex::new(Mailbox {
        lifecycle: Lifecycle::Stopped,
        dimensions,
        interval: request.frame_interval,
        ..Mailbox::default()
    }));
    let config = configuration(dimensions, request.frame_interval);
    let initial = bootstrap.then(|| Bootstrap {
        mailbox: mailbox.clone(),
        wake: wake.clone(),
        filter: filter.clone(),
        config: config.clone(),
        lease: lease.clone(),
        snapshot: request.mode == CaptureMode::Snapshot,
    });
    let control = if request.mode.is_live() {
        let display_target = if request.mode == CaptureMode::Live {
            content.as_ref().and_then(|(generation, content)| {
                let bounds = cg_window_bounds(window.id, window.pid)
                    .unwrap_or_else(|| unsafe { window.window.frame() });
                let (display, display_id, source_rect) =
                    display_target_for_window(&content.shareable, bounds)?;
                let display_filter =
                    build_display_exclusion_filter(&content.shareable, &display, window.id);
                Some((display_filter, display_id, source_rect, *generation))
            })
        } else {
            None
        };
        if let Some((display_filter, display_id, source_rect, generation)) = display_target {
            let output = Output::alloc().set_ivars(OutputState {
                mailbox: mailbox.clone(),
                wake: wake.clone(),
            });
            let output: Retained<Output> = unsafe { msg_send![super(output), init] };
            let stream_config =
                display_configuration(dimensions, request.frame_interval, source_rect);
            let create_start = Instant::now();
            let stream = unsafe {
                SCStream::initWithFilter_configuration_delegate(
                    SCStream::alloc(),
                    &display_filter,
                    &stream_config,
                    Some(ProtocolObject::from_ref(&*output)),
                )
            };
            unsafe {
                stream.addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
            }
            .map_err(|e| e.to_string())?;
            setup_us[1] = create_start.elapsed().as_micros() as u64;
            {
                let mut m = mailbox.lock().unwrap();
                m.source_rect = Some(source_rect);
                m.filter_generation = generation;
            }
            lease.stream.store(true, Ordering::Release);
            LIVE_STREAMS.fetch_add(1, Ordering::AcqRel);
            Some(LiveControl::DisplayStream {
                control: Arc::new(StreamControl {
                    stream,
                    _output: output,
                    _lease: lease.clone(),
                    mailbox: mailbox.clone(),
                    wake: wake.clone(),
                    queue: controls,
                }),
                display_id,
                desired_source_rect: source_rect,
                pending_filter: None,
                needs_reopen: false,
            })
        } else {
            Some(LiveControl::SnapshotLoop(Arc::new(SnapshotLoopControl {
                filter,
                _lease: lease.clone(),
                mailbox: mailbox.clone(),
                wake: wake.clone(),
                queue: controls,
            })))
        }
    } else {
        None
    };
    let opened = Opened {
        slot: Slot {
            provisional: false,
            _lease: lease,
            request,
            native_dimensions,
            control,
            mailbox,
            frame: None,
            textures: Vec::with_capacity(3),
            dimensions,
            desired: dimensions,
        },
        setup_us,
    };
    Ok((opened, initial))
}

// Keep one last frame per source until hide/clear, without retaining its stream
// or texture-view cache. Scene admission still bounds active capture memory.
#[derive(Clone)]
struct CachedFrame {
    window_id: u32,
    process_id: i32,
    frame: Frame,
    refresh: bool,
    reusable: bool,
    priority: i32,
}
// Owner-thread texture/sample reuse only: never transfer Metal objects across
// threads. No streams or clocks survive close. Bound the shared closed-session
// cache independently of the bounded 512 MiB open-session cache.
thread_local! {
    static REUSABLE: std::cell::RefCell<Vec<CachedFrame>> = const { std::cell::RefCell::new(Vec::new()) };
}
const REUSABLE_BYTES: usize = 32 * 1024 * 1024;
const SESSION_FRAME_BYTES: usize = 512 * 1024 * 1024;
fn retain_reusable(frame: &CachedFrame) {
    // Native/oversized buffers are deliberately excluded from this small cache.
    if !frame.reusable || frame.frame.bytes > 4 * 1024 * 1024 {
        return;
    }
    REUSABLE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.retain(|f| f.window_id != frame.window_id);
        cache.push(frame.clone());
        let mut bytes: usize = cache.iter().map(|f| f.frame.bytes).sum();
        while bytes > REUSABLE_BYTES {
            bytes -= cache.remove(0).frame.bytes;
        }
    });
}
fn cache_frame(
    cache: &mut Vec<CachedFrame>,
    slot: &mut Slot,
    unavailable: &mut std::collections::HashMap<u32, String>,
) {
    let Some(frame) = slot.frame.take() else { return };
    cache.retain(|f| f.window_id != slot.request.window_id);
    cache.push(CachedFrame {
        window_id: slot.request.window_id,
        process_id: slot.request.process_id,
        frame,
        refresh: false,
        reusable: matches!(slot.request.resolution, CaptureResolution::Thumbnail { .. }),
        priority: slot.request.priority,
    });
    trim_frames(cache, unavailable);
}
fn trim_frames(
    cache: &mut Vec<CachedFrame>,
    unavailable: &mut std::collections::HashMap<u32, String>,
) {
    let mut bytes: usize = cache.iter().map(|f| f.frame.bytes).sum();
    while bytes > SESSION_FRAME_BYTES {
        let index = cache.iter().enumerate().min_by_key(|(_, f)| f.priority).unwrap().0;
        let evicted = cache.remove(index);
        bytes -= evicted.frame.bytes;
        unavailable.insert(evicted.window_id, "retained frame memory limit".into());
    }
}

pub(super) struct Captures {
    cached: Vec<CachedFrame>,
    slots: Vec<Slot>,
    opening: Vec<Opening>,
    requested: Vec<PreviewSource>,
    windows: Option<Vec<WindowDescription>>,
    content: Option<(u64, Content)>,
    shareable_generation: u64,
    bounds_checked: Instant,
    discovery: Arc<Mutex<Discovery>>,
    direct: Arc<Mutex<DirectDiscovery>>,
    direct_used: bool,
    pub(super) public_discovery_only: bool,
    queue: DispatchRetained<DispatchQueue>,
    controls: DispatchRetained<DispatchQueue>,
    wake: Arc<Wake>,
    unavailable: std::collections::HashMap<u32, String>,
    reconcile: bool,
    capacity_limit: usize,
    retired: (u64, u64),
    setup_us: [u64; 3],
    pump_us: u64,
    reused_dirty: bool,
    native_sizes: std::collections::HashMap<u32, (usize, usize)>,
}
impl Captures {
    pub fn new(owner_wake: Arc<Wake>) -> Self {
        let wake = Wake::new(move || owner_wake.notify());
        let captures = Self {
            cached: Default::default(),
            slots: Vec::with_capacity(8),
            opening: Vec::with_capacity(8),
            requested: Vec::new(),
            windows: None,
            content: None,
            shareable_generation: 0,
            bounds_checked: Instant::now(),
            discovery: Arc::default(),
            direct: Arc::default(),
            direct_used: false,
            public_discovery_only: false,
            queue: DispatchQueue::new("cgs.preview.capture", None),
            controls: DispatchQueue::new("cgs.preview.control", None),
            wake,
            unavailable: Default::default(),
            reconcile: false,
            capacity_limit: 0,
            retired: (0, 0),
            setup_us: [0; 3],
            pump_us: 0,
            reused_dirty: false,
            native_sizes: Default::default(),
        };
        captures.discover();
        captures
    }

    pub fn clear(&mut self) {
        for slot in &mut self.slots {
            cache_frame(&mut self.cached, slot, &mut self.unavailable);
        }
        for frame in &self.cached {
            retain_reusable(frame);
        }
        self.requested.clear();
        self.retire_all();
        self.opening.clear();
        self.cached.clear();
        self.windows = None;
        self.content = None;
        self.direct = Arc::default();
        self.direct_used = false;
        self.unavailable.clear();
        self.native_sizes.clear();
        self.capacity_limit = 0;
        self.reconcile = false;
    }

    fn retire_all(&mut self) {
        for s in &self.slots {
            let m = s.mailbox.lock().unwrap();
            self.retired.0 += m.sequence;
            self.retired.1 += m.replaced;
        }
        self.slots.clear();
    }

    pub fn refresh_snapshot(&mut self, window_id: u32, process_id: i32) {
        if self
            .requested
            .iter()
            .any(|p| p.window_id == window_id && p.process_id != process_id)
        {
            return;
        }
        // A completed one-shot slot may still be waiting for its retirement wake.
        if let Some(index) = self.slots.iter().position(|s| {
            s.request.window_id == window_id
                && s.request.process_id == process_id
                && s.frame.is_some()
        }) {
            let mut slot = self.slots.swap_remove(index);
            let mailbox = slot.mailbox.lock().unwrap();
            self.retired.0 += mailbox.sequence;
            self.retired.1 += mailbox.replaced;
            drop(mailbox);
            cache_frame(&mut self.cached, &mut slot, &mut self.unavailable);
        }
        let Some(frame) = self
            .cached
            .iter_mut()
            .find(|f| f.window_id == window_id && f.process_id == process_id)
        else {
            return;
        };
        frame.refresh = true;
        self.unavailable.remove(&window_id);
        self.reconcile = true;
        self.wake.notify();
    }

    pub fn refresh(&mut self) {
        self.native_sizes.clear();
        self.unavailable.clear();
        for frame in &mut self.cached {
            frame.refresh = true;
        }
        self.discover_fresh(true);
    }

    pub fn set_scene(&mut self, scene: &[Preview]) -> PreviewResult<()> {
        self.set_sources(scene.iter().map(PreviewSource::from))
    }

    pub fn set_sources(
        &mut self,
        sources: impl Iterator<Item = PreviewSource> + Clone,
    ) -> PreviewResult<()> {
        let active = sources.filter(|p| p.mode != CaptureMode::Inactive);
        // Visual edits never copy/sort the inventory, discover metadata, or pump streams.
        if active.clone().count() == self.requested.len()
            && active.clone().all(|p| self.requested.contains(&p))
        {
            return Ok(());
        }
        let identities_changed = active.clone().any(|p| {
            !self
                .requested
                .iter()
                .any(|q| p.window_id == q.window_id && p.process_id == q.process_id)
        });
        self.reconcile = true;
        self.unavailable.clear();
        self.native_sizes.retain(|id, _| active.clone().any(|p| p.window_id == *id));
        self.requested.clear();
        self.requested.extend(active);
        self.requested.sort_by_key(|p| std::cmp::Reverse(p.priority));
        // Caller-supplied WindowServer ID + owning PID also key pixel reuse.
        // Do not put an asynchronous metadata refresh on the first-pixel path.
        // The completed discovery below prunes missing/changed-owner sources.
        REUSABLE.with(|cache| {
            for frame in cache.borrow().iter().filter(|f| {
                self.requested
                    .iter()
                    .any(|p| p.window_id == f.window_id && p.process_id == f.process_id)
            }) {
                if !self.cached.iter().any(|f| f.window_id == frame.window_id)
                    && !self
                        .slots
                        .iter()
                        .any(|s| s.request.window_id == frame.window_id && s.frame.is_some())
                {
                    let mut frame = frame.clone();
                    frame.refresh = true;
                    self.reused_dirty = true;
                    self.cached.push(frame);
                }
            }
        });
        for frame in &mut self.cached {
            frame.priority = self
                .requested
                .iter()
                .find(|p| p.window_id == frame.window_id && p.process_id == frame.process_id)
                .map_or(i32::MIN, |p| p.priority);
        }
        trim_frames(&mut self.cached, &mut self.unavailable);
        self.slots.retain_mut(|s| {
            let keep = self.requested.iter().any(|p| {
                p.window_id == s.request.window_id && p.process_id == s.request.process_id
            });
            if !keep {
                let m = s.mailbox.lock().unwrap();
                self.retired.0 += m.sequence;
                self.retired.1 += m.replaced;
                drop(m);
                cache_frame(&mut self.cached, s, &mut self.unavailable);
            }
            keep
        });
        if self.windows.as_ref().is_none_or(|windows| {
            identities_changed
                && self
                    .requested
                    .iter()
                    .any(|p| !windows.iter().any(|w| w.id == p.window_id && w.pid == p.process_id))
        }) {
            self.discover();
        }
        self.pump()
    }

    pub fn update_sources(&mut self, updates: &[PreviewSource]) {
        for update in updates {
            if let Some(source) =
                self.requested.iter_mut().find(|p| p.window_id == update.window_id)
            {
                if source != update {
                    *source = *update;
                    if let Some(frame) =
                        self.cached.iter_mut().find(|f| f.window_id == update.window_id)
                    {
                        frame.priority = update.priority;
                    }
                    self.unavailable.remove(&update.window_id);
                    self.reconcile = true;
                }
            }
        }
        if self.reconcile {
            self.requested.sort_by_key(|p| std::cmp::Reverse(p.priority));
        }
    }

    fn discover(&self) { self.discover_fresh(false); }

    fn discover_fresh(&self, fresh: bool) {
        let mut discovery = self.discovery.lock().unwrap();
        let request = !discovery.pending;
        discovery.pending = true;
        drop(discovery);
        if request {
            request_inventory(Some((&self.discovery, &self.wake)), &self.requested, fresh);
        }
        if self.windows.is_none()
            && !self.requested.is_empty()
            && !matches!(self.discovery.lock().unwrap().result, Some(Ok(_)))
            && !self.public_discovery_only
            && direct_discovery_supported()
        {
            let mut direct = self.direct.lock().unwrap();
            if !direct.started {
                direct.started = true;
                drop(direct);
                let result = self.direct.clone();
                let requested: Vec<_> =
                    self.requested.iter().map(|p| (p.window_id, p.process_id)).collect();
                let wake = self.wake.clone();
                DispatchQueue::global_queue(dispatch2::GlobalQueueIdentifier::QualityOfService(
                    dispatch2::DispatchQoS::UserInitiated,
                ))
                .exec_async(move || {
                    let windows = objc2::rc::autoreleasepool(|_| direct_windows(&requested));
                    result.lock().unwrap().result = Some(windows);
                    wake.notify();
                });
            }
        }
    }

    pub fn pump(&mut self) -> PreviewResult<()> {
        let pump_start = Instant::now();
        if let Some(windows) = self.direct.lock().unwrap().result.take() {
            if self.windows.is_none() && !windows.is_empty() {
                self.windows = Some(windows);
                self.direct_used = true;
                self.reconcile = true;
            }
        }
        let mut i = 0;
        while i < self.opening.len() {
            let result = self.opening[i].result.lock().unwrap().take();
            let Some(result) = result else {
                i += 1;
                continue;
            };
            let opening = self.opening.swap_remove(i);
            let requested = self.requested.iter().any(|source| {
                source.window_id == opening.window_id && source.process_id == opening.process_id
            });
            if requested {
                match result {
                    Ok(mut opened) => {
                        // Accept identity-valid initial pixels even if zoom changed
                        // their requested quality. Reconciliation upgrades the slot.
                        opened.slot.provisional = opening.provisional;
                        for (value, sample) in self.setup_us.iter_mut().zip(opened.setup_us) {
                            *value = (*value).max(sample);
                        }
                        self.slots.push(opened.slot);
                    }
                    Err(error) if !opening.provisional || self.direct_used => {
                        self.unavailable.insert(opening.window_id, error);
                    }
                    Err(_) => {}
                }
            }
            self.reconcile = true;
        }
        self.slots.retain(|slot| {
            let mailbox = slot.mailbox.lock().unwrap();
            if mailbox.lifecycle == Lifecycle::Failed {
                if slot.provisional && !self.direct_used && slot.frame.is_none() {
                    // Retry with the authoritative description after a failed
                    // first capture. A successful preview stays cached.
                    self.retired.0 += mailbox.sequence;
                    self.retired.1 += mailbox.replaced;
                    self.reconcile = true;
                    return false;
                }
                self.unavailable.entry(slot.request.window_id).or_insert_with(|| {
                    match &mailbox.status {
                        SourceStatus::Failed(message) => message.clone(),
                        _ => "capture failed".into(),
                    }
                });
                self.reconcile = true;
            }
            true
        });
        if self.capacity_limit != 0
            && self.slots.len() + self.opening.len() < 8
            && STREAMS.load(Ordering::Acquire) < self.capacity_limit
        {
            self.reconcile = true;
        }
        if let Some(result) = self.discovery.lock().unwrap().result.take() {
            let content = result.map_err(PreviewError::Capture)?;
            let valid = |id, pid| content.contains(id, pid);
            if std::mem::take(&mut self.direct_used) {
                // Keep identity-validated requests in flight. Discarding
                // them here starts a second screenshot while the first
                // still occupies WindowServer's capture queue.
                self.opening.retain(|s| valid(s.window_id, s.process_id));
                self.slots.retain(|s| valid(s.request.window_id, s.request.process_id));
            }
            self.unavailable.clear();
            let cached_count = self.cached.len();
            self.cached.retain(|f| valid(f.window_id, f.process_id));
            self.reused_dirty |= self.cached.len() != cached_count;
            REUSABLE.with(|cache| cache.borrow_mut().retain(|f| valid(f.window_id, f.process_id)));
            self.windows = Some(
                self.requested
                    .iter()
                    .filter_map(|source| content.windows.get(&source.window_id))
                    .cloned()
                    .collect(),
            );
            self.shareable_generation = self.shareable_generation.wrapping_add(1).max(1);
            self.content = Some((self.shareable_generation, content));
            self.reconcile = true;
        }
        if self.bounds_checked.elapsed() >= Duration::from_millis(100)
            && self
                .slots
                .iter()
                .any(|s| matches!(s.control, Some(LiveControl::DisplayStream { .. })))
        {
            self.sync_display_stream_bounds();
        }
        if self.reconcile && self.windows.is_some() {
            self.sync_display_stream_bounds();
            self.reconcile()?;
            self.reconcile = false;
        }
        for slot in &mut self.slots {
            let start = Instant::now();
            let previous = slot.dimensions;
            slot.drive();
            if previous != slot.dimensions {
                self.reconcile = true;
                self.wake.notify();
            }
            self.setup_us[2] = self.setup_us[2].max(start.elapsed().as_micros() as u64);
        }
        self.pump_us = self.pump_us.max(pump_start.elapsed().as_micros() as u64);
        Ok(())
    }

    fn sync_display_stream_bounds(&mut self) {
        self.bounds_checked = Instant::now();
        let Some((generation, content)) = &self.content else {
            return;
        };
        let generation = *generation;
        for slot in &mut self.slots {
            let Some(LiveControl::DisplayStream {
                display_id,
                desired_source_rect,
                pending_filter,
                needs_reopen,
                ..
            }) = &mut slot.control
            else {
                continue;
            };
            let current_filter_gen = slot.mailbox.lock().unwrap().filter_generation;
            if current_filter_gen != generation
                && pending_filter.as_ref().is_none_or(|(g, _)| *g != generation)
            {
                if let Some(filter) = display_exclusion_filter_for_display(
                    &content.shareable,
                    *display_id,
                    slot.request.window_id,
                ) {
                    *pending_filter = Some((generation, filter));
                } else {
                    *needs_reopen = true;
                    self.reconcile = true;
                    continue;
                }
            }
            let Some(bounds) = cg_window_bounds(slot.request.window_id, slot.request.process_id)
            else {
                continue;
            };
            match display_target_for_window(&content.shareable, bounds) {
                Some((_, target_display, local_rect)) if target_display == *display_id => {
                    if !rect_close(*desired_source_rect, local_rect) {
                        *desired_source_rect = local_rect;
                    }
                }
                _ => {
                    *needs_reopen = true;
                    self.reconcile = true;
                }
            }
        }
    }

    fn reconcile(&mut self) -> PreviewResult<()> {
        self.capacity_limit = 0;
        let windows = self.windows.as_ref().unwrap();
        // Admission counts hosted capture surfaces. Frames retired into the cache
        // are limited separately by SESSION_FRAME_BYTES.
        let mut budget = 256usize * 1024 * 1024;
        let mut desired = Vec::with_capacity(8);
        let pending = self
            .requested
            .iter()
            .filter(|p| p.mode == CaptureMode::Snapshot)
            .chain(self.requested.iter().filter(|p| p.mode.is_live()).skip(6))
            .any(|p| self.needs_sample(p) && !self.unavailable.contains_key(&p.window_id));
        let live_limit = if pending {
            // Reserve most of the cold pool for first frames. Preserve
            // established live capacity when a later scene adds snapshots.
            self.slots.iter().filter(|slot| slot.control.is_some()).count().clamp(2, 6)
        } else {
            8
        };
        let discovery_pending = self.discovery.lock().unwrap().pending;
        let foreground_ready = self
            .requested
            .iter()
            .filter(|p| p.mode.is_live())
            .take(live_limit)
            .all(|p| {
                // A usable foreground frame is sufficient. Waiting for its
                // quality upgrade can starve cards with no pixels at all.
                self.source_frame(p).is_some()
                    || self.unavailable.contains_key(&p.window_id)
                    || (!discovery_pending
                        && !windows.iter().any(|w| w.id == p.window_id && w.pid == p.process_id))
            });
        let mut live_index = 0;
        for requested in &self.requested {
            if self.unavailable.contains_key(&requested.window_id) {
                continue;
            }
            let mut request = requested.clone();
            if request.mode.is_live() {
                live_index += 1;
            }
            if request.mode == CaptureMode::Snapshot || live_index > live_limit {
                if !foreground_ready || !self.needs_sample(&request) {
                    continue;
                }
                request.mode = CaptureMode::Snapshot;
            }
            if desired.len() == 8 {
                break;
            }
            // Get initial pixels without waiting for SCStream construction. Once
            // imported, this one-shot slot is upgraded to Live using its cached
            // frame, so stream startup cannot delay the first presentation.
            if request.mode.is_live() && self.source_frame(&request).is_none() {
                request.mode = CaptureMode::Snapshot;
            }
            let request = &request;
            let window = windows
                .iter()
                .find(|w| w.id == request.window_id && w.pid == request.process_id);
            let Some(window) = window else {
                if !discovery_pending {
                    self.unavailable
                        .insert(request.window_id, "window unavailable or owner changed".into());
                }
                continue;
            };
            let has_display_target = request.mode == CaptureMode::Live
                && self.content.as_ref().is_some_and(|(_, content)| {
                    let bounds = cg_window_bounds(window.id, window.pid)
                        .unwrap_or_else(|| unsafe { window.window.frame() });
                    display_target_for_window(&content.shareable, bounds).is_some()
                });
            let want_kind = desired_live_kind(request.mode, has_display_target);
            if !self.slots.iter().any(|s| {
                s.request.window_id == request.window_id
                    && s.request.process_id == request.process_id
                    && match want_kind {
                        DesiredLiveKind::None => true,
                        DesiredLiveKind::DisplayStream => matches!(
                            s.control,
                            Some(LiveControl::DisplayStream { needs_reopen: false, .. })
                        ) || (s.control.is_none() && s.frame.is_none()),
                        DesiredLiveKind::SnapshotLoop => matches!(
                            s.control,
                            Some(LiveControl::SnapshotLoop(_))
                        ) || (s.control.is_none() && s.frame.is_none()),
                    }
            }) {
                if self
                    .opening
                    .iter()
                    .any(|s| s.window_id == request.window_id && s.process_id == request.process_id)
                {
                    continue;
                }
                let speculative = requested.mode == CaptureMode::Snapshot && requested.priority < 0;
                let limit = if speculative { 14 } else { 16 };
                if self.slots.len() + self.opening.len() >= 8 {
                    self.capacity_limit = self.capacity_limit.max(limit);
                    continue;
                }
                let Some(lease) = StreamLease::acquire(speculative) else {
                    self.capacity_limit = self.capacity_limit.max(limit);
                    continue;
                };
                let result = Arc::new(Mutex::new(None));
                self.opening.push(Opening {
                    provisional: self.direct_used,
                    window_id: request.window_id,
                    process_id: request.process_id,
                    result: result.clone(),
                });
                let window = window.clone();
                let request = request.clone();
                let native = self.native_sizes.get(&request.window_id).copied();
                let bootstrap =
                    request.mode == CaptureMode::Snapshot || self.needs_sample(&request);
                let content = self.content.clone();
                let wake = self.wake.clone();
                let queue = self.queue.clone();
                let controls = self.controls.clone();
                dispatch2::DispatchQueue::global_queue(
                    dispatch2::GlobalQueueIdentifier::QualityOfService(
                        dispatch2::DispatchQoS::UserInitiated,
                    ),
                )
                .exec_async(move || {
                    objc2::rc::autoreleasepool(|_| {
                        let opened = open_source(
                            window,
                            request,
                            lease,
                            queue,
                            controls,
                            wake.clone(),
                            native,
                            bootstrap,
                            content,
                        );
                        match opened {
                            Ok((opened, initial)) => {
                                // The first sample can now reach the owner on its first wake.
                                *result.lock().unwrap() = Some(Ok(opened));
                                if let Some(initial) = initial {
                                    initial.run();
                                }
                            }
                            Err(error) => *result.lock().unwrap() = Some(Err(error)),
                        }
                        wake.notify();
                    });
                });
                continue;
            }
            let slot = self
                .slots
                .iter()
                .find(|s| s.request.window_id == request.window_id && s.request.process_id == request.process_id)
                .unwrap();
            let dimensions = capture_dimensions(
                request,
                self.native_sizes.get(&request.window_id).copied().unwrap_or(slot.native_dimensions),
                Some((slot.dimensions, slot.request.priority)),
            );
            let bytes = slot.reservation(dimensions);
            if dimensions.0 == 0 || dimensions.1 == 0 || bytes > 256 * 1024 * 1024 {
                self.unavailable.insert(request.window_id, "capture memory limit".into());
                continue;
            }
            if bytes > budget {
                if request.mode.is_live() {
                    self.unavailable
                        .insert(request.window_id, "active capture memory limit".into());
                }
                continue;
            }
            budget -= bytes;
            desired.push((request.clone(), dimensions));
            self.unavailable.remove(&request.window_id);
        }
        if self.capacity_limit != 0 {
            let mut waiters = WAITERS.lock().unwrap();
            let weak = Arc::downgrade(&self.wake);
            if !waiters.iter().any(|w| w.ptr_eq(&weak)) {
                waiters.push(weak);
            }
        }
        // Retire rejected old sources before allocating replacement streams.
        self.slots.retain_mut(|s| {
            let m = s.mailbox.lock().unwrap();
            let keep = m.lifecycle != Lifecycle::Failed
                && desired.iter().any(|(p, _)| {
                    p.window_id == s.request.window_id && p.process_id == s.request.process_id
                });
            if !keep {
                self.retired.0 += m.sequence;
                self.retired.1 += m.replaced;
                drop(m);
                if windows
                    .iter()
                    .any(|w| w.id == s.request.window_id && w.pid == s.request.process_id)
                {
                    cache_frame(&mut self.cached, s, &mut self.unavailable);
                }
            }
            keep
        });
        for (request, dimensions) in desired {
            if let Some(slot) =
                self.slots.iter_mut().find(|s| s.request.window_id == request.window_id)
            {
                if slot._lease.reserve(slot.reservation(dimensions)) {
                    slot.request = request;
                    slot.desired = dimensions;
                } else {
                    self.unavailable
                        .insert(request.window_id, "process capture memory limit".into());
                }
                continue;
            }
        }
        Ok(())
    }

    /// All canvases share this mailbox drain. Display/geometry wakes alone do
    /// not revisit stream control or acquire every source's mailbox mutex.
    pub fn update(&mut self, gpu: &mut Gpu, scene: &[Preview]) -> PreviewResult<bool> {
        self.update_inner(Some(gpu), scene)
    }

    pub fn update_surfaces(&mut self) -> PreviewResult<()> {
        self.update_inner(None, &[]).map(|_| ())
    }

    fn update_inner(&mut self, gpu: Option<&mut Gpu>, scene: &[Preview]) -> PreviewResult<bool> {
        if !self.wake.pending.swap(false, Ordering::AcqRel) && !self.reconcile {
            return Ok(false);
        }
        self.pump()?;
        self.import(gpu, scene)
    }

    fn import(&mut self, gpu: Option<&mut Gpu>, scene: &[Preview]) -> PreviewResult<bool> {
        let mut changed = std::mem::take(&mut self.reused_dirty);
        for slot in &mut self.slots {
            let sample = slot.mailbox.lock().unwrap().latest.take();
            let Some(sample) = sample else {
                continue;
            };
            let image = unsafe { sample.0.image_buffer() }
                .ok_or_else(|| PreviewError::Capture("missing image".into()))?;
            let surface: CFRetained<objc2_io_surface::IOSurfaceRef> =
                CVPixelBufferGetIOSurface(Some(&image))
                    .ok_or_else(|| PreviewError::Capture("frame is not IOSurface-backed".into()))?;
            let texture = OnceCell::new();
            if let Some(gpu) = gpu.as_ref() {
                let id = surface.id();
                let imported = if let Some((_, texture)) = slot.textures.iter().find(|(key, _)| *key == id) {
                    texture.clone()
                } else {
                    let imported = import_texture(&gpu.device, &image, &surface)?;
                    if slot.textures.len() == 3 {
                        slot.textures.remove(0);
                    }
                    slot.textures.push((id, imported.clone()));
                    imported
                };
                let _ = texture.set(imported);
            }
            let bytes =
                CVPixelBufferGetBytesPerRow(&image).saturating_mul(CVPixelBufferGetHeight(&image));
            let fallback_dimensions = match slot.request.resolution {
                CaptureResolution::Exact { width, height } => (width, height),
                _ => slot.native_dimensions,
            };
            let exact_snapshot = !matches!(slot.control, Some(LiveControl::DisplayStream { .. }))
                && matches!(slot.request.resolution, CaptureResolution::Exact { .. });
            let (uv, native_size) = content_geometry(
                &sample.0,
                CVPixelBufferGetWidth(&image),
                CVPixelBufferGetHeight(&image),
                fallback_dimensions,
                exact_snapshot.then_some(&*image),
            );
            if slot.request.resolution == CaptureResolution::Native {
                if let Some(size) = native_size {
                    if size != slot.desired {
                        self.native_sizes.insert(slot.request.window_id, size);
                        self.reconcile = true;
                        self.wake.notify();
                    }
                }
            }
            let display_time = display_time(&sample.0);
            if display_time > 0. {
                slot.mailbox.lock().unwrap().capture_to_gpu_us =
                    ((CVGetCurrentHostTime() as f64 / CVGetHostClockFrequency() - display_time)
                        .max(0.)
                        * 1e6) as u64;
            }
            let first = slot.frame.is_none();
            self.cached.retain(|f| f.window_id != slot.request.window_id);
            slot.frame = Some(Frame {
                dimensions: (CVPixelBufferGetWidth(&image), CVPixelBufferGetHeight(&image)),
                native_pixel_size: native_size,
                texture: Rc::new(texture),
                sample: Arc::new(sample),
                bytes,
                uv,
                sequence: FRAME_SEQUENCE.fetch_add(1, Ordering::Relaxed),
                display_time,
                received: Instant::now(),
            });
            changed |= scene.iter().any(|p| {
                p.window_id == slot.request.window_id
                    && p.process_id == slot.request.process_id
                    && p.opacity > 0.
            });
            if first || slot.request.mode == CaptureMode::Snapshot {
                self.reconcile = true;
                self.wake.notify();
            }
            if slot.request.mode != CaptureMode::Snapshot {
                slot.drive();
            }
        }
        Ok(changed)
    }

    fn needs_sample(&self, p: &PreviewSource) -> bool {
        self.source_frame(p).is_none_or(|frame| match p.resolution {
            CaptureResolution::Native => false,
            CaptureResolution::Exact { width, height } => frame.dimensions != (width, height),
            CaptureResolution::Thumbnail { width, height } => {
                width as f64 > frame.dimensions.0 as f64 * 1.125
                    || height as f64 > frame.dimensions.1 as f64 * 1.125
            }
        }) || self
            .cached
            .iter()
            .any(|f| f.window_id == p.window_id && f.process_id == p.process_id && f.refresh)
    }

    pub fn captured_frame(&self, window_id: u32) -> Option<(i32, Frame)> {
        let source = self.requested.iter().find(|p| p.window_id == window_id)?;
        Some((source.process_id, self.source_frame(source)?.clone()))
    }

    pub fn reuse_frame(&mut self, window_id: u32, process_id: i32, frame: &Frame) -> bool {
        let newer = |old: &Frame| {
            if frame.display_time > 0. && old.display_time > 0. {
                frame.display_time > old.display_time
            } else {
                frame.received > old.received
            }
        };
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|s| s.request.window_id == window_id && s.request.process_id == process_id)
        {
            if let Some(current) = &slot.frame {
                if !newer(current) {
                    return false;
                }
                slot.frame = Some(frame.clone());
                self.reconcile = true;
                self.reused_dirty = true;
                return true;
            }
        }
        if self
            .cached
            .iter()
            .any(|f| f.window_id == window_id && f.process_id == process_id && !newer(&f.frame))
        {
            return false;
        }
        self.cached.retain(|f| f.window_id != window_id);
        self.cached.push(CachedFrame {
            window_id,
            process_id,
            frame: frame.clone(),
            refresh: true,
            reusable: false,
            priority: self
                .requested
                .iter()
                .find(|p| p.window_id == window_id && p.process_id == process_id)
                .map_or(i32::MAX, |p| p.priority),
        });
        trim_frames(&mut self.cached, &mut self.unavailable);
        self.reconcile = true;
        self.reused_dirty = true;
        true
    }

    pub fn frame(&self, p: &Preview) -> Option<&Frame> {
        self.source_frame(&PreviewSource::from(p))
    }

    fn source_frame(&self, p: &PreviewSource) -> Option<&Frame> {
        if p.mode == CaptureMode::Inactive {
            return None;
        }
        self.slots
            .iter()
            .find(|s| s.request.window_id == p.window_id && s.request.process_id == p.process_id)
            .and_then(|s| s.frame.as_ref())
            .or_else(|| {
                self.cached
                    .iter()
                    .find(|f| f.window_id == p.window_id && f.process_id == p.process_id)
                    .map(|f| &f.frame)
            })
    }

    pub fn stats(&self, s: &mut PreviewStats) {
        s.reusable_frame_bytes =
            REUSABLE.with(|cache| cache.borrow().iter().map(|f| f.frame.bytes).sum());
        s.latest_frame_bytes += self.cached.iter().map(|f| f.frame.bytes).sum::<usize>();
        s.max_capture_pump_us = self.pump_us;
        s.max_filter_us = self.setup_us[0];
        s.max_stream_create_us = self.setup_us[1];
        s.max_stream_start_us = self.setup_us[2];
        s.process_capture_jobs = STREAMS.load(Ordering::Acquire);
        s.process_streams = LIVE_STREAMS.load(Ordering::Acquire);
        s.captured_frames += self.retired.0;
        s.replaced_frames += self.retired.1;
        s.streams = self
            .slots
            .iter()
            .filter(|s| {
                s.control.is_some() && s.mailbox.lock().unwrap().lifecycle != Lifecycle::Stopped
            })
            .count();
        for slot in &self.slots {
            let m = slot.mailbox.lock().unwrap();
            s.captured_frames += m.sequence;
            s.replaced_frames += m.replaced;
            s.latest_frame_bytes += slot.frame.as_ref().map_or(0, |f| f.bytes);
            s.reserved_capture_bytes += slot.reservation(slot.desired);
            s.last_capture_to_gpu_us = s.last_capture_to_gpu_us.max(m.capture_to_gpu_us);
            s.first_frame_us = s.first_frame_us.max(m.first_frame_us);
            s.last_callback_us = s.last_callback_us.max(m.last_callback_us);
        }
    }

    pub fn status(&self, id: u32) -> Option<SourceStatus> {
        if let Some(reason) = self.unavailable.get(&id) {
            return Some(SourceStatus::Failed(reason.clone()));
        }
        let Some(slot) = self.slots.iter().find(|s| s.request.window_id == id) else {
            if let Some(frame) = self.cached.iter().find(|f| f.window_id == id) {
                return Some(SourceStatus::Complete {
                    age: frame.frame.received.elapsed(),
                });
            }
            return self
                .requested
                .iter()
                .any(|p| p.window_id == id)
                .then_some(SourceStatus::Starting);
        };
        let m = slot.mailbox.lock().unwrap();
        Some(match &m.status {
            SourceStatus::Complete { .. } => {
                SourceStatus::Complete { age: m.last.unwrap().elapsed() }
            }
            SourceStatus::Idle { .. } => SourceStatus::Idle {
                age: m.last.map(|t| t.elapsed()),
            },
            s => s.clone(),
        })
    }
}
static CLEAR: std::sync::LazyLock<CFRetained<objc2_core_graphics::CGColor>> =
    std::sync::LazyLock::new(|| objc2_core_graphics::CGColor::new_generic_rgb(0., 0., 0., 0.));
fn capture_bytes((width, height): (usize, usize), stream: bool) -> usize {
    // A screenshot returns one IOSurface. A stream also retains its queue,
    // bootstrap frame, in-flight samples and texture views.
    width
        .checked_mul(4)
        .and_then(|n| n.checked_add(63))
        .map(|n| n / 64 * 64)
        .and_then(|n| n.checked_mul(height))
        .and_then(|n| n.checked_mul(if stream { 8 } else { 1 }))
        .unwrap_or(usize::MAX)
}
fn capture_dimensions(
    request: &PreviewSource,
    native: (usize, usize),
    previous: Option<((usize, usize), i32)>,
) -> (usize, usize) {
    let dimensions = match request.resolution {
        CaptureResolution::Native => native,
        CaptureResolution::Exact { width, height }
        | CaptureResolution::Thumbnail { width, height } => (width, height),
    };
    if let Some((previous, priority)) = previous
        && matches!(request.resolution, CaptureResolution::Thumbnail { .. })
        && request.priority <= priority
        && dimensions.0 as f64 <= previous.0 as f64 * 1.125
        && dimensions.1 as f64 <= previous.1 as f64 * 1.125
        && dimensions.0 as f64 >= previous.0 as f64 * 0.6
        && dimensions.1 as f64 >= previous.1 as f64 * 0.6
        && ((dimensions.0 as f64 / dimensions.1 as f64)
            / (previous.0 as f64 / previous.1 as f64)
            - 1.)
            .abs()
            < 0.02
    {
        previous
    } else {
        dimensions
    }
}

#[cfg(test)]
mod exact_capture_tests {
    use super::*;

    fn source(resolution: CaptureResolution) -> PreviewSource {
        PreviewSource {
            window_id: 1,
            process_id: 1,
            mode: CaptureMode::Live,
            resolution,
            priority: 1,
            frame_interval: Duration::from_millis(16),
        }
    }

    #[test]
    fn exact_capture_admission_uses_requested_extent_instead_of_filter_extent() {
        let old = source(CaptureResolution::Exact { width: 2560, height: 1410 });
        let target = source(CaptureResolution::Exact { width: 5120, height: 1410 });
        let filter_extent = (5120, 2818);
        assert!(capture_bytes(filter_extent, true) > 256 * 1024 * 1024);
        assert_eq!(capture_dimensions(&old, filter_extent, None), (2560, 1410));
        assert_eq!(capture_dimensions(&target, filter_extent, None), (5120, 1410));
        assert_eq!(capture_bytes((2560, 1410), true), 115_507_200);
        assert_eq!(capture_bytes((5120, 1410), true), 231_014_400);
    }

    #[test]
    fn exact_capture_can_bootstrap_three_retina_tiles_with_a_live_stream() {
        let size = (3840, 2098);
        let stream = capture_bytes(size, true);
        let snapshot = capture_bytes(size, false);
        let lease = StreamLease::acquire(false).unwrap();
        assert!(lease.reserve(stream));
        let second_stream = StreamLease::acquire(false).unwrap();
        assert!(second_stream.reserve(capture_bytes((2560, 1600), true)));
        let screenshots: Vec<_> = (0..3).map(|_| StreamLease::acquire(false).unwrap()).collect();
        for screenshot in &screenshots {
            assert!(screenshot.reserve(snapshot));
        }
        assert!(snapshot * 3 <= 256 * 1024 * 1024);
        assert_eq!(stream, snapshot * 8);
    }

    #[test]
    fn exact_capture_small_resize_updates_output_without_thumbnail_hysteresis() {
        let exact = source(CaptureResolution::Exact { width: 2020, height: 2020 });
        let thumbnail = source(CaptureResolution::Thumbnail { width: 2020, height: 2020 });
        let previous = Some(((2000, 2000), 1));
        assert_eq!(capture_dimensions(&exact, (8000, 8000), previous), (2020, 2020));
        assert_eq!(capture_dimensions(&thumbnail, (8000, 8000), previous), (2000, 2000));
    }

    #[test]
    fn exact_capture_rejects_zero_extent_sources() {
        for resolution in [
            CaptureResolution::Exact { width: 0, height: 1 },
            CaptureResolution::Exact { width: 1, height: 0 },
        ] {
            assert!(!super::super::valid_sources(&[source(resolution)]));
        }
        assert!(super::super::valid_sources(&[source(CaptureResolution::Exact {
            width: 1,
            height: 1,
        })]));
    }

    #[test]
    fn exact_snapshot_samples_only_painted_pixels_when_aspect_fit_leaves_padding() {
        let (width, height, stride) = (16, 16, 72);
        for (painted_width, painted_height, expected) in [
            (16, 8, Some([0., 0., 1., 0.5])),
            (12, 16, Some([0., 0., 0.75, 1.])),
            (16, 16, None),
            (12, 8, None),
        ] {
            let mut bytes = vec![0; stride * height];
            for row in bytes.chunks_exact_mut(stride).take(painted_height) {
                row[..painted_width * 4].fill(255);
            }
            assert_eq!(padded_snapshot_uv(&bytes, stride, width, height), expected);
        }
    }

    #[test]
    fn exact_snapshot_keeps_fallback_when_transparency_has_no_consistent_edge() {
        let (width, height, stride) = (16, 16, 64);
        let mut bytes = vec![255; stride * height];
        for (y, row) in bytes.chunks_exact_mut(stride).enumerate() {
            row[4 * y..].fill(0);
        }
        assert_eq!(padded_snapshot_uv(&bytes, stride, width, height), None);
    }

    #[test]
    fn exact_capture_display_local_source_rect_requires_window_inside_display() {
        use objc2_core_foundation::{CGPoint, CGRect, CGSize};
        let primary = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1920., 1080.));
        let secondary = CGRect::new(CGPoint::new(416., 1080.), CGSize::new(1800., 1169.));

        assert_eq!(
            display_local_source_rect(
                CGRect::new(CGPoint::new(0., 31.), CGSize::new(960., 1049.)),
                primary,
            ),
            Some(CGRect::new(CGPoint::new(0., 31.), CGSize::new(960., 1049.)))
        );
        assert_eq!(
            display_local_source_rect(
                CGRect::new(CGPoint::new(516., 1120.), CGSize::new(900., 1000.)),
                secondary,
            ),
            Some(CGRect::new(CGPoint::new(100., 40.), CGSize::new(900., 1000.)))
        );
        // 1pt rounding overhang clamps cleanly to the display bounds.
        assert_eq!(
            display_local_source_rect(
                CGRect::new(CGPoint::new(-0.5, 31.), CGSize::new(1920., 1049.)),
                primary,
            ),
            Some(CGRect::new(CGPoint::new(0., 31.), CGSize::new(1920., 1049.)))
        );
        // Partially offscreen or parked windows fall back to snapshot loop.
        assert_eq!(
            display_local_source_rect(
                CGRect::new(CGPoint::new(-100., 31.), CGSize::new(960., 1049.)),
                primary,
            ),
            None
        );
        assert_eq!(
            display_local_source_rect(
                CGRect::new(CGPoint::new(1919., 31.), CGSize::new(960., 1049.)),
                primary,
            ),
            None
        );
    }

    #[test]
    fn exact_capture_live_kind_avoids_desktop_independent_streams() {
        assert_eq!(desired_live_kind(CaptureMode::Live, true), DesiredLiveKind::DisplayStream);
        assert_eq!(desired_live_kind(CaptureMode::Live, false), DesiredLiveKind::SnapshotLoop);
        assert_eq!(desired_live_kind(CaptureMode::LiveMoving, true), DesiredLiveKind::SnapshotLoop);
        assert_eq!(desired_live_kind(CaptureMode::LiveMoving, false), DesiredLiveKind::SnapshotLoop);
        assert_eq!(desired_live_kind(CaptureMode::Snapshot, true), DesiredLiveKind::None);
        assert_eq!(desired_live_kind(CaptureMode::Inactive, true), DesiredLiveKind::None);
    }
}
fn display_configuration(
    (width, height): (usize, usize),
    interval: Duration,
    source_rect: objc2_core_foundation::CGRect,
) -> Retained<SCStreamConfiguration> {
    let config = configuration((width, height), interval);
    unsafe {
        config.setSourceRect(source_rect);
        config.setIgnoreShadowsDisplay(true);
    }
    config
}
fn configuration(
    (width, height): (usize, usize),
    interval: Duration,
) -> Retained<SCStreamConfiguration> {
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth(width);
        config.setHeight(height);
        config.setPixelFormat(kCVPixelFormatType_32BGRA);
        config.setQueueDepth(3);
        config.setMinimumFrameInterval(CMTime {
            value: interval.as_nanos().min(i64::MAX as u128) as i64,
            timescale: 1_000_000_000,
            flags: objc2_core_media::CMTimeFlags::Valid,
            epoch: 0,
        });
        config.setBackgroundColor(&CLEAR);
        config.setColorSpaceName(objc2_core_graphics::kCGColorSpaceSRGB);
        config.setShowsCursor(false);
        config.setCapturesAudio(false);
        config.setIgnoreShadowsSingleWindow(true);
        config.setIgnoreGlobalClipSingleWindow(true);
        config.setScalesToFit(true);
        config.setPreservesAspectRatio(true);
    }
    config
}

fn content_geometry(
    sample: &CMSampleBuffer,
    width: usize,
    height: usize,
    native: (usize, usize),
    snapshot: Option<&CVPixelBuffer>,
) -> ([f32; 4], Option<(usize, usize)>) {
    let fallback = || {
        if let Some(uv) = snapshot.and_then(|image| snapshot_content_uv(image, width, height)) {
            return (uv, None);
        }
        if native.0 > 0 && native.1 > 0 {
            let fit = (width as f64 / native.0 as f64).min(height as f64 / native.1 as f64);
            (
                [
                    0.,
                    0.,
                    (native.0 as f64 * fit / width as f64) as f32,
                    (native.1 as f64 * fit / height as f64) as f32,
                ],
                None,
            )
        } else {
            ([0., 0., 1., 1.], None)
        }
    };
    unsafe {
        let Some(a) = sample.sample_attachments_array(false) else {
            return fallback();
        };
        if a.count() == 0 {
            return fallback();
        }
        let dict = &*a.value_at_index(0).cast::<CFDictionary>();
        let raw =
            dict.value((SCStreamFrameInfoContentRect as *const objc2_foundation::NSString).cast());
        let mut rect = objc2_core_foundation::CGRect::ZERO;
        if raw.is_null()
            || !objc2_core_graphics::CGRectMakeWithDictionaryRepresentation(
                Some(&*raw.cast::<CFDictionary>()),
                &mut rect,
            )
        {
            return fallback();
        }
        let raw_scale =
            dict.value((SCStreamFrameInfoScaleFactor as *const objc2_foundation::NSString).cast());
        let scale = if raw_scale.is_null() {
            1.
        } else {
            (&*raw_scale.cast::<NSNumber>()).doubleValue()
        };
        if !scale.is_finite() || scale <= 0. {
            return fallback();
        }
        let x = (rect.origin.x * scale / width as f64).clamp(0., 1.) as f32;
        let y = (rect.origin.y * scale / height as f64).clamp(0., 1.) as f32;
        let right = (rect.max().x * scale / width as f64).clamp(x as f64, 1.) as f32;
        let bottom = (rect.max().y * scale / height as f64).clamp(y as f64, 1.) as f32;
        let raw_content_scale =
            dict.value((SCStreamFrameInfoContentScale as *const objc2_foundation::NSString).cast());
        let content_scale = if raw_content_scale.is_null() {
            0.
        } else {
            (&*raw_content_scale.cast::<NSNumber>()).doubleValue()
        };
        let native = if content_scale.is_finite()
            && content_scale > 0.
            && rect.size.width > 0.
            && rect.size.height > 0.
        {
            Some((
                (rect.size.width * scale / content_scale).round() as usize,
                (rect.size.height * scale / content_scale).round() as usize,
            ))
        } else {
            None
        };
        ([x, y, right - x, bottom - y], native)
    }
}

fn snapshot_content_uv(image: &CVPixelBuffer, width: usize, height: usize) -> Option<[f32; 4]> {
    let stride = CVPixelBufferGetBytesPerRow(image);
    let len = stride.checked_mul(height)?;
    let flags = CVPixelBufferLockFlags::ReadOnly;
    if len > isize::MAX as usize || len > CVPixelBufferGetDataSize(image)
        || unsafe { CVPixelBufferLockBaseAddress(image, flags) } != 0
    {
        return None;
    }
    let base = CVPixelBufferGetBaseAddress(image).cast::<u8>();
    let uv = (!base.is_null()).then(|| {
        // Core Video keeps the packed BGRA rows readable for the duration of the lock.
        let bytes = unsafe { std::slice::from_raw_parts(base, len) };
        padded_snapshot_uv(bytes, stride, width, height)
    }).flatten();
    unsafe { CVPixelBufferUnlockBaseAddress(image, flags) };
    uv
}

fn padded_snapshot_uv(bytes: &[u8], stride: usize, width: usize, height: usize) -> Option<[f32; 4]> {
    if width < 4 || height < 4 || width > stride / 4 || height > bytes.len() / stride {
        return None;
    }
    let alpha = |x, y| bytes[y * stride + x * 4 + 3];
    let painted_width = padded_extent(width, height, alpha);
    let painted_height = padded_extent(height, width, |y, x| alpha(x, y));
    match (painted_width, painted_height) {
        (Some(w), None) => Some([0., 0., w as f32 / width as f32, 1.]),
        (None, Some(h)) => Some([0., 0., 1., h as f32 / height as f32]),
        _ => None,
    }
}

fn padded_extent(length: usize, across: usize, alpha: impl Fn(usize, usize) -> u8) -> Option<usize> {
    // ScreenCaptureKit anchors aspect-fit content at the top left and pads one axis.
    let edge = |ray| {
        if alpha(0, ray) != 255 || alpha(length - 1, ray) != 0 {
            return None;
        }
        let end = (0..length).rfind(|&i| alpha(i, ray) != 0)? + 1;
        (end >= 4 && alpha(end / 2, ray) == 255).then_some(end)
    };
    let quarter = across / 4;
    let end = edge(2 * quarter)?;
    if edge(quarter) != Some(end) || edge(3 * quarter) != Some(end) {
        return None;
    }
    let inset = end / 4;
    (1..=3)
        .all(|i| alpha(i * inset, 0) == 255 && alpha(i * inset, across - 1) == 255)
        .then_some(end)
}

fn display_time(sample: &CMSampleBuffer) -> f64 {
    unsafe {
        let Some(a) = sample.sample_attachments_array(false) else {
            return 0.;
        };
        if a.count() == 0 {
            return 0.;
        }
        let dict = &*a.value_at_index(0).cast::<CFDictionary>();
        let raw =
            dict.value((SCStreamFrameInfoDisplayTime as *const objc2_foundation::NSString).cast());
        if raw.is_null() {
            0.
        } else {
            (&*raw.cast::<NSNumber>()).unsignedLongLongValue() as f64 / CVGetHostClockFrequency()
        }
    }
}

/// One asynchronous desktop-only snapshot for backgrounds whose native image URL
/// is unavailable (for example a deleted source file or an animated wallpaper).
/// Shares discovery and the process capture budget. No capture stream is created.
/// Dropping the handle abandons delivery; framework completion owns its resources.
/// The wake callback can run on a framework queue and must only schedule owner work.
pub struct DesktopSnapshot {
    state: Arc<Mutex<DesktopState>>,
    _discovery: Arc<Mutex<Discovery>>,
    _wake: Arc<Wake>,
}
#[derive(Default)]
struct DesktopState {
    started: bool,
    finished: bool,
    image: Option<Retained<objc2_core_graphics::CGImage>>,
    error: Option<String>,
}
// CGImage is immutable. Transfer through this mutex; only the owner installs it in CA.
unsafe impl Send for DesktopState {}
impl DesktopSnapshot {
    pub fn new(
        display_id: u32,
        scale: f64,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> PreviewResult<Self> {
        if !scale.is_finite() || scale <= 0. {
            return Err(PreviewError::InvalidScene);
        }
        let state = Arc::new(Mutex::new(DesktopState::default()));
        let discovery = Arc::new(Mutex::new(Discovery::default()));
        let result = Arc::downgrade(&state);
        let metadata = Arc::downgrade(&discovery);
        let notify = Arc::new(notify);
        let deadline_notify = notify.clone();
        let wake = Wake::new(move || {
            let (Some(state), Some(discovery)) = (result.upgrade(), metadata.upgrade()) else {
                return;
            };
            let Some(content) = discovery.lock().unwrap().result.take() else {
                return;
            };
            let mut result = state.lock().unwrap();
            if result.started || result.finished {
                return;
            }
            result.started = true;
            let content = match content {
                Ok(c) => c,
                Err(e) => {
                    result.finished = true;
                    result.error = Some(e);
                    notify();
                    return;
                }
            };
            let display = unsafe { content.shareable.displays() }
                .iter()
                .find(|d| unsafe { d.displayID() } == display_id);
            let Some(display) = display else {
                result.finished = true;
                result.error = Some("display unavailable".into());
                notify();
                return;
            };
            let Some(lease) = StreamLease::acquire(false) else {
                result.finished = true;
                result.error = Some("capture budget busy".into());
                notify();
                return;
            };
            let size = unsafe { display.frame() }.size;
            let width = (size.width * scale).ceil().clamp(1., 16384.) as usize;
            let height = (size.height * scale).ceil().clamp(1., 16384.) as usize;
            if !lease.reserve(width * height * 8) {
                result.finished = true;
                result.error = Some("desktop snapshot exceeds capture budget".into());
                notify();
                return;
            }
            drop(result);
            let desktop = objc2_core_graphics::CGWindowLevelForKey(
                objc2_core_graphics::CGWindowLevelKey::DesktopWindowLevelKey,
            ) as isize;
            let desktop_windows: Vec<_> = unsafe { content.shareable.windows() }
                .iter()
                .filter(|w| unsafe { w.windowLayer() } <= desktop)
                .collect();
            let desktop_windows = NSArray::from_retained_slice(&desktop_windows);
            let filter = unsafe {
                SCContentFilter::initWithDisplay_includingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &desktop_windows,
                )
            };
            unsafe {
                filter.setIncludeMenuBar(false);
            }
            let config = unsafe { SCStreamConfiguration::new() };
            unsafe {
                config.setWidth(width);
                config.setHeight(height);
                config.setShowsCursor(false);
            }
            let result = Arc::downgrade(&state);
            let notify = notify.clone();
            let callback = RcBlock::new(
                move |image: *mut objc2_core_graphics::CGImage, error: *mut NSError| {
                    let _lease = &lease;
                    if let Some(state) = result.upgrade() {
                        let mut state = state.lock().unwrap();
                        if state.finished {
                            return;
                        }
                        state.finished = true;
                        state.image = unsafe { Retained::retain(image) };
                        if state.image.is_none() {
                            state.error = Some(
                                unsafe { error.as_ref() }
                                    .map(ToString::to_string)
                                    .unwrap_or_else(|| "desktop capture returned no image".into()),
                            );
                        }
                        drop(state);
                        notify();
                    }
                },
            );
            unsafe {
                SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                    &filter,
                    &config,
                    Some(&callback),
                );
            }
        });
        // Unlock/display changes can leave a recent inventory without this
        // display. An empty source list must not make that cache look usable.
        let missing_display = INVENTORY.lock().unwrap().content.as_ref().is_none_or(|(_, c)| {
            !unsafe { c.shareable.displays() }.iter().any(|d| unsafe { d.displayID() } == display_id)
        });
        request_inventory(Some((&discovery, &wake)), &[], missing_display);
        let pending = Arc::downgrade(&state);
        let _ = DispatchQueue::global_queue(dispatch2::GlobalQueueIdentifier::QualityOfService(
            dispatch2::DispatchQoS::UserInitiated,
        ))
        .after(Duration::from_secs(2).try_into().unwrap(), move || {
            if let Some(state) = pending.upgrade() {
                let mut state = state.lock().unwrap();
                if !state.finished {
                    state.finished = true;
                    state.error = Some("desktop capture timed out".into());
                    drop(state);
                    deadline_notify();
                }
            }
        });
        Ok(Self {
            state,
            _discovery: discovery,
            _wake: wake,
        })
    }

    pub fn take_image(&self) -> Result<Option<Retained<objc2_core_graphics::CGImage>>, String> {
        let mut state = self.state.lock().unwrap();
        if let Some(error) = state.error.take() {
            return Err(error);
        }
        Ok(state.image.take())
    }
}
