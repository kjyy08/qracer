use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{MainThreadMarker, MainThreadOnly, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSEvent,
    NSEventMask, NSEventModifierFlags, NSEventType, NSPanel, NSRunningApplication,
    NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowOrderingMode,
    NSWindowSharingType, NSWindowStyleMask, NSWorkspace,
};
use objc2_application_services::{AXObserver, AXUIElement};
use objc2_core_foundation::{
    CFData, CFRetained, CFRunLoop, CFRunLoopActivity, CFRunLoopObserver, CFRunLoopObserverContext,
    CFRunLoopSource, CFRunLoopSourceContext, CFString, CGFloat, CGPoint, CGRect, CGSize,
    kCFRunLoopDefaultMode,
};
use objc2_core_graphics::{CGColor, CGDisplayBounds, CGMainDisplayID};
use objc2_foundation::{NSNotificationCenter, NSString};
use objc2_image_io::CGImageSource;

pub const SUBCOMMAND: [&str; 2] = ["daemon", "cursor-overlay"];

const WIDTH: f64 = 32.0;
const HEIGHT: f64 = 31.0;
const HOTSPOT: (f64, f64) = (7.5, 6.0);
const RING_FROM: CGFloat = 14.0;
const RING_TO: CGFloat = 32.0;
const RIPPLE: Duration = Duration::from_millis(380);
pub const FRAME: Duration = Duration::from_millis(16);
const EXIT_WAIT: Duration = Duration::from_secs(1);
pub const DRAG_DURATION: Duration = Duration::from_millis(150);
pub const MAX_TRAVEL: Duration = crate::pointer_plan::DEFAULT_MAX_TRAVEL;
static TARGET_CHANGED: AtomicBool = AtomicBool::new(false);
static GEOMETRY_CHANGED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Target {
    pub pid: i32,
    pub window: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mark {
    Move(Target, f64, f64),
    MoveFor(Target, f64, f64, Duration),
    Click(Target, f64, f64),
    Drag(Target, f64, f64),
    DragFor(Target, f64, f64, Duration),
    /// An accessibility action instead of a click: a ring with "AX".
    Semantic(Target, f64, f64),
}

impl Mark {
    pub fn line(self) -> String {
        if let Self::MoveFor(t, x, y, duration) = self {
            return format!(
                "move {} {} {x:e} {y:e} {}\n",
                t.pid,
                t.window,
                duration.as_millis()
            );
        }
        if let Self::DragFor(t, x, y, duration) = self {
            return format!(
                "drag {} {} {x:e} {y:e} {}\n",
                t.pid,
                t.window,
                duration.as_millis()
            );
        }
        let (kind, t, x, y) = match self {
            Self::Move(t, x, y) => ("move", t, x, y),
            Self::MoveFor(..) => unreachable!(),
            Self::Click(t, x, y) => ("click", t, x, y),
            Self::Drag(t, x, y) => ("drag", t, x, y),
            Self::DragFor(..) => unreachable!(),
            Self::Semantic(t, x, y) => ("ax", t, x, y),
        };
        format!("{kind} {} {} {x:e} {y:e}\n", t.pid, t.window)
    }

    pub fn parse(line: &str) -> Option<Mark> {
        let mut words = line.split_whitespace();
        let kind = words.next()?;
        let pid: i32 = words.next()?.parse().ok()?;
        let window: u32 = words.next()?.parse().ok()?;
        let x: f64 = words.next()?.parse().ok()?;
        let y: f64 = words.next()?.parse().ok()?;
        let duration = words.next();
        if pid <= 0 || window == 0 || words.next().is_some() || !x.is_finite() || !y.is_finite() {
            return None;
        }
        let target = Target { pid, window };
        match kind {
            "move" if duration.is_some() => {
                let millis = duration?.parse::<u64>().ok()?;
                crate::pointer_plan::parse_move_duration_ms(millis)
                    .map(|duration| Mark::MoveFor(target, x, y, duration))
            }
            "drag" if duration.is_some() => {
                let millis = duration?.parse::<u64>().ok()?;
                (16..=5000).contains(&millis).then_some(Mark::DragFor(
                    target,
                    x,
                    y,
                    Duration::from_millis(millis),
                ))
            }
            _ if duration.is_some() => None,
            "move" => Some(Mark::Move(target, x, y)),
            "click" => Some(Mark::Click(target, x, y)),
            "drag" => Some(Mark::Drag(target, x, y)),
            "ax" => Some(Mark::Semantic(target, x, y)),
            _ => None,
        }
    }

    fn target(self) -> Target {
        match self {
            Self::Move(t, ..)
            | Self::MoveFor(t, ..)
            | Self::Click(t, ..)
            | Self::Drag(t, ..)
            | Self::DragFor(t, ..)
            | Self::Semantic(t, ..) => t,
        }
    }

    fn point(self) -> (f64, f64) {
        match self {
            Self::Move(_, x, y)
            | Self::MoveFor(_, x, y, _)
            | Self::Click(_, x, y)
            | Self::Drag(_, x, y)
            | Self::DragFor(_, x, y, _)
            | Self::Semantic(_, x, y) => (x, y),
        }
    }
}

pub fn travel_duration(from: (f64, f64), to: (f64, f64)) -> Duration {
    crate::pointer_plan::bounded_travel_duration(from, to, None)
}

pub fn interpolate(from: (f64, f64), to: (f64, f64), t: f64, linear: bool) -> (f64, f64) {
    let t = t.clamp(0.0, 1.0);
    let t = if linear { t } else { t * t * (3.0 - 2.0 * t) };
    (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t)
}

fn next_frame_delay(active_motion: bool, has_ripple: bool, has_pending: bool) -> Option<Duration> {
    (active_motion || has_ripple || has_pending).then_some(FRAME)
}

pub fn pointer_rect(point: (f64, f64)) -> CGRect {
    CGRect::new(
        CGPoint::new(point.0 - HOTSPOT.0, point.1 - HOTSPOT.1),
        CGSize::new(WIDTH, HEIGHT),
    )
}

pub fn visible_point(point: (f64, f64), size: CGSize) -> (f64, f64) {
    let inside = |value: f64, limit: f64| {
        if value >= limit {
            (limit - 0.5).max(0.0)
        } else {
            value.max(0.0)
        }
    };
    (inside(point.0, size.width), inside(point.1, size.height))
}

fn nonblocking(fd: RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn send_mark(writer: &mut impl Write, mark: Mark) -> std::io::Result<()> {
    let line = mark.line();
    if line.len() > libc::PIPE_BUF {
        return Err(std::io::Error::other(
            "cursor overlay mark exceeds atomic pipe write",
        ));
    }
    match writer.write(line.as_bytes())? {
        written if written == line.len() => Ok(()),
        _ => Err(std::io::Error::from(std::io::ErrorKind::WriteZero)),
    }
}

pub struct Overlay {
    child: Option<Child>,
    pid: u32,
    reaper: mpsc::Sender<Child>,
    stdin: Option<ChildStdin>,
    stopped: bool,
    position: Option<(Target, (f64, f64))>,
    pub windows: serde_json::Value,
}

impl Overlay {
    pub fn start(executable: &Path, in_recordings: bool) -> std::io::Result<Overlay> {
        let recording =
            in_recordings || std::env::var("QRACER_OVERLAY_RECORDING").as_deref() == Ok("1");
        let mut child = Command::new(executable)
            .args(SUBCOMMAND)
            .env(
                "QRACER_OVERLAY_RECORDING",
                if recording { "1" } else { "0" },
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(stdout).read_line(&mut line).and_then(|_| {
                serde_json::from_str::<serde_json::Value>(&line).map_err(std::io::Error::other)
            });
            let _ = send.send(result);
        });
        let windows = match receive.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(windows)) => windows,
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::other(
                    "cursor overlay did not report its windows",
                ));
            }
        };
        let (reaper, dead) = mpsc::channel::<Child>();
        if let Err(error) = stdin
            .as_ref()
            .map_or(Ok(()), |stdin| nonblocking(stdin.as_raw_fd()))
            .and_then(|()| {
                std::thread::Builder::new()
                    .name("cursor-overlay-reaper".into())
                    .spawn(move || {
                        for mut child in dead {
                            let _ = child.wait();
                        }
                    })
                    .map(|_| ())
            })
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        let pid = child.id();
        Ok(Overlay {
            child: Some(child),
            pid,
            reaper,
            stdin,
            stopped: false,
            position: None,
            windows,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Where the pointer was last sent, and in which window.
    pub fn position(&self) -> Option<(Target, (f64, f64))> {
        self.position
    }

    pub fn move_to(&mut self, target: Target, point: (f64, f64)) -> Option<Duration> {
        self.move_to_bounded(target, point, None)
    }

    pub fn move_to_bounded(
        &mut self,
        target: Target,
        point: (f64, f64),
        limit_ms: Option<u64>,
    ) -> Option<Duration> {
        let duration = self
            .position
            .filter(|(previous, _)| *previous == target)
            .map_or(Duration::ZERO, |(_, from)| {
                crate::pointer_plan::bounded_travel_duration(from, point, limit_ms)
            });
        let mark = match limit_ms {
            Some(_) => Mark::MoveFor(target, point.0, point.1, duration),
            None => Mark::Move(target, point.0, point.1),
        };
        self.show(mark).then_some(duration)
    }

    pub fn show(&mut self, mark: Mark) -> bool {
        let Some(stdin) = self.stdin.as_mut() else {
            return false;
        };
        let sent = send_mark(stdin, mark);
        if sent.is_err() {
            self.stdin = None;
            self.stopped = true;
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = self.reaper.send(child);
            }
        } else {
            self.position = Some((mark.target(), mark.point()));
        }
        sent.is_ok()
    }

    pub fn refresh(&mut self) -> bool {
        self.position
            .is_none_or(|(target, point)| self.show(Mark::Move(target, point.0, point.1)))
    }

    pub fn close(mut self) -> bool {
        self.stop()
    }

    fn stop(&mut self) -> bool {
        if self.stopped {
            return true;
        }
        self.stopped = true;
        self.stdin = None;
        let Some(mut child) = self.child.take() else {
            return true;
        };
        let started = Instant::now();
        while started.elapsed() < EXIT_WAIT {
            if let Ok(Some(_)) = child.try_wait() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        child.wait().is_ok()
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.stop();
    }
}

fn panel(mtm: MainThreadMarker) -> Retained<NSPanel> {
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1.0, 1.0)),
        NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setLevel(0);
    panel.setIgnoresMouseEvents(true);
    panel.setOpaque(false);
    panel.setHasShadow(false);
    panel.setAnimationBehavior(NSWindowAnimationBehavior::None);
    panel.setHidesOnDeactivate(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setSharingType(
        if std::env::var("QRACER_OVERLAY_RECORDING").as_deref() == Ok("1") {
            NSWindowSharingType::ReadOnly
        } else {
            NSWindowSharingType::None
        },
    );
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    panel.contentView().unwrap().setWantsLayer(true);
    panel
}

struct Artwork {
    pointer: Retained<AnyObject>,
    ring: Retained<AnyObject>,
    label: Retained<AnyObject>,
    click_color: CFRetained<CGColor>,
    semantic_color: CFRetained<CGColor>,
}

impl Artwork {
    fn new(panel: &NSPanel, ripple_panel: &NSPanel) -> Option<Self> {
        let data = CFData::from_bytes(include_bytes!("pointer.png"));
        let image = unsafe { CGImageSource::with_data(&data, None)?.image_at_index(0, None)? };
        let class = AnyClass::get(c"CALayer")?;
        let view = panel.contentView()?;
        let ripple_view = ripple_panel.contentView()?;
        unsafe {
            let root: &AnyObject = msg_send![&*view, layer];
            let ripple_root: &AnyObject = msg_send![&*ripple_view, layer];
            let _: () = msg_send![root, setGeometryFlipped: true];
            let _: () = msg_send![root, setMasksToBounds: true];
            let _: () = msg_send![ripple_root, setGeometryFlipped: true];
            let _: () = msg_send![ripple_root, setMasksToBounds: true];
            let pointer: Retained<AnyObject> = msg_send![class, new];
            let ring: Retained<AnyObject> = msg_send![class, new];
            let contents = CFRetained::as_ptr(&image).as_ptr().cast::<AnyObject>();
            let _: () = msg_send![&*pointer, setContents: contents];
            let _: () = msg_send![&*pointer, setContentsScale: 2.0_f64];
            let click_color = CGColor::new_srgb(116.0 / 255.0, 102.0 / 255.0, 218.0 / 255.0, 1.0);
            let semantic_color = CGColor::new_srgb(230.0 / 255.0, 140.0 / 255.0, 30.0 / 255.0, 1.0);
            let _: () = msg_send![&*ring, setBorderColor: &*click_color];
            let _: () = msg_send![&*ring, setBorderWidth: 1.25_f64];
            let label: Retained<AnyObject> = msg_send![AnyClass::get(c"CATextLayer")?, new];
            let text = NSString::from_str("AX");
            let _: () = msg_send![&*label, setString: &*text];
            let _: () = msg_send![&*label, setFontSize: 9.0_f64];
            let _: () = msg_send![&*label, setForegroundColor: &*semantic_color];
            let center = NSString::from_str("center");
            let _: () = msg_send![&*label, setAlignmentMode: &*center];
            let _: () = msg_send![&*label, setContentsScale: 2.0_f64];
            let _: () = msg_send![&*label, setHidden: true];
            let _: () = msg_send![&*ring, addSublayer: &*label];
            let _: () = msg_send![ripple_root, addSublayer: &*ring];
            let _: () = msg_send![root, addSublayer: &*pointer];
            Some(Self {
                pointer,
                ring,
                label,
                click_color,
                semantic_color,
            })
        }
    }

    fn render(
        &self,
        panels: (&NSPanel, &NSPanel),
        target: Target,
        frame: CGRect,
        point: (f64, f64),
        ripple: Option<(f64, f64, Duration)>,
        semantic: bool,
    ) {
        unsafe {
            if let Some(rect) = place_region(panels.0, target, frame, pointer_rect(point)) {
                let _: () = msg_send![&*self.pointer, setFrame: rect];
            }
            if let Some((x, y, elapsed)) = ripple
                && let Some((size, alpha)) = ripple_size(elapsed)
            {
                let rect = ripple_rect((x, y), size);
                if let Some(rect) = place_region(panels.1, target, frame, rect) {
                    let color = if semantic {
                        &self.semantic_color
                    } else {
                        &self.click_color
                    };
                    let _: () = msg_send![&*self.ring, setBorderColor: &**color];
                    let _: () = msg_send![&*self.ring, setFrame: rect];
                    let _: () = msg_send![&*self.ring, setCornerRadius: size / 2.0];
                    let _: () = msg_send![&*self.ring, setOpacity: alpha as f32];
                    let label = CGRect::new(
                        CGPoint::new(0.0, (size - 11.0) / 2.0),
                        CGSize::new(size, 11.0),
                    );
                    let _: () = msg_send![&*self.label, setFrame: label];
                    let _: () = msg_send![&*self.label, setHidden: !semantic];
                }
            } else {
                panels.1.orderOut(None);
            }
        }
    }
}

fn clipped_region(size: CGSize, desired: CGRect) -> Option<(CGRect, CGRect)> {
    let x = desired.origin.x.max(0.0).floor();
    let y = desired.origin.y.max(0.0).floor();
    let width = (desired.origin.x + desired.size.width)
        .min(size.width)
        .ceil()
        .min(size.width)
        - x;
    let height = (desired.origin.y + desired.size.height)
        .min(size.height)
        .ceil()
        .min(size.height)
        - y;
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    Some((
        CGRect::new(CGPoint::new(x, y), CGSize::new(width, height)),
        CGRect::new(
            CGPoint::new(desired.origin.x - x, desired.origin.y - y),
            desired.size,
        ),
    ))
}

fn ripple_rect(point: (f64, f64), size: CGFloat) -> CGRect {
    CGRect::new(
        CGPoint::new(point.0 - size / 2.0, point.1 - size / 2.0),
        CGSize::new(size, size),
    )
}

fn place_region(panel: &NSPanel, target: Target, frame: CGRect, desired: CGRect) -> Option<CGRect> {
    let Some((clipped, contents)) = clipped_region(frame.size, desired) else {
        panel.orderOut(None);
        return None;
    };
    let screen_height = CGDisplayBounds(CGMainDisplayID()).size.height;
    panel.setFrame_display(
        CGRect::new(
            CGPoint::new(
                frame.origin.x + clipped.origin.x,
                screen_height - frame.origin.y - clipped.origin.y - clipped.size.height,
            ),
            clipped.size,
        ),
        true,
    );
    panel.orderWindow_relativeTo(NSWindowOrderingMode::Above, target.window as isize);
    Some(contents)
}

fn transaction(begin: bool) {
    unsafe {
        if let Some(class) = AnyClass::get(c"CATransaction") {
            if begin {
                let _: () = msg_send![class, begin];
                let _: () = msg_send![class, setDisableActions: true];
            } else {
                let _: () = msg_send![class, commit];
                let _: () = msg_send![class, flush];
            }
        }
    }
}

pub fn ripple_size(elapsed: Duration) -> Option<(CGFloat, CGFloat)> {
    if elapsed >= RIPPLE {
        return None;
    }
    let t = elapsed.as_secs_f64() / RIPPLE.as_secs_f64();
    Some((RING_FROM + (RING_TO - RING_FROM) * t, 0.9 * (1.0 - t)))
}

fn wake_renderer() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    if let Some(event) = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
        NSEventType::ApplicationDefined, CGPoint::new(0.0, 0.0),
        NSEventModifierFlags::empty(), 0.0, 0, None, 0, 0, 0,
    ) {
        NSApplication::sharedApplication(mtm).postEvent_atStart(&event, false);
    }
}

unsafe extern "C-unwind" fn source_perform(_: *mut c_void) {
    wake_renderer();
}
unsafe extern "C-unwind" fn target_changed(
    _: NonNull<AXObserver>,
    _: NonNull<AXUIElement>,
    notification: NonNull<CFString>,
    _: *mut c_void,
) {
    if matches!(
        unsafe { notification.as_ref() }.to_string().as_str(),
        "AXMoved" | "AXResized"
    ) {
        GEOMETRY_CHANGED.store(true, Ordering::Release);
    }
    TARGET_CHANGED.store(true, Ordering::Release);
    wake_renderer();
}

struct Watch {
    _observer: CFRetained<AXObserver>,
    window: CFRetained<AXUIElement>,
    modal_dialog: bool,
    source: CFRetained<CFRunLoopSource>,
    run_loop: CFRetained<CFRunLoop>,
}

struct WorkspaceWatch {
    center: Retained<NSNotificationCenter>,
    observers: Vec<Retained<AnyObject>>,
}

impl WorkspaceWatch {
    fn new() -> Self {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let queue: Retained<AnyObject> =
            unsafe { msg_send![AnyClass::get(c"NSOperationQueue").unwrap(), mainQueue] };
        let block = RcBlock::new(|_: *mut AnyObject| {
            GEOMETRY_CHANGED.store(true, Ordering::Release);
            TARGET_CHANGED.store(true, Ordering::Release);
            wake_renderer();
        });
        let observers = [
            "NSWorkspaceDidHideApplicationNotification",
            "NSWorkspaceDidUnhideApplicationNotification",
            "NSWorkspaceDidTerminateApplicationNotification",
            "NSWorkspaceDidActivateApplicationNotification",
            "NSWorkspaceActiveSpaceDidChangeNotification",
        ]
        .into_iter()
        .map(|name| unsafe {
            msg_send![&*center,
                addObserverForName: &*NSString::from_str(name),
                object: std::ptr::null::<AnyObject>(),
                queue: &*queue,
                usingBlock: &*block]
        })
        .collect();
        Self { center, observers }
    }
}

impl Drop for WorkspaceWatch {
    fn drop(&mut self) {
        for observer in &self.observers {
            unsafe {
                self.center.removeObserver(observer);
            }
        }
    }
}

impl Watch {
    fn new(target: Target, run_loop: &CFRunLoop) -> Option<Self> {
        let mut raw = std::ptr::null_mut();
        let result = unsafe {
            AXObserver::create(target.pid, Some(target_changed), NonNull::from(&mut raw))
        };
        if result.0 != 0 {
            return None;
        }
        let observer = unsafe { CFRetained::from_raw(NonNull::new(raw)?) };
        let app = crate::ax::application(target.pid);
        let windows = crate::ax::elements_attribute(&app, "AXWindows").ok()?;
        let window = windows
            .iter()
            .find(|window| crate::ax::window_id(window) == Some(target.window))?;
        for (element, notifications) in [
            (&*app, &["AXFocusedWindowChanged", "AXWindowCreated"][..]),
            (
                &**window,
                &[
                    "AXMoved",
                    "AXResized",
                    "AXWindowMiniaturized",
                    "AXWindowDeminiaturized",
                    "AXUIElementDestroyed",
                ][..],
            ),
        ] {
            for name in notifications {
                unsafe {
                    observer.add_notification(
                        element,
                        &CFString::from_str(name),
                        std::ptr::null_mut(),
                    );
                }
            }
        }
        let source = unsafe { observer.run_loop_source() };
        run_loop.add_source(Some(&source), unsafe { kCFRunLoopDefaultMode });
        Some(Self {
            _observer: observer,
            window: window.clone(),
            modal_dialog: crate::ax::text_attribute(window, "AXSubrole")
                .ok()
                .flatten()
                .as_deref()
                == Some("AXDialog")
                && crate::ax::bool_attribute(window, "AXModal").ok().flatten() == Some(true),
            source,
            run_loop: unsafe { CFRetained::retain(NonNull::from(run_loop)) },
        })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.run_loop
            .remove_source(Some(&self.source), unsafe { kCFRunLoopDefaultMode });
    }
}

struct Motion {
    target: Target,
    from: (f64, f64),
    to: (f64, f64),
    started: Instant,
    duration: Duration,
    linear: bool,
}

impl Motion {
    fn position_at(&self, now: Instant) -> (f64, f64) {
        if self.duration.is_zero() {
            return self.to;
        }
        let Some(elapsed) = now.checked_duration_since(self.started) else {
            return self.from;
        };
        if elapsed >= self.duration {
            return self.to;
        }
        let t = elapsed.as_secs_f64() / self.duration.as_secs_f64();
        interpolate(self.from, self.to, t, self.linear)
    }

    fn position(&self) -> (f64, f64) {
        self.position_at(Instant::now())
    }

    fn active(&self) -> bool {
        self.started.elapsed() < self.duration
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Paint {
    target: Target,
    frame: CGRect,
    point: (f64, f64),
    ripple: Option<(f64, f64, Duration)>,
}

impl Paint {
    fn resolve(
        target: Target,
        observed: Option<CGRect>,
        onscreen: Option<CGRect>,
        point: (f64, f64),
        ripple: Option<(f64, f64, Duration)>,
    ) -> Option<Self> {
        onscreen.map(|server_frame| {
            let frame = observed.unwrap_or(server_frame);
            Self {
                target,
                frame,
                point: visible_point(point, frame.size),
                ripple,
            }
        })
    }
}

fn intersects(a: CGRect, b: CGRect) -> bool {
    a.origin.x < b.origin.x + b.size.width
        && b.origin.x < a.origin.x + a.size.width
        && a.origin.y < b.origin.y + b.size.height
        && b.origin.y < a.origin.y + a.size.height
}

fn is_cursor_helper(arguments: &[String]) -> bool {
    arguments.len() == 3 && arguments[1] == SUBCOMMAND[0] && arguments[2] == SUBCOMMAND[1]
}

impl Paint {
    fn overlaps(self, cover: CGRect) -> bool {
        let overlaps = |desired| {
            clipped_region(self.frame.size, desired).is_some_and(|(clipped, _)| {
                let global = CGRect::new(
                    CGPoint::new(
                        self.frame.origin.x + clipped.origin.x,
                        self.frame.origin.y + clipped.origin.y,
                    ),
                    clipped.size,
                );
                intersects(global, cover)
            })
        };
        overlaps(pointer_rect(self.point))
            || self.ripple.is_some_and(|(x, y, elapsed)| {
                ripple_size(elapsed).is_some_and(|(size, _)| overlaps(ripple_rect((x, y), size)))
            })
    }
}

struct Renderer<'a> {
    app: &'a NSApplication,
    cursor: &'a NSPanel,
    ripple_panel: &'a NSPanel,
    artwork: &'a Artwork,
    motion: Option<Motion>,
    ripple: Option<(Instant, f64, f64)>,
    semantic: bool,
    watch: Option<Watch>,
    frame: Option<CGRect>,
    painted: Option<Option<Paint>>,
    helper_windows: HashMap<(i32, u32), bool>,
}

impl Renderer<'_> {
    fn render(&mut self) {
        let changed = TARGET_CHANGED.swap(false, Ordering::AcqRel);
        let Some(motion) = &self.motion else { return };
        if GEOMETRY_CHANGED.swap(false, Ordering::AcqRel) {
            self.frame = self
                .watch
                .as_ref()
                .and_then(|watch| crate::ax::frame(&watch.window).ok().flatten());
        }
        let visible =
            NSRunningApplication::runningApplicationWithProcessIdentifier(motion.target.pid)
                .is_some_and(|app| !app.isHidden() && !app.isTerminated());
        let scene = visible
            .then(|| {
                crate::capture::overlay_scene(
                    motion.target.pid,
                    motion.target.window,
                    self.watch
                        .as_ref()
                        .filter(|watch| watch.modal_dialog)
                        .and(self.frame),
                )
            })
            .flatten();
        let mut paint = Paint::resolve(
            Target {
                pid: motion.target.pid,
                window: scene
                    .as_ref()
                    .map_or(motion.target.window, |scene| scene.window),
            },
            self.frame,
            scene.as_ref().map(|scene| scene.frame),
            motion.position(),
            self.ripple.and_then(|(start, x, y)| {
                let elapsed = start.elapsed();
                (elapsed < RIPPLE).then_some((x, y, elapsed))
            }),
        );
        if let (Some(current), Some(scene)) = (paint, scene.as_ref()) {
            self.helper_windows.retain(|key, _| {
                scene
                    .above
                    .iter()
                    .any(|window| *key == (window.pid, window.window))
            });
            let blocked = scene
                .above
                .iter()
                .filter(|window| {
                    window.pid != std::process::id() as i32 && current.overlaps(window.frame)
                })
                .any(|window| {
                    !*self
                        .helper_windows
                        .entry((window.pid, window.window))
                        .or_insert_with(|| is_cursor_helper(&crate::apps::arguments(window.pid)))
                });
            if blocked {
                paint = None;
            }
        }
        if !changed && self.painted == Some(paint) {
            return;
        }
        transaction(true);
        if let Some(paint) = paint {
            self.artwork.render(
                (self.cursor, self.ripple_panel),
                paint.target,
                paint.frame,
                paint.point,
                paint.ripple,
                self.semantic,
            );
        } else {
            self.cursor.orderOut(None);
            self.ripple_panel.orderOut(None);
        }
        self.app.updateWindows();
        transaction(false);
        self.painted = Some(paint);
    }
}

unsafe extern "C-unwind" fn render_before_wait(
    _: *mut CFRunLoopObserver,
    _: CFRunLoopActivity,
    info: *mut c_void,
) {
    let renderer = unsafe { &*info.cast::<RefCell<Renderer<'_>>>() };
    if let Ok(mut renderer) = renderer.try_borrow_mut() {
        objc2::rc::autoreleasepool(|_| renderer.render());
    }
}

pub fn run() -> i32 {
    objc2::rc::autoreleasepool(|_| run_inner())
}

fn run_inner() -> i32 {
    let Some(mtm) = MainThreadMarker::new() else {
        return 2;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();
    let _workspace_watch = WorkspaceWatch::new();
    let cursor_panel = panel(mtm);
    let ripple_panel = panel(mtm);
    let Some(artwork) = Artwork::new(&cursor_panel, &ripple_panel) else {
        return 2;
    };
    let Some(run_loop) = CFRunLoop::main() else {
        return 2;
    };
    let mut context = CFRunLoopSourceContext {
        version: 0,
        info: std::ptr::null_mut(),
        retain: None,
        release: None,
        copyDescription: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: Some(source_perform),
    };
    let Some(source) = (unsafe { CFRunLoopSource::new(None, 0, &mut context) }) else {
        return 2;
    };
    run_loop.add_source(Some(&source), unsafe { kCFRunLoopDefaultMode });
    println!(
        "{}",
        serde_json::json!([
            {"role":"pointer_cursor", "window_id":cursor_panel.windowNumber(), "pid":std::process::id()},
            {"role":"pointer_ripple", "window_id":ripple_panel.windowNumber(), "pid":std::process::id()}
        ])
    );
    let _ = std::io::stdout().flush();
    let (send, marks) = mpsc::channel::<Option<Mark>>();
    let source_address = (&*source as *const CFRunLoopSource) as usize;
    let loop_address = (&*run_loop as *const CFRunLoop) as usize;
    let reader = std::thread::spawn(move || {
        let wake = || unsafe {
            (&*(source_address as *const CFRunLoopSource)).signal();
            (&*(loop_address as *const CFRunLoop)).wake_up();
        };
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if let Some(mark) = Mark::parse(&line) {
                if send.send(Some(mark)).is_err() {
                    return;
                }
                wake();
            }
        }
        let _ = send.send(None);
        wake();
    });
    let renderer = Box::new(RefCell::new(Renderer {
        app: &app,
        cursor: &cursor_panel,
        ripple_panel: &ripple_panel,
        artwork: &artwork,
        motion: None,
        ripple: None,
        semantic: false,
        watch: None,
        frame: None,
        painted: None,
        helper_windows: HashMap::new(),
    }));
    let mut observer_context = CFRunLoopObserverContext {
        version: 0,
        info: (&*renderer as *const RefCell<Renderer<'_>>)
            .cast_mut()
            .cast(),
        retain: None,
        release: None,
        copyDescription: None,
    };
    let Some(observer) = (unsafe {
        CFRunLoopObserver::new(
            None,
            CFRunLoopActivity::BeforeWaiting.0,
            true,
            isize::MAX,
            Some(render_before_wait),
            &mut observer_context,
        )
    }) else {
        return 2;
    };
    run_loop.add_observer(Some(&observer), unsafe { kCFRunLoopDefaultMode });
    let mut pending = VecDeque::new();
    let mut watched = None;
    let mut stopped = false;
    while !stopped {
        while let Ok(mark) = marks.try_recv() {
            match mark {
                Some(mark) => pending.push_back(mark),
                None => stopped = true,
            }
        }
        if stopped {
            break;
        }
        let delay = {
            let mut renderer = renderer.borrow_mut();
            if renderer.motion.as_ref().is_none_or(|m| !m.active())
                && let Some(mark) = pending.pop_front()
            {
                let target = mark.target();
                let to = mark.point();
                let previous = renderer
                    .motion
                    .as_ref()
                    .filter(|m| m.target == target)
                    .map_or(to, Motion::position);
                let from = crate::capture::overlay_frame(target.pid, target.window)
                    .map_or(previous, |frame| visible_point(previous, frame.size));
                let started = Instant::now();
                let duration = match mark {
                    Mark::Move(..) => travel_duration(from, to),
                    Mark::MoveFor(_, _, _, duration) => duration,
                    Mark::Drag(..) => DRAG_DURATION,
                    Mark::DragFor(_, _, _, duration) => duration,
                    Mark::Click(..) | Mark::Semantic(..) => Duration::ZERO,
                };
                if matches!(mark, Mark::Click(..) | Mark::Semantic(..)) {
                    renderer.ripple = Some((started, to.0, to.1));
                    renderer.semantic = matches!(mark, Mark::Semantic(..));
                }
                renderer.motion = Some(Motion {
                    target,
                    from,
                    to,
                    started,
                    duration,
                    linear: matches!(mark, Mark::Drag(..) | Mark::DragFor(..)),
                });
                GEOMETRY_CHANGED.store(true, Ordering::Release);
                TARGET_CHANGED.store(true, Ordering::Release);
                if watched != Some(target) {
                    renderer.watch = Watch::new(target, &run_loop);
                    watched = Some(target);
                }
            }
            renderer.render();
            if renderer
                .ripple
                .is_some_and(|(started, ..)| started.elapsed() >= RIPPLE)
            {
                renderer.ripple = None;
            }
            next_frame_delay(
                renderer.motion.as_ref().is_some_and(Motion::active),
                renderer.ripple.is_some(),
                !pending.is_empty(),
            )
        };
        objc2::rc::autoreleasepool(|_| {
            let until = match delay {
                Some(wait) => {
                    objc2_foundation::NSDate::dateWithTimeIntervalSinceNow(wait.as_secs_f64())
                }
                None => objc2_foundation::NSDate::distantFuture(),
            };
            if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(&until),
                unsafe { objc2_foundation::NSDefaultRunLoopMode },
                true,
            ) {
                app.sendEvent(&event);
            }
        });
    }
    run_loop.remove_observer(Some(&observer), unsafe { kCFRunLoopDefaultMode });
    drop(renderer);
    cursor_panel.orderOut(None);
    ripple_panel.orderOut(None);
    run_loop.remove_source(Some(&source), unsafe { kCFRunLoopDefaultMode });
    let _ = reader.join();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_round_trip_and_bad_lines_are_ignored() {
        let target = Target { pid: 9, window: 42 };
        for mark in [
            Mark::Move(target, 10.5, -20.0),
            Mark::MoveFor(target, 10.5, -20.0, Duration::ZERO),
            Mark::MoveFor(target, 10.5, -20.0, Duration::from_millis(45)),
            Mark::Click(target, 0.0, 1440.25),
            Mark::Drag(target, 20.0, 30.0),
            Mark::DragFor(target, 20.0, 30.0, Duration::from_millis(1200)),
            Mark::Semantic(target, 5.0, 6.0),
        ] {
            assert_eq!(Mark::parse(mark.line().trim_end()), Some(mark));
        }
        for bad in [
            "",
            "click",
            "click 1",
            "tap 1 2",
            "move 1 2 3",
            "move NaN 2",
            "move x 2",
            "click 9 0 10 20",
            "click -1 42 10 20",
            "click 9 42 NaN 20",
            "drag 9 42 1 inf",
            "drag 9 42 1 2 0",
            "drag 9 42 1 2 5001",
        ] {
            assert_eq!(Mark::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn marks_fit_an_atomic_write_even_at_finite_coordinate_extremes() {
        let target = Target {
            pid: i32::MAX,
            window: u32::MAX,
        };
        for x in [f64::MAX, -f64::MAX, f64::MIN_POSITIVE, f64::from_bits(1)] {
            let mark = Mark::Click(target, x, -x);
            assert!(mark.line().len() <= libc::PIPE_BUF);
            assert_eq!(Mark::parse(mark.line().trim_end()), Some(mark));
        }
    }

    #[test]
    fn a_full_pipe_rejects_a_whole_mark_without_waiting_or_corrupting_the_stream() {
        use std::io::Read;
        use std::os::fd::FromRawFd;
        let mut descriptors = [0; 2];
        assert_eq!(unsafe { libc::pipe(descriptors.as_mut_ptr()) }, 0);
        let mut read = unsafe { std::fs::File::from_raw_fd(descriptors[0]) };
        let mut write = unsafe { std::fs::File::from_raw_fd(descriptors[1]) };
        nonblocking(write.as_raw_fd()).unwrap();
        let mark = Mark::Click(Target { pid: 9, window: 42 }, 10.5, 22.0);
        let mut sent = 0;
        loop {
            match send_mark(&mut write, mark) {
                Ok(()) => sent += 1,
                Err(error) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
                    break;
                }
            }
        }
        assert!(sent > 0);
        drop(write);
        let mut received = String::new();
        read.read_to_string(&mut received).unwrap();
        assert_eq!(received, mark.line().repeat(sent));
    }

    #[test]
    fn window_events_use_current_ax_geometry_and_native_visibility_without_another_mark() {
        let target = Target { pid: 9, window: 42 };
        let rect =
            |x, y, width, height| CGRect::new(CGPoint::new(x, y), CGSize::new(width, height));
        let mut server = rect(0.0, 0.0, 230.0, 408.0);
        for observed in [
            rect(30.0, 500.0, 230.0, 408.0),
            rect(50.0, 550.0, 230.0, 408.0),
            rect(70.0, 600.0, 230.0, 408.0),
            rect(2800.0, 100.0, 120.0, 200.0),
        ] {
            let paint =
                Paint::resolve(target, Some(observed), Some(server), (196.0, 373.0), None).unwrap();
            assert_eq!(paint.frame, observed);
            assert!(paint.point.0 < observed.size.width && paint.point.1 < observed.size.height);
            server = observed;
        }
        assert!(Paint::resolve(target, Some(server), None, (196.0, 373.0), None).is_none());
        let restored =
            Paint::resolve(target, Some(server), Some(server), (196.0, 373.0), None).unwrap();
        assert_eq!(restored.frame, server);
    }

    #[test]
    fn the_ripple_grows_fades_and_ends() {
        let (start, alpha) = ripple_size(Duration::ZERO).unwrap();
        assert_eq!(start, RING_FROM);
        assert!(alpha > 0.8);
        let (mid, faded) = ripple_size(RIPPLE / 2).unwrap();
        assert!(mid > start && mid < RING_TO && faded < alpha);
        assert_eq!(ripple_size(RIPPLE), None);
    }

    /// Harm if it fails: travel duration stops scaling with distance or ignores MAX_TRAVEL,
    /// causing pointer movement to lag behind actions or jump abruptly.
    #[test]
    fn distance_controls_bounded_travel_duration() {
        assert_eq!(travel_duration((0.0, 0.0), (0.0, 0.0)), Duration::ZERO);
        assert!(
            travel_duration((0.0, 0.0), (20.0, 0.0)) < travel_duration((0.0, 0.0), (200.0, 0.0))
        );
        assert_eq!(travel_duration((0.0, 0.0), (10000.0, 0.0)), MAX_TRAVEL);
    }

    /// Harm if it fails: a resting pointer drifts away from its target or keeps waking the run
    /// loop with an idle frame timer after travel and ripple finish.
    #[test]
    fn resting_pointer_stays_still_without_idle_timer() {
        let started = Instant::now();
        let motion = Motion {
            target: Target { pid: 9, window: 42 },
            from: (10.0, 20.0),
            to: (100.0, 120.0),
            started,
            duration: Duration::from_millis(100),
            linear: false,
        };
        let mid = motion.position_at(started + Duration::from_millis(50));
        assert!(mid.0 > 10.0 && mid.0 < 100.0);
        assert!(mid.1 > 20.0 && mid.1 < 120.0);
        for extra in [
            Duration::ZERO,
            Duration::from_millis(100),
            RIPPLE,
            Duration::from_secs(1),
            Duration::from_secs(60),
        ] {
            assert_eq!(
                motion.position_at(started + motion.duration + extra),
                (100.0, 120.0)
            );
        }

        let instant_motion = Motion {
            duration: Duration::ZERO,
            ..motion
        };
        assert_eq!(instant_motion.position_at(started), (100.0, 120.0));
        assert_eq!(
            instant_motion.position_at(started + Duration::from_secs(10)),
            (100.0, 120.0)
        );

        assert_eq!(next_frame_delay(true, false, false), Some(FRAME));
        assert_eq!(next_frame_delay(false, true, false), Some(FRAME));
        assert_eq!(next_frame_delay(false, false, true), Some(FRAME));
        assert_eq!(next_frame_delay(false, false, false), None);
    }

    #[test]
    fn eased_path_preserves_endpoints_and_hotspot_at_any_scale() {
        let (from, to) = ((-100.0, 10.0), (300.0, 90.0));
        assert_eq!(interpolate(from, to, -1.0, false), from);
        assert_eq!(interpolate(from, to, 2.0, false), to);
        assert_eq!(interpolate(from, to, 0.5, false), (100.0, 50.0));
        assert!(interpolate(from, to, 0.25, false).0 < interpolate(from, to, 0.25, true).0);
        for scale in [1.0, 2.0] {
            let rect = pointer_rect(to);
            assert_eq!(rect.origin, CGPoint::new(292.5, 84.0));
            assert_eq!(rect.size, CGSize::new(32.0, 31.0));
            assert_eq!((rect.origin.x + 7.5) * scale, to.0 * scale);
            assert_eq!((rect.origin.y + 6.0) * scale, to.1 * scale);
        }
    }

    #[test]
    fn clipped_arrow_tip_and_ripple_center_stay_at_the_action_on_every_edge() {
        let size = CGSize::new(100.0, 80.0);
        for point in [
            (0.0, 0.0),
            (99.5, 0.0),
            (0.0, 79.5),
            (99.5, 79.5),
            (50.0, 40.0),
        ] {
            let (panel, contents) = clipped_region(size, pointer_rect(point)).unwrap();
            assert_eq!(panel.origin.x + contents.origin.x + 7.5, point.0);
            assert_eq!(panel.origin.y + contents.origin.y + 6.0, point.1);
            assert!(panel.origin.x >= 0.0 && panel.origin.y >= 0.0);
            assert_eq!(panel.origin.x.fract(), 0.0);
            assert_eq!(panel.origin.y.fract(), 0.0);
            assert!(panel.origin.x + panel.size.width <= size.width);
            assert!(panel.origin.y + panel.size.height <= size.height);
            for diameter in [14.0, 19.25, 26.0, 32.0] {
                let (panel, ring) = clipped_region(size, ripple_rect(point, diameter)).unwrap();
                assert_eq!(
                    panel.origin.x + ring.origin.x + ring.size.width / 2.0,
                    point.0
                );
                assert_eq!(
                    panel.origin.y + ring.origin.y + ring.size.height / 2.0,
                    point.1
                );
            }
        }
        let (panel, contents) =
            clipped_region(CGSize::new(230.0, 408.0), pointer_rect((34.0, 319.0))).unwrap();
        assert_eq!(panel.origin, CGPoint::new(26.0, 313.0));
        assert_eq!(panel.size, CGSize::new(33.0, 31.0));
        assert_eq!(contents.origin, CGPoint::new(0.5, 0.0));
        assert_eq!(contents.size, CGSize::new(32.0, 31.0));
        let png = include_bytes!("pointer.png");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 64);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 62);
    }

    #[test]
    fn covered_drawing_includes_partial_arrows_and_ripples_but_not_distant_windows() {
        let frame = CGRect::new(CGPoint::new(373.0, 1230.0), CGSize::new(673.0, 439.0));
        let paint = Paint::resolve(
            Target {
                pid: 10,
                window: 20,
            },
            Some(frame),
            Some(frame),
            (328.0, 224.0),
            None,
        )
        .unwrap();
        let cover = |x, y, w, h| CGRect::new(CGPoint::new(x, y), CGSize::new(w, h));
        assert!(paint.overlaps(cover(402.0, 1259.0, 673.0, 439.0)));
        assert!(paint.overlaps(cover(720.0, 1450.0, 10.0, 10.0)));
        assert!(!paint.overlaps(cover(100.0, 100.0, 200.0, 200.0)));
        assert!(!paint.overlaps(cover(730.0, 1450.0, 10.0, 10.0)));
        let ripple = Paint {
            ripple: Some((328.0, 224.0, RIPPLE / 2)),
            ..paint
        };
        assert!(!paint.overlaps(cover(686.0, 1450.0, 5.0, 5.0)));
        assert!(ripple.overlaps(cover(686.0, 1450.0, 5.0, 5.0)));
        let expired = Paint {
            ripple: Some((328.0, 224.0, RIPPLE)),
            ..paint
        };
        assert!(!expired.overlaps(cover(686.0, 1450.0, 5.0, 5.0)));
    }

    #[test]
    fn only_cursor_helper_processes_are_excluded_from_covering_windows() {
        let args = |values: &[&str]| values.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_cursor_helper(&args(&[
            "/alternate/qracer",
            "daemon",
            "cursor-overlay"
        ])));
        assert!(!is_cursor_helper(&args(&["/app", "daemon", "serve"])));
        assert!(!is_cursor_helper(&args(&["/app", "cursor-overlay"])));
        assert!(!is_cursor_helper(&[]));
    }

    #[test]
    fn a_shrunk_window_keeps_the_hotspot_inside_without_changing_valid_points() {
        assert_eq!(
            visible_point((50.0, 80.0), CGSize::new(100.0, 100.0)),
            (50.0, 80.0)
        );
        assert_eq!(
            visible_point((50.0, 80.0), CGSize::new(20.0, 30.0)),
            (19.5, 29.5)
        );
        assert_eq!(
            visible_point((-5.0, -3.0), CGSize::new(20.0, 30.0)),
            (0.0, 0.0)
        );
        assert_eq!(visible_point((0.0, 0.0), CGSize::new(0.0, 0.0)), (0.0, 0.0));
    }
}
