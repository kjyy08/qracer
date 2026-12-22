use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use objc2::AllocAnyThread;
use objc2::rc::Retained;
#[cfg(test)]
use objc2_core_foundation::CFData;
use objc2_core_foundation::{
    CFDictionary, CFMutableData, CFNumber, CFRetained, CFString, CFType, CGRect,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGDisplayBounds,
    CGDisplayCopyDisplayMode, CGDisplayMode, CGError, CGGetActiveDisplayList, CGImage,
    CGImageAlphaInfo, CGMainDisplayID, CGRectMakeWithDictionaryRepresentation,
    CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID, kCGWindowAlpha,
    kCGWindowBounds, kCGWindowLayer, kCGWindowNumber, kCGWindowOwnerPID,
};
use objc2_foundation::NSError;
use objc2_image_io::CGImageDestination;
#[cfg(test)]
use objc2_image_io::CGImageSource;
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStreamConfiguration, SCWindow,
};
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};

use crate::policy::Permission;

/// The window to capture, as AX sees it (global points, top-left origin).
#[derive(Debug, Clone)]
pub struct WindowSpec {
    pub pid: i32,
    pub frame: CGRect,
    pub title: Option<String>,
    pub window_id: Option<u32>,
}

pub struct Captured {
    pub png: Vec<u8>,
    pub annotated: Option<Vec<u8>>,
    pub width: usize,
    pub height: usize,
    pub notes: Vec<Value>,
    pub scale: f64,
    pub window: CGRect,
    pub region: Option<CGRect>,
}

struct Sent<T>(T);
unsafe impl<T> Send for Sent<T> {}

fn recording_buffer_status(is_new: bool, idle: bool, black: bool, age_ms: u64) -> &'static str {
    if black {
        "black_frame"
    } else if !is_new && idle {
        "source_idle"
    } else if !is_new && age_ms <= 500 {
        "cached_recent"
    } else if age_ms > 500 {
        "no_new_frame"
    } else {
        "frame"
    }
}

fn capture_failure(code: isize, description: String, executable: &std::path::Path) -> Error {
    use objc2_screen_capture_kit::SCStreamErrorCode as Code;
    if code == Code::UserDeclined.0 {
        return Permission::ScreenRecording.denied(executable);
    }
    let (class, reason) = if code == Code::UserStopped.0 {
        (ErrorCode::PermissionDenied, "capture_stopped_by_user")
    } else if code == Code::MissingEntitlements.0 {
        (ErrorCode::PermissionDenied, "capture_missing_entitlements")
    } else if code == Code::SystemStoppedStream.0 {
        (ErrorCode::StaleRef, "capture_stopped_by_system")
    } else if code == Code::NoCaptureSource.0 {
        (ErrorCode::StaleRef, "capture_source_unavailable")
    } else {
        (ErrorCode::AdapterFailed, "capture_failed")
    };
    Error::new(class, description).with_details(json!({"reason":reason,"sc_error":code}))
}

fn sc_error(what: &str, error: *mut NSError, executable: &std::path::Path) -> Error {
    // SAFETY: the handler's error is null or a valid NSError.
    match unsafe { error.as_ref() } {
        Some(error) => capture_failure(
            error.code(),
            format!("{what}: {}", error.localizedDescription()),
            executable,
        ),
        None => Error::adapter_failed(format!("{what}: no result"))
            .with_details(json!({"reason": "capture_failed"})),
    }
}

fn wait<T>(answer: mpsc::Receiver<Result<T>>, limit: Duration, what: &str) -> Result<T> {
    answer.recv_timeout(limit).unwrap_or_else(|_| {
        Err(Error::new(
            ErrorCode::Timeout,
            format!("{what} did not finish within {} ms", limit.as_millis()),
        ))
    })
}

fn shareable_content(
    limit: Duration,
    executable: &std::path::Path,
) -> Result<Retained<SCShareableContent>> {
    let (send, answer) = mpsc::channel::<Result<Sent<Retained<SCShareableContent>>>>();
    let send = Mutex::new(Some(send));
    let executable = executable.to_owned();
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let Some(send) = send.lock().ok().and_then(|mut s| s.take()) else {
                return;
            };
            // SAFETY: the handler's content is null or a valid object; retain
            // it beyond the handler.
            let result = match unsafe { Retained::retain(content) } {
                Some(content) => Ok(Sent(content)),
                None => Err(sc_error("listing windows", error, &executable)),
            };
            let _ = send.send(result);
        },
    );
    // SAFETY: the handler is retained by ScreenCaptureKit until it runs.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, true, &handler,
        );
    }
    wait(answer, limit, "listing windows").map(|sent| sent.0)
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 2.0
}

fn same_frame(a: CGRect, b: CGRect) -> bool {
    close(a.origin.x, b.origin.x)
        && close(a.origin.y, b.origin.y)
        && close(a.size.width, b.size.width)
        && close(a.size.height, b.size.height)
}

/// Prefer the AX window ID. Match frame and title only when AX supplied no ID.
fn find_window(content: &SCShareableContent, spec: &WindowSpec) -> Option<Retained<SCWindow>> {
    // SAFETY: plain getters of a valid object.
    let windows: Vec<Retained<SCWindow>> = unsafe { content.windows() }
        .iter()
        .filter(|w| unsafe {
            w.owningApplication()
                .is_some_and(|app| app.processID() == spec.pid)
                && w.windowLayer() == 0
        })
        .collect();
    if let Some(id) = spec.window_id {
        return windows.into_iter().find(|w| unsafe { w.windowID() } == id);
    }
    if let Some(w) = windows
        .iter()
        .find(|w| same_frame(unsafe { w.frame() }, spec.frame))
    {
        return Some(w.clone());
    }
    let title = spec.title.as_deref()?;
    windows
        .into_iter()
        .find(|w| unsafe { w.title() }.is_some_and(|t| t.to_string() == title))
}

/// Number of on-screen windows of other apps above `window` that overlap it.
fn windows_above(window_id: u32, frame: CGRect, pid: i32) -> usize {
    let Some(list) =
        CGWindowListCopyWindowInfo(CGWindowListOption::OptionOnScreenAboveWindow, window_id)
    else {
        return 0;
    };
    // SAFETY: CGWindowListCopyWindowInfo returns an array of dictionaries
    // with CFString keys; items are only read and downcast.
    let list = unsafe { list.cast_unchecked::<CFType>() };
    list.iter()
        .filter_map(|item| item.downcast::<CFDictionary>().ok())
        .filter(|info| {
            // SAFETY: keys are CFStrings, values only read and downcast.
            let info = unsafe { info.cast_unchecked::<CFString, CFType>() };
            let number = |key: &CFString| {
                info.get(key)
                    .and_then(|v| v.downcast_ref::<CFNumber>().and_then(|n| n.as_i64()))
            };
            // SAFETY: framework constants.
            let (layer, owner) = unsafe { (number(kCGWindowLayer), number(kCGWindowOwnerPID)) };
            if layer != Some(0) || owner == Some(i64::from(pid)) {
                return false;
            }
            // SAFETY: framework constant.
            let Some(bounds) = (unsafe { info.get(kCGWindowBounds) })
                .and_then(|v| v.downcast::<CFDictionary>().ok())
            else {
                return false;
            };
            let mut rect = CGRect::ZERO;
            // SAFETY: `rect` is a valid out pointer.
            let ok = unsafe { CGRectMakeWithDictionaryRepresentation(Some(&bounds), &mut rect) };
            ok && intersects(rect, frame)
        })
        .count()
}

fn window_infos(
    options: CGWindowListOption,
    relative: u32,
) -> Vec<CFRetained<CFDictionary<CFString, CFType>>> {
    let Some(list) = CGWindowListCopyWindowInfo(options, relative) else {
        return Vec::new();
    };
    // SAFETY: as in `windows_above`.
    let list = unsafe { list.cast_unchecked::<CFType>() };
    list.iter()
        .filter_map(|item| item.downcast::<CFDictionary>().ok())
        // SAFETY: keys are CFStrings, values only read and downcast.
        .map(|info| unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(info) })
        .collect()
}

fn info_number(info: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<f64> {
    info.get(key)
        .and_then(|v| v.downcast_ref::<CFNumber>().and_then(|n| n.as_f64()))
}

fn info_bounds(info: &CFDictionary<CFString, CFType>) -> Option<CGRect> {
    // SAFETY: framework constant.
    let bounds = unsafe { info.get(kCGWindowBounds) }?
        .downcast::<CFDictionary>()
        .ok()?;
    let mut rect = CGRect::ZERO;
    // SAFETY: `rect` is a valid out pointer.
    unsafe { CGRectMakeWithDictionaryRepresentation(Some(&bounds), &mut rect) }.then_some(rect)
}

pub fn single_window_spec(pid: i32) -> Result<WindowSpec> {
    let windows: Vec<_> = window_infos(CGWindowListOption::OptionOnScreenOnly, kCGNullWindowID)
        .into_iter()
        .filter(|info| unsafe {
            info_number(info, kCGWindowOwnerPID) == Some(f64::from(pid))
                && info_number(info, kCGWindowLayer) == Some(0.0)
        })
        .collect();
    if windows.len() != 1 {
        return Err(Error::adapter_failed(
            "system capture needs exactly one on-screen target window when AX is unavailable",
        )
        .with_details(
            json!({"reason":"window_not_on_screen_or_ambiguous", "windows":windows.len()}),
        ));
    }
    let window = &windows[0];
    Ok(WindowSpec {
        pid,
        frame: info_bounds(window).ok_or_else(|| Error::adapter_failed("window has no bounds"))?,
        title: None,
        window_id: unsafe { info_number(window, kCGWindowNumber) }.map(|n| n as u32),
    })
}

pub fn window_number(pid: i32, frame: CGRect) -> Option<u32> {
    window_infos(CGWindowListOption::OptionAll, kCGNullWindowID)
        .iter()
        .find(|info| {
            // SAFETY: framework constants.
            let (owner, layer) = unsafe {
                (
                    info_number(info, kCGWindowOwnerPID),
                    info_number(info, kCGWindowLayer),
                )
            };
            owner == Some(f64::from(pid))
                && layer == Some(0.0)
                && info_bounds(info).is_some_and(|b| same_frame(b, frame))
        })
        // SAFETY: framework constant.
        .and_then(|info| unsafe { info_number(info, kCGWindowNumber) })
        .map(|n| n as u32)
}

pub fn overlay_frame(pid: i32, window_id: u32) -> Option<CGRect> {
    window_infos(CGWindowListOption::OptionOnScreenOnly, kCGNullWindowID)
        .iter()
        .find(|info| unsafe {
            info_number(info, kCGWindowNumber) == Some(f64::from(window_id))
                && info_number(info, kCGWindowOwnerPID) == Some(f64::from(pid))
                && info_number(info, kCGWindowLayer) == Some(0.0)
        })
        .and_then(|info| info_bounds(info))
}

#[derive(Clone, Copy)]
pub struct OverlayWindow {
    pub pid: i32,
    pub window: u32,
    pub frame: CGRect,
    layer: f64,
    alpha: f64,
}

pub struct OverlayScene {
    pub window: u32,
    pub frame: CGRect,
    pub above: Vec<OverlayWindow>,
}

fn overlay_scene_from_windows(
    pid: i32,
    window_id: u32,
    windows: &[OverlayWindow],
    modal_frame: Option<CGRect>,
) -> Option<OverlayScene> {
    let index = windows
        .iter()
        .position(|window| {
            window.pid == pid
                && window.window == window_id
                && window.layer == 0.0
                && window.alpha > 0.0
        })
        .or_else(|| {
            let frame = modal_frame?;
            let mut candidates = windows.iter().enumerate().filter(|(_, window)| {
                window.pid == pid
                    && window.layer == 0.0
                    && window.alpha > 0.0
                    && modal_backing_frame(frame, window.frame)
            });
            let (index, _) = candidates.next()?;
            candidates.next().is_none().then_some(index)
        })?;
    let above = windows[..index]
        .iter()
        .filter(|window| (0.0..=25.0).contains(&window.layer) && window.alpha > 0.0)
        .copied()
        .collect();
    Some(OverlayScene {
        window: windows[index].window,
        frame: windows[index].frame,
        above,
    })
}

fn modal_backing_frame(logical: CGRect, surface: CGRect) -> bool {
    let margins = [
        logical.origin.x - surface.origin.x,
        logical.origin.y - surface.origin.y,
        surface.origin.x + surface.size.width - logical.origin.x - logical.size.width,
        surface.origin.y + surface.size.height - logical.origin.y - logical.size.height,
    ];
    margins
        .iter()
        .all(|margin| *margin > 0.0 && (*margin - margins[0]).abs() <= 1.0)
}

pub fn overlay_scene(
    pid: i32,
    window_id: u32,
    modal_frame: Option<CGRect>,
) -> Option<OverlayScene> {
    let windows = window_infos(CGWindowListOption::OptionOnScreenOnly, kCGNullWindowID)
        .iter()
        .filter_map(|info| {
            let (layer, alpha, owner, number) = unsafe {
                (
                    info_number(info, kCGWindowLayer)?,
                    info_number(info, kCGWindowAlpha).unwrap_or(1.0),
                    info_number(info, kCGWindowOwnerPID)?,
                    info_number(info, kCGWindowNumber)?,
                )
            };
            let frame = info_bounds(info)?;
            (frame.size.width > 0.0 && frame.size.height > 0.0).then_some(OverlayWindow {
                pid: owner as i32,
                window: number as u32,
                frame,
                layer,
                alpha,
            })
        })
        .collect::<Vec<_>>();
    overlay_scene_from_windows(pid, window_id, &windows, modal_frame)
}

pub fn child_windows(pid: i32, above: u32) -> Vec<(u32, CGRect)> {
    window_infos(CGWindowListOption::OptionOnScreenAboveWindow, above)
        .iter()
        .filter_map(|info| {
            let owner = unsafe { info_number(info, kCGWindowOwnerPID) }?;
            if owner as i32 != pid {
                return None;
            }
            let alpha = unsafe { info_number(info, kCGWindowAlpha) }.unwrap_or(1.0);
            if alpha <= 0.0 {
                return None;
            }
            Some((
                unsafe { info_number(info, kCGWindowNumber) }? as u32,
                info_bounds(info)?,
            ))
        })
        .collect()
}

pub fn hit_window(
    pid: i32,
    above: u32,
    point: qracer_core::adapter::WindowPoint,
) -> Option<(u32, CGRect)> {
    #[cfg(test)]
    if crate::ax::fake::active() {
        return None;
    }
    window_infos(CGWindowListOption::OptionOnScreenAboveWindow, above)
        .iter()
        .find_map(|info| {
            let owner = unsafe { info_number(info, kCGWindowOwnerPID) }?;
            let alpha = unsafe { info_number(info, kCGWindowAlpha) }.unwrap_or(1.0);
            let frame = info_bounds(info)?;
            if owner as i32 != pid
                || alpha <= 0.0
                || point.x < frame.origin.x
                || point.y < frame.origin.y
                || point.x >= frame.origin.x + frame.size.width
                || point.y >= frame.origin.y + frame.size.height
            {
                return None;
            }
            let number = unsafe { info_number(info, kCGWindowNumber) }? as u32;
            Some((number, frame))
        })
}

pub fn covers_above(window_id: u32) -> Vec<CGRect> {
    window_infos(CGWindowListOption::OptionOnScreenAboveWindow, window_id)
        .iter()
        .filter(|info| {
            // SAFETY: framework constants.
            let (layer, alpha) = unsafe {
                (
                    info_number(info, kCGWindowLayer),
                    info_number(info, kCGWindowAlpha),
                )
            };
            layer.is_some_and(|l| (0.0..=25.0).contains(&l)) && alpha != Some(0.0)
        })
        .filter_map(|info| info_bounds(info))
        .collect()
}

/// Whether no part of `frame` is visible on any display.
pub fn fully_covered(frame: CGRect, covers: &[CGRect]) -> bool {
    let bounds = |rect: &CGRect| qracer_core::adapter::Bounds {
        x: rect.origin.x,
        y: rect.origin.y,
        w: rect.size.width,
        h: rect.size.height,
    };
    let screens: Vec<_> = display_ids()
        .into_iter()
        .map(|id| bounds(&CGDisplayBounds(id)))
        .collect();
    let covers: Vec<_> = covers.iter().map(bounds).collect();
    crate::visibility::visible_area(&bounds(&frame), &screens, &covers) == 0.0
}

pub fn screens_with_scale() -> Vec<(CGRect, f64)> {
    #[cfg(test)]
    if crate::ax::fake::active() {
        return vec![(
            CGRect::new(
                objc2_core_foundation::CGPoint::new(0.0, 0.0),
                objc2_core_foundation::CGSize::new(1920.0, 1080.0),
            ),
            2.0,
        )];
    }
    display_ids()
        .into_iter()
        .map(|id| {
            let bounds = CGDisplayBounds(id);
            let mode = CGDisplayCopyDisplayMode(id);
            let points = CGDisplayMode::width(mode.as_deref()) as f64;
            let pixels = CGDisplayMode::pixel_width(mode.as_deref()) as f64;
            let scale = if points > 0.0 { pixels / points } else { 1.0 };
            (bounds, scale)
        })
        .collect()
}

fn display_ids() -> Vec<u32> {
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    // SAFETY: `ids` holds 16 entries and `count` is a valid out pointer.
    let error = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if error != CGError::Success {
        return vec![CGMainDisplayID()];
    }
    ids[..count as usize].to_vec()
}

fn intersection(a: CGRect, b: CGRect) -> CGRect {
    let x = a.origin.x.max(b.origin.x);
    let y = a.origin.y.max(b.origin.y);
    let right = (a.origin.x + a.size.width).min(b.origin.x + b.size.width);
    let bottom = (a.origin.y + a.size.height).min(b.origin.y + b.size.height);
    CGRect::new(
        objc2_core_foundation::CGPoint::new(x, y),
        objc2_core_foundation::CGSize::new((right - x).max(0.0), (bottom - y).max(0.0)),
    )
}

fn intersects(a: CGRect, b: CGRect) -> bool {
    a.origin.x < b.origin.x + b.size.width
        && b.origin.x < a.origin.x + a.size.width
        && a.origin.y < b.origin.y + b.size.height
        && b.origin.y < a.origin.y + a.size.height
}

fn png(image: &CGImage) -> Result<Vec<u8>> {
    let failed = || {
        Error::adapter_failed("could not encode the screenshot as PNG")
            .with_details(json!({"reason": "encode_failed"}))
    };
    let data = CFMutableData::new(None, 0).ok_or_else(failed)?;
    let kind = CFString::from_static_str("public.png");
    // SAFETY: valid data, type and image; one image is added.
    unsafe {
        let destination =
            CGImageDestination::with_data(&data, &kind, 1, None).ok_or_else(failed)?;
        destination.add_image(image, None);
        if !destination.finalize() {
            return Err(failed());
        }
    }
    Ok(data.to_vec())
}

/// Captures the window of `spec`, cropped to `crop` (global points) when
/// given. Blocking.
pub fn capture(
    spec: &WindowSpec,
    crop: Option<CGRect>,
    mark: Option<(f64, f64)>,
    limit: Duration,
    executable: &std::path::Path,
    session: &mut CaptureSession,
) -> Result<Captured> {
    #[cfg(test)]
    if crate::ax::fake::active() {
        panic!("system capture must never reach the native backend in fake AX tests");
    }
    // ScreenCaptureKit's window filter asserts (aborting the process) when
    // this process has no window server connection yet, as in a daemon
    // that has posted no event and drawn nothing. Asking for the main
    // display opens that connection; it is a no-op afterwards.
    let _ = CGMainDisplayID();
    objc2::rc::autoreleasepool(|_| {
        let result = capture_inner(spec, crop, mark, limit, executable, session);
        if result.is_err() {
            let _ = session.close();
        }
        result
    })
}

struct Raw {
    image: CFRetained<CGImage>,
    scale: f64,
    window: CGRect,
}

fn not_on_screen(spec: &WindowSpec) -> Error {
    Error::adapter_failed(
        "the window is not on screen (minimized, hidden, on another Space or not yet shown), so \
         it cannot be captured",
    )
    .with_details(json!({
        "reason": "window_not_on_screen",
        "pid": spec.pid,
        "title": spec.title,
    }))
}

fn occlusion_note(window_id: u32, frame: CGRect, pid: i32) -> Option<Value> {
    let covered = windows_above(window_id, frame, pid);
    (covered > 0).then(|| {
        json!({
            "occluded": true,
            "windows_above": covered,
            "note": "other windows overlap this one; the capture shows the window's own content, not what is visible on screen",
        })
    })
}

#[cfg(test)]
fn decode_png(data: &[u8]) -> Option<CFRetained<CGImage>> {
    let data = CFData::from_bytes(data);
    // SAFETY: valid data; no options.
    unsafe { CGImageSource::with_data(&data, None)?.image_at_index(0, None) }
}

pub fn rgba(image: &CGImage) -> Option<(Vec<u8>, usize, usize)> {
    let (width, height) = (CGImage::width(Some(image)), CGImage::height(Some(image)));
    if width == 0 || height == 0 {
        return None;
    }
    let mut pixels = vec![0u8; width * height * 4];
    let space = CGColorSpace::new_device_rgb()?;
    // SAFETY: `pixels` holds height rows of width * 4 bytes and outlives
    // the context.
    let context = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }?;
    CGContext::draw_image(
        Some(&context),
        CGRect::new(
            objc2_core_foundation::CGPoint::ZERO,
            objc2_core_foundation::CGSize::new(width as f64, height as f64),
        ),
        Some(image),
    );
    drop(context);
    Some((pixels, width, height))
}

fn annotate(image: &CGImage, at: (f64, f64), scale: f64) -> Option<CFRetained<CGImage>> {
    let (mut pixels, width, height) = rgba(image)?;
    let space = CGColorSpace::new_device_rgb()?;
    // SAFETY: `pixels` holds height rows of width * 4 bytes and outlives
    // the context.
    let context = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }?;
    let unit = scale.max(1.0);
    let (x, y) = (at.0, height as f64 - at.1);
    let circle = |radius: f64| {
        CGRect::new(
            objc2_core_foundation::CGPoint::new(x - radius, y - radius),
            objc2_core_foundation::CGSize::new(radius * 2.0, radius * 2.0),
        )
    };
    let c = Some(&*context);
    CGContext::set_line_width(c, 4.0 * unit);
    CGContext::set_rgb_stroke_color(c, 1.0, 1.0, 1.0, 0.95);
    CGContext::stroke_ellipse_in_rect(c, circle(11.0 * unit));
    CGContext::set_line_width(c, 2.0 * unit);
    CGContext::set_rgb_stroke_color(c, 1.0, 0.35, 0.1, 1.0);
    CGContext::stroke_ellipse_in_rect(c, circle(11.0 * unit));
    CGContext::set_rgb_fill_color(c, 1.0, 0.35, 0.1, 0.9);
    CGContext::fill_ellipse_in_rect(c, circle(3.0 * unit));
    let annotated = CGBitmapContextCreateImage(c);
    drop(context);
    annotated
}

fn black_pixels(pixels: &[u8]) -> bool {
    !pixels.is_empty() && pixels.chunks_exact(4).all(|pixel| pixel[..3] == [0, 0, 0])
}

fn shrunk_extent(rgba: &[u8], width: usize, height: usize, scale: f64) -> Option<(usize, usize)> {
    if scale < 1.5 || width < 8 || height < 8 {
        return None;
    }
    let w = (width as f64 / scale).round() as usize;
    let h = (height as f64 / scale).round() as usize;
    let edge = (scale.ceil() as usize).max(2);
    let alpha = |x: usize, y: usize| rgba[(y * width + x) * 4 + 3];
    let outside = (0..height).any(|y| {
        let from = if y < h + edge { w + edge } else { 0 };
        (from..width).any(|x| alpha(x, y) != 0)
    });
    if outside {
        return None;
    }
    let inside = (0..h.min(height)).any(|y| (0..w.min(width)).any(|x| alpha(x, y) != 0));
    inside.then_some((w, h))
}

fn capture_inner(
    spec: &WindowSpec,
    crop: Option<CGRect>,
    mark: Option<(f64, f64)>,
    limit: Duration,
    executable: &std::path::Path,
    session: &mut CaptureSession,
) -> Result<Captured> {
    let mut notes = Vec::new();
    let raw = session.frame(spec, limit, executable, &mut notes)?;
    let Raw {
        image,
        mut scale,
        window: window_frame,
    } = raw;
    let (width, height) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
    if width == 0 || height == 0 {
        return Err(Error::adapter_failed("the capture is empty (zero size)")
            .with_details(json!({"reason": "empty_image", "width": width, "height": height})));
    }
    if rgba(&image).is_some_and(|(pixels, _, _)| black_pixels(&pixels)) {
        notes.push(json!({"stale": true, "reason": "black_frame"}));
    }
    let shrunk = rgba(&image).and_then(|(pixels, w, h)| shrunk_extent(&pixels, w, h, scale));
    let image = match shrunk {
        None => image,
        Some((w, h)) => {
            let rect = CGRect::new(
                objc2_core_foundation::CGPoint::ZERO,
                objc2_core_foundation::CGSize::new(w as f64, h as f64),
            );
            let Some(cropped) = CGImage::with_image_in_rect(Some(&image), rect) else {
                return Err(Error::adapter_failed("could not crop a 1x capture")
                    .with_details(json!({"reason": "crop_failed"})));
            };
            notes.push(json!({
                "reason": "surface_scale_mismatch",
                "canvas": {"width": width, "height": height, "scale": scale},
                "surface": {"width": w, "height": h, "scale": 1.0},
                "note": "the window drew at 1x into a larger canvas; the capture keeps only the drawn part",
            }));
            scale = 1.0;
            cropped
        }
    };
    let (width, height) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
    let mut region = None;
    let image = match crop {
        None => image,
        Some(crop) => {
            let full = CGRect::new(
                objc2_core_foundation::CGPoint::ZERO,
                objc2_core_foundation::CGSize::new(width as f64, height as f64),
            );
            let rect = CGRect::new(
                objc2_core_foundation::CGPoint::new(
                    ((crop.origin.x - spec.frame.origin.x) * scale).floor(),
                    ((crop.origin.y - spec.frame.origin.y) * scale).floor(),
                ),
                objc2_core_foundation::CGSize::new(
                    (crop.size.width * scale).ceil(),
                    (crop.size.height * scale).ceil(),
                ),
            );
            let rect = intersection(rect, full);
            if rect.size.width < 1.0 || rect.size.height < 1.0 {
                return Err(Error::adapter_failed(
                    "the element is outside its window's visible area or has no size",
                )
                .with_details(json!({"reason": "element_outside_window"})));
            }
            region = Some(CGRect::new(
                objc2_core_foundation::CGPoint::new(rect.origin.x / scale, rect.origin.y / scale),
                objc2_core_foundation::CGSize::new(
                    rect.size.width / scale,
                    rect.size.height / scale,
                ),
            ));
            CGImage::with_image_in_rect(Some(&image), rect).ok_or_else(|| {
                Error::adapter_failed("could not crop the capture to the element")
                    .with_details(json!({"reason": "crop_failed"}))
            })?
        }
    };
    let (width, height) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
    if width == 0 || height == 0 {
        return Err(Error::adapter_failed("the cropped capture is empty")
            .with_details(json!({"reason": "empty_image"})));
    }
    let annotated = match mark {
        None => None,
        Some((x, y)) => {
            let (left, top) = region.map_or((0.0, 0.0), |r| (r.origin.x, r.origin.y));
            let at = ((x - left) * scale, (y - top) * scale);
            let inside =
                (0.0..width as f64).contains(&at.0) && (0.0..height as f64).contains(&at.1);
            if inside {
                annotate(&image, at, scale)
                    .map(|image| png(&image))
                    .transpose()?
            } else {
                notes.push(json!({"reason": "pointer_outside_shot", "pointer": {"x": x, "y": y}}));
                None
            }
        }
    };
    Ok(Captured {
        png: png(&image)?,
        annotated,
        width,
        height,
        notes,
        scale,
        window: window_frame,
        region,
    })
}

use objc2::runtime::{NSObject, ProtocolObject};
use objc2::{DefinedClass, define_class, msg_send};
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::*;
use objc2_foundation::NSObjectProtocol;
use objc2_screen_capture_kit::{SCStream, SCStreamDelegate, SCStreamOutput, SCStreamOutputType};
use std::sync::{Arc, Condvar};

#[derive(Default)]
struct FrameState {
    image: Option<Sent<CFRetained<CGImage>>>,
    seq: u64,
    error: Option<Error>,
    stopped: bool,
    received_at: Option<std::time::Instant>,
    status: Option<i64>,
    received_mono_ms: Option<u64>,
    captured_mono_ms: Option<u64>,
    size: (usize, usize),
}

struct FrameIvars {
    state: Arc<(Mutex<FrameState>, Condvar)>,
    cleanup: Arc<StreamCleanup>,
    executable: std::path::PathBuf,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = FrameIvars]
    struct FrameOutput;
    unsafe impl NSObjectProtocol for FrameOutput {}
    unsafe impl SCStreamDelegate for FrameOutput {
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn stopped(&self, stream: &SCStream, error: &NSError) {
            objc2::rc::autoreleasepool(|_| {
                let (lock, ready) = &*self.ivars().state;
                if let Ok(mut state) = lock.lock() {
                    state.stopped = true;
                    state.error = Some(sc_error(
                        "capture stream stopped",
                        error as *const NSError as *mut NSError,
                        &self.ivars().executable,
                    ));
                    ready.notify_all();
                }
                let _ = self.ivars().cleanup.run(
                    true,
                    || Ok(()),
                    || {
                        unsafe {
                            stream.removeStreamOutput_type_error(
                                ProtocolObject::from_ref(self),
                                SCStreamOutputType::Screen,
                            )
                        }
                        .map_err(|e| Error::adapter_failed(e.to_string()))
                    },
                );
            });
        }
    }
    unsafe impl SCStreamOutput for FrameOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            let received_at = std::time::Instant::now();
            let received_mono_ms = qracer_core::adapter::monotonic_ms();
            if kind != SCStreamOutputType::Screen {
                return;
            }
            if !unsafe { sample.is_valid() } {
                return;
            }
            let captured_mono_ms = unsafe {
                let sample_time = sample.presentation_time_stamp().seconds();
                let host_time = objc2_core_media::CMClock::host_time_clock()
                    .time()
                    .seconds();
                qracer_core::adapter::capture_time_lower_bound(
                    sample_time,
                    host_time,
                    received_mono_ms,
                )
            };
            let status =
                unsafe { sample.sample_attachments_array(false) }.and_then(|attachments| {
                    let attachments = unsafe { attachments.cast_unchecked::<CFType>() };
                    let item = attachments.iter().next()?;
                    let dictionary = item.downcast::<CFDictionary>().ok()?;
                    let dictionary = unsafe { dictionary.cast_unchecked::<CFString, CFType>() };
                    let key: &CFString = unsafe {
                        &*(objc2_screen_capture_kit::SCStreamFrameInfoStatus
                            as *const objc2_foundation::NSString
                            as *const CFString)
                    };
                    dictionary
                        .get(key)
                        .and_then(|value| value.downcast_ref::<CFNumber>().and_then(|n| n.as_i64()))
                });
            if let Ok(mut state) = self.ivars().state.0.lock() {
                state.status = status;
            }
            if status != Some(objc2_screen_capture_kit::SCFrameStatus::Complete.0 as i64) {
                return;
            }
            let Some(buffer) = (unsafe { sample.image_buffer() }) else {
                return;
            };
            let pixel: &CVPixelBuffer = &buffer;
            if unsafe { CVPixelBufferLockBaseAddress(pixel, CVPixelBufferLockFlags::ReadOnly) } != 0
            {
                return;
            }
            let image = objc2::rc::autoreleasepool(|_| {
                let space = CGColorSpace::new_device_rgb()?;
                let base = CVPixelBufferGetBaseAddress(pixel);
                if base.is_null() {
                    return None;
                }
                let context = unsafe {
                    CGBitmapContextCreate(
                        base,
                        CVPixelBufferGetWidth(pixel),
                        CVPixelBufferGetHeight(pixel),
                        8,
                        CVPixelBufferGetBytesPerRow(pixel),
                        Some(&space),
                        CGImageAlphaInfo::PremultipliedFirst.0 | (2 << 12),
                    )
                }?;
                CGBitmapContextCreateImage(Some(&context))
            });
            unsafe { CVPixelBufferUnlockBaseAddress(pixel, CVPixelBufferLockFlags::ReadOnly) };
            if let Some(image) = image {
                let (lock, ready) = &*self.ivars().state;
                if let Ok(mut state) = lock.lock() {
                    if state.size != (CGImage::width(Some(&image)), CGImage::height(Some(&image))) {
                        return;
                    }
                    state.image = Some(Sent(image));
                    state.seq += 1;
                    state.received_at = Some(received_at);
                    state.received_mono_ms = Some(received_mono_ms);
                    state.captured_mono_ms = captured_mono_ms;
                    ready.notify_all();
                }
            }
        }
    }
);

struct WindowStream {
    stream: Retained<SCStream>,
    output: Retained<FrameOutput>,
    _queue: dispatch2::DispatchRetained<dispatch2::DispatchQueue>,
    state: Arc<(Mutex<FrameState>, Condvar)>,
    cleanup: Arc<StreamCleanup>,
    executable: std::path::PathBuf,
}

impl WindowStream {
    fn stop(&mut self) -> Result<()> {
        objc2::rc::autoreleasepool(|_| {
            let stopped = self.state.0.lock().map(|s| s.stopped).unwrap_or(false);
            self.cleanup.run(
                stopped,
                || stop_completion(&self.stream, Duration::from_secs(2), &self.executable),
                || {
                    unsafe {
                        self.stream.removeStreamOutput_type_error(
                            ProtocolObject::from_ref(&*self.output),
                            SCStreamOutputType::Screen,
                        )
                    }
                    .map_err(|e| Error::adapter_failed(e.to_string()))
                },
            )
        })
    }
    fn start(&self, limit: Duration) -> Result<()> {
        self.cleanup
            .pending
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (send, receive) = mpsc::channel();
        let (stream, output, queue, cleanup, executable, state) = (
            self.stream.clone(),
            self.output.clone(),
            self._queue.clone(),
            self.cleanup.clone(),
            self.executable.clone(),
            self.state.clone(),
        );
        let handler = RcBlock::new(move |error: *mut NSError| {
            objc2::rc::autoreleasepool(|_| {
                let requested = cleanup.finish_start(error.is_null());
                let result = if error.is_null() {
                    Ok(())
                } else {
                    Err(sc_error("starting capture stream", error, &executable))
                };
                if send.send(result).is_err() || requested {
                    let stopped = state.0.lock().map(|state| state.stopped).unwrap_or(false);
                    let _ = cleanup.run(
                        stopped,
                        || {
                            let (keep_stream, keep_output, keep_queue) =
                                (stream.clone(), output.clone(), queue.clone());
                            let handler = RcBlock::new(move |_: *mut NSError| {
                                objc2::rc::autoreleasepool(|_| {
                                    let _ = (&keep_stream, &keep_output, &keep_queue);
                                });
                            });
                            unsafe {
                                stream.stopCaptureWithCompletionHandler(Some(&handler));
                            }
                            Ok(())
                        },
                        || {
                            unsafe {
                                stream.removeStreamOutput_type_error(
                                    ProtocolObject::from_ref(&*output),
                                    SCStreamOutputType::Screen,
                                )
                            }
                            .map_err(|error| Error::adapter_failed(error.to_string()))
                        },
                    );
                }
            });
        });
        unsafe {
            self.stream
                .startCaptureWithCompletionHandler(Some(&handler));
        }
        wait(receive, limit, "starting capture stream")
    }
}

fn stop_completion(stream: &SCStream, limit: Duration, executable: &std::path::Path) -> Result<()> {
    let (send, receive) = mpsc::channel();
    let executable = executable.to_owned();
    let handler = RcBlock::new(move |error: *mut NSError| {
        objc2::rc::autoreleasepool(|_| {
            let result = if error.is_null() {
                Ok(())
            } else {
                Err(sc_error("capture stream", error, &executable))
            };
            let _ = send.send(result);
        });
    });
    unsafe {
        stream.stopCaptureWithCompletionHandler(Some(&handler));
    }
    wait(receive, limit, "capture stream")
}

#[derive(Default)]
struct StreamCleanup {
    started: std::sync::atomic::AtomicBool,
    attempted: std::sync::atomic::AtomicBool,
    pending: std::sync::atomic::AtomicBool,
    requested: std::sync::atomic::AtomicBool,
}

impl StreamCleanup {
    fn finish_start(&self, started: bool) -> bool {
        self.started
            .store(started, std::sync::atomic::Ordering::SeqCst);
        self.pending
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.requested.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn run(
        &self,
        stopped: bool,
        stop: impl FnOnce() -> Result<()>,
        remove: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if self.pending.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        if self
            .attempted
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return Ok(());
        }
        let stopped = if self.started.load(std::sync::atomic::Ordering::SeqCst) && !stopped {
            stop()
        } else {
            Ok(())
        };
        let removed = remove();
        removed.and(stopped.or_else(|error| {
            if error.details["sc_error"]
                == objc2_screen_capture_kit::SCStreamErrorCode::AttemptToStopStreamState.0
            {
                Ok(())
            } else {
                Err(error)
            }
        }))
    }
}

impl Drop for WindowStream {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct SessionStream<T> {
    value: Option<T>,
    key: Option<(u32, (usize, usize), u64)>,
    starts: u64,
}

impl<T> Default for SessionStream<T> {
    fn default() -> Self {
        Self {
            value: None,
            key: None,
            starts: 0,
        }
    }
}

impl<T> SessionStream<T> {
    fn ensure(
        &mut self,
        key: (u32, (usize, usize), u64),
        create: impl FnOnce() -> Result<T>,
        update: impl FnOnce(&mut T) -> Result<()>,
    ) -> Result<()> {
        if let Some(value) = &mut self.value {
            if self.key != Some(key)
                && let Err(error) = update(value)
            {
                self.value.take();
                self.key = None;
                return Err(error);
            }
        } else {
            self.value = Some(create()?);
            self.starts += 1;
        }
        self.key = Some(key);
        Ok(())
    }
}

#[derive(Default)]
pub struct CaptureSession {
    stream: SessionStream<Sent<WindowStream>>,
    recording_fps: u32,
    recording_size: Option<(f64, f64)>,
    recording_last_sequence: Option<u64>,
    recording_binding: Option<(i32, u32)>,
    recording_pixels: Option<(u64, Vec<u8>, bool)>,
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl CaptureSession {
    pub fn recording_target(&mut self, pid: i32, window: u32, fps: u32) {
        self.recording_fps = fps;
        self.recording_binding = Some((pid, window));
    }

    pub fn recording_frame(
        &mut self,
        pid: i32,
        window_id: u32,
    ) -> Result<qracer_core::adapter::RecordingFrame> {
        objc2::rc::autoreleasepool(|_| {
            if self.recording_binding != Some((pid, window_id))
                || self.stream.key.is_some_and(|key| key.0 != window_id)
            {
                return Err(
                    Error::new(ErrorCode::StaleRef, "recording source window is unknown")
                        .with_details(json!({"reason":"recording_source_unknown"})),
                );
            }
            let scene = overlay_scene(pid, window_id, None).ok_or_else(|| {
                Error::adapter_failed("recording window is unavailable")
                    .with_details(json!({"reason":"window_not_on_screen"}))
            })?;
            let frame = scene.frame;
            if self.stream.value.is_none()
                || self.recording_size.is_some_and(|size| {
                    !close(size.0, frame.size.width) || !close(size.1, frame.size.height)
                })
            {
                self.recording_pixels = None;
                self.recording_last_sequence = None;
                self.frame(
                    &WindowSpec {
                        pid,
                        frame,
                        title: None,
                        window_id: Some(window_id),
                    },
                    Duration::from_millis(200),
                    &crate::apps::executable(),
                    &mut Vec::new(),
                )?;
            }
            let (image, sequence, received_at, received_mono_ms, captured_mono_ms, status, error) = {
                let stream = self.stream.value.as_ref().ok_or_else(|| {
                    Error::new(ErrorCode::Timeout, "recording stream is restarting")
                })?;
                let state = stream
                    .0
                    .state
                    .0
                    .lock()
                    .map_err(|_| Error::adapter_failed("recording frame lock failed"))?;
                (
                    state.image.as_ref().map(|image| image.0.clone()),
                    state.seq,
                    state.received_at,
                    state.received_mono_ms,
                    state.captured_mono_ms,
                    state.status,
                    state.error.clone(),
                )
            };
            if let Some(mut error) = error {
                if error.code != ErrorCode::PermissionDenied {
                    error.code = ErrorCode::StaleRef;
                }
                return Err(error);
            }
            let complete = objc2_screen_capture_kit::SCFrameStatus::Complete.0 as i64;
            let idle = objc2_screen_capture_kit::SCFrameStatus::Idle.0 as i64;
            if !matches!(status,Some(status) if status==complete || status==idle) {
                let reason = match status {
                    Some(status)
                        if status == objc2_screen_capture_kit::SCFrameStatus::Blank.0 as i64 =>
                    {
                        "blank_source"
                    }
                    Some(status)
                        if status
                            == objc2_screen_capture_kit::SCFrameStatus::Suspended.0 as i64 =>
                    {
                        "stream_suspended"
                    }
                    Some(status)
                        if status == objc2_screen_capture_kit::SCFrameStatus::Started.0 as i64 =>
                    {
                        "stream_starting"
                    }
                    Some(status)
                        if status == objc2_screen_capture_kit::SCFrameStatus::Stopped.0 as i64 =>
                    {
                        "recording_stream_stopped"
                    }
                    _ => "recording_source_unknown",
                };
                let code =
                    if ["recording_source_unknown", "recording_stream_stopped"].contains(&reason) {
                        ErrorCode::StaleRef
                    } else {
                        ErrorCode::AdapterFailed
                    };
                return Err(Error::new(code, "recording has no validated source frame")
                    .with_details(json!({"reason":reason})));
            }
            let image =
                image.ok_or_else(|| Error::new(ErrorCode::Timeout, "recording has no frame"))?;
            if captured_mono_ms.is_none() {
                return Err(
                    Error::new(ErrorCode::StaleRef, "recording capture clock is unknown")
                        .with_details(json!({"reason":"recording_source_unknown"})),
                );
            }
            let area = frame.size.width * frame.size.height;
            let (overlapping_windows, covering_windows) =
                scene.above.iter().fold((0, 0), |(overlap, full), other| {
                    let width = (frame.origin.x + frame.size.width)
                        .min(other.frame.origin.x + other.frame.size.width)
                        - frame.origin.x.max(other.frame.origin.x);
                    let height = (frame.origin.y + frame.size.height)
                        .min(other.frame.origin.y + other.frame.size.height)
                        - frame.origin.y.max(other.frame.origin.y);
                    let ratio = width.max(0.0) * height.max(0.0) / area;
                    (
                        overlap + usize::from(ratio > 0.0),
                        full + usize::from(ratio >= 0.8),
                    )
                });
            let is_new = self.recording_last_sequence != Some(sequence);
            self.recording_last_sequence = Some(sequence);
            if self
                .recording_pixels
                .as_ref()
                .is_none_or(|cached| cached.0 != sequence)
            {
                let black = rgba(&image).is_some_and(|(pixels, _, _)| black_pixels(&pixels));
                self.recording_pixels = Some((sequence, png(&image)?, black));
            }
            let (_, png, black) = self.recording_pixels.as_ref().unwrap();
            let age_ms = received_at
                .map(|at| at.elapsed().as_millis() as u64)
                .unwrap_or(u64::MAX);
            let status = recording_buffer_status(is_new, status == Some(idle), *black, age_ms);
            Ok(qracer_core::adapter::RecordingFrame {
                png: png.clone(),
                sequence,
                age_ms,
                status: status.into(),
                geometry: Some(qracer_core::adapter::Bounds {
                    x: frame.origin.x,
                    y: frame.origin.y,
                    w: frame.size.width,
                    h: frame.size.height,
                }),
                scale: Some(CGImage::width(Some(&image)) as f64 / frame.size.width),
                occlusion: Some(qracer_core::adapter::RecordingOcclusion {
                    possible: overlapping_windows > 0,
                    overlapping_windows,
                    covering_windows,
                    fully_covered: fully_covered(
                        frame,
                        &scene.above.iter().map(|w| w.frame).collect::<Vec<_>>(),
                    ),
                }),
                drawn_frame: None,
                received_mono_ms,
                captured_mono_ms,
            })
        })
    }

    pub fn close(&mut self) -> Result<()> {
        objc2::rc::autoreleasepool(|_| {
            self.stream
                .value
                .take()
                .map_or(Ok(()), |mut stream| stream.0.stop())
        })
    }

    fn frame(
        &mut self,
        spec: &WindowSpec,
        limit: Duration,
        executable: &std::path::Path,
        notes: &mut Vec<Value>,
    ) -> Result<Raw> {
        let content = shareable_content(limit, executable)?;
        let window = find_window(&content, spec).ok_or_else(|| not_on_screen(spec))?;
        let filter = unsafe {
            SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window)
        };
        let mut scale = unsafe { f64::from(filter.pointPixelScale()) };
        let rect = unsafe { filter.contentRect() };
        if self.recording_fps > 0 {
            scale *= (1280.0 / (rect.size.width.max(rect.size.height) * scale)).min(1.0);
        }
        let size = (
            (rect.size.width * scale).round() as usize,
            (rect.size.height * scale).round() as usize,
        );
        let id = unsafe { window.windowID() };
        notes.extend(occlusion_note(id, unsafe { window.frame() }, spec.pid));
        let config = unsafe {
            let config = SCStreamConfiguration::new();
            config.setWidth(size.0);
            config.setHeight(size.1);
            config.setShowsCursor(false);
            config.setQueueDepth(2);
            config.setPixelFormat(kCVPixelFormatType_32BGRA);
            config.setMinimumFrameInterval(objc2_core_media::CMTime {
                value: 1,
                timescale: self.recording_fps.max(10) as i32,
                flags: objc2_core_media::CMTimeFlags::Valid,
                epoch: 0,
            });
            config.setIgnoreShadowsSingleWindow(true);
            config
        };
        self.stream.ensure(
            (id, size, scale.to_bits()),
            || {
                let state = Arc::new((
                    Mutex::new(FrameState {
                        size,
                        ..Default::default()
                    }),
                    Condvar::new(),
                ));
                let cleanup = Arc::new(StreamCleanup::default());
                let output = FrameOutput::alloc().set_ivars(FrameIvars {
                    state: state.clone(),
                    cleanup: cleanup.clone(),
                    executable: executable.to_owned(),
                });
                let output: Retained<FrameOutput> = unsafe { msg_send![super(output), init] };
                let stream = unsafe {
                    SCStream::initWithFilter_configuration_delegate(
                        SCStream::alloc(),
                        &filter,
                        &config,
                        Some(ProtocolObject::from_ref(&*output)),
                    )
                };
                let attributes = dispatch2::DispatchQueueAttr::with_autorelease_frequency(
                    None,
                    dispatch2::DispatchAutoReleaseFrequency::WORK_ITEM,
                );
                let queue =
                    dispatch2::DispatchQueue::new("qracer.capture.frames", Some(&attributes));
                unsafe {
                    stream.addStreamOutput_type_sampleHandlerQueue_error(
                        ProtocolObject::from_ref(&*output),
                        SCStreamOutputType::Screen,
                        Some(&queue),
                    )
                }
                .map_err(|e| Error::adapter_failed(e.to_string()))?;
                let session = WindowStream {
                    stream,
                    output,
                    _queue: queue,
                    state,
                    cleanup,
                    executable: executable.to_owned(),
                };
                session.start(limit)?;
                Ok(Sent(session))
            },
            |existing| {
                {
                    let mut state = existing.0.state.0.lock().unwrap();
                    state.size = size;
                    state.image = None;
                    state.received_at = None;
                }
                let executable_owned = executable.to_owned();
                let (send, receive) = mpsc::channel();
                let handler = RcBlock::new(move |error: *mut NSError| {
                    objc2::rc::autoreleasepool(|_| {
                        let _ = send.send(if error.is_null() {
                            Ok(())
                        } else {
                            Err(sc_error(
                                "updating capture stream",
                                error,
                                &executable_owned,
                            ))
                        });
                    });
                });
                unsafe {
                    existing
                        .0
                        .stream
                        .updateContentFilter_completionHandler(&filter, Some(&handler));
                }
                wait(receive, limit, "updating capture filter")?;
                let executable_owned = executable.to_owned();
                let (send, receive) = mpsc::channel();
                let handler = RcBlock::new(move |error: *mut NSError| {
                    objc2::rc::autoreleasepool(|_| {
                        let _ = send.send(if error.is_null() {
                            Ok(())
                        } else {
                            Err(sc_error(
                                "updating capture stream",
                                error,
                                &executable_owned,
                            ))
                        });
                    });
                });
                unsafe {
                    existing
                        .0
                        .stream
                        .updateConfiguration_completionHandler(&config, Some(&handler));
                }
                wait(receive, limit, "updating capture configuration")?;
                existing.0._queue.exec_sync(|| {
                    let mut state = existing.0.state.0.lock().unwrap();
                    state.image = None;
                    state.received_at = None;
                });
                Ok(())
            },
        )?;
        if self.recording_fps > 0 {
            self.recording_size = Some((spec.frame.size.width, spec.frame.size.height));
        }
        let stream = &self.stream.value.as_ref().unwrap().0;
        let (lock, ready) = &*stream.state;
        let state = lock
            .lock()
            .map_err(|_| Error::adapter_failed("frame lock poisoned"))?;
        let seq = state.seq;
        let wait_for = if state.image.is_some() {
            limit.min(Duration::from_millis(200))
        } else {
            limit
        };
        let (state, _) = ready
            .wait_timeout_while(state, wait_for, |s| s.seq == seq && s.error.is_none())
            .map_err(|_| Error::adapter_failed("frame lock poisoned"))?;
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        let age_ms = state.received_at.map(|at| at.elapsed().as_millis());
        if state.seq == seq && state.image.is_some() {
            notes
                .push(json!({"stale": true, "reason": "stream_frame_unchanged", "age_ms": age_ms}));
        }
        notes.push(json!({"capture_stream": {"starts": self.stream.starts, "active": true, "frames": state.seq, "age_ms": age_ms}}));
        let image = state
            .image
            .as_ref()
            .ok_or_else(|| Error::new(ErrorCode::Timeout, "capture stream has no frame"))?
            .0
            .clone();
        Ok(Raw {
            image,
            scale,
            window: unsafe { window.frame() },
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn recent_and_idle_known_buffers_are_not_missing_frames() {
        assert_eq!(
            super::recording_buffer_status(false, false, false, 32),
            "cached_recent"
        );
        assert_eq!(
            super::recording_buffer_status(false, true, false, 88000),
            "source_idle"
        );
        assert_eq!(
            super::recording_buffer_status(false, false, false, 600),
            "no_new_frame"
        );
        assert_eq!(
            super::recording_buffer_status(true, false, true, 3),
            "black_frame"
        );
    }

    #[test]
    fn user_and_system_capture_stops_keep_distinct_error_reasons() {
        use objc2_screen_capture_kit::SCStreamErrorCode as Code;
        let user = super::capture_failure(
            Code::UserStopped.0,
            "stopped".into(),
            std::path::Path::new("/fixture"),
        );
        let system = super::capture_failure(
            Code::SystemStoppedStream.0,
            "stopped".into(),
            std::path::Path::new("/fixture"),
        );
        assert_eq!(user.code, qracer_core::ErrorCode::PermissionDenied);
        assert_eq!(user.details["reason"], "capture_stopped_by_user");
        assert_eq!(system.code, qracer_core::ErrorCode::StaleRef);
        assert_eq!(system.details["reason"], "capture_stopped_by_system");
        assert_ne!(Code::UserStopped.0, Code::AttemptToStopStreamState.0);
    }

    #[test]
    fn session_stream_starts_once_reuses_and_updates_without_restarting() {
        let created = std::cell::Cell::new(0);
        let updated = std::cell::Cell::new(0);
        let mut stream = SessionStream::<u32>::default();
        let original = (1, (200, 100), 1);
        for key in [
            original,
            original,
            (2, (200, 100), 1),
            (2, (300, 100), 1),
            (2, (300, 100), 2),
        ] {
            stream
                .ensure(
                    key,
                    || {
                        created.set(created.get() + 1);
                        Ok(42)
                    },
                    |value| {
                        assert_eq!(*value, 42);
                        updated.set(updated.get() + 1);
                        Ok(())
                    },
                )
                .unwrap();
        }
        assert_eq!((created.get(), updated.get(), stream.starts), (1, 3, 1));
    }

    #[test]
    fn session_stream_propagates_creation_and_update_errors_and_releases_once() {
        struct Resource(std::rc::Rc<std::cell::Cell<usize>>);
        impl Drop for Resource {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let dropped = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut stream = SessionStream::<Resource>::default();
        let key = (1, (200, 100), 1);
        assert_eq!(
            stream
                .ensure(
                    key,
                    || Err(Error::adapter_failed("start error")),
                    |_| unreachable!()
                )
                .unwrap_err()
                .message,
            "start error"
        );
        assert!(stream.value.is_none());
        assert_eq!(stream.starts, 0);
        stream
            .ensure(key, || Ok(Resource(dropped.clone())), |_| unreachable!())
            .unwrap();
        assert_eq!(
            stream
                .ensure(
                    (2, (200, 100), 1),
                    || unreachable!(),
                    |_| Err(Error::adapter_failed("update error"))
                )
                .unwrap_err()
                .message,
            "update error"
        );
        assert!(stream.value.is_none());
        drop(stream);
        assert_eq!(dropped.get(), 1);
    }

    #[test]
    fn cleanup_waits_for_pending_start_then_stops_and_removes_once() {
        let cleanup = StreamCleanup::default();
        cleanup
            .pending
            .store(true, std::sync::atomic::Ordering::SeqCst);
        cleanup
            .run(
                false,
                || panic!("start is pending"),
                || panic!("start is pending"),
            )
            .unwrap();
        assert!(cleanup.finish_start(true));
        let stops = std::cell::Cell::new(0);
        let removals = std::cell::Cell::new(0);
        for _ in 0..2 {
            cleanup
                .run(
                    false,
                    || {
                        stops.set(stops.get() + 1);
                        Ok(())
                    },
                    || {
                        removals.set(removals.get() + 1);
                        Ok(())
                    },
                )
                .unwrap();
        }
        assert_eq!((stops.get(), removals.get()), (1, 1));
    }

    #[test]
    fn concurrent_stop_notification_and_close_remove_output_once() {
        let cleanup = Arc::new(StreamCleanup {
            started: true.into(),
            attempted: false.into(),
            ..Default::default()
        });
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let removed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for stopped in [true, false, false, true] {
                let (cleanup, stops, removed) = (cleanup.clone(), stops.clone(), removed.clone());
                scope.spawn(move || {
                    cleanup
                        .run(
                            stopped,
                            || {
                                stops.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                Ok(())
                            },
                            || {
                                removed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                Ok(())
                            },
                        )
                        .unwrap()
                });
            }
        });
        assert_eq!(removed.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(stops.load(std::sync::atomic::Ordering::Relaxed) <= 1);
    }

    #[test]
    fn black_frame_diagnostics_do_not_classify_colored_or_empty_frames() {
        assert!(black_pixels(&[0, 0, 0, 255, 0, 0, 0, 0]));
        assert!(!black_pixels(&[0, 1, 0, 255]));
        assert!(!black_pixels(&[]));
    }

    #[test]
    fn stream_cleanup_removes_output_after_stop_errors_and_never_repeats() {
        use std::cell::Cell;
        let stops = Cell::new(0);
        let removals = Cell::new(0);
        let cleanup = StreamCleanup {
            started: true.into(),
            attempted: false.into(),
            ..Default::default()
        };
        let result = cleanup.run(
            false,
            || {
                stops.set(stops.get() + 1);
                Err(Error::adapter_failed("stop failed"))
            },
            || {
                removals.set(removals.get() + 1);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(
            cleanup
                .run(
                    false,
                    || {
                        stops.set(stops.get() + 1);
                        Ok(())
                    },
                    || {
                        removals.set(removals.get() + 1);
                        Ok(())
                    }
                )
                .is_ok()
        );
        assert_eq!((stops.get(), removals.get()), (1, 1));
    }

    #[test]
    fn unstarted_and_already_stopped_streams_only_remove_output() {
        for (started, stopped) in [(false, false), (true, true)] {
            let cleanup = StreamCleanup {
                started: started.into(),
                attempted: false.into(),
                ..Default::default()
            };
            let removed = std::cell::Cell::new(false);
            assert!(
                cleanup
                    .run(
                        stopped,
                        || panic!("stop must not be called"),
                        || {
                            removed.set(true);
                            Ok(())
                        }
                    )
                    .is_ok()
            );
            assert!(removed.get());
        }
        let cleanup = StreamCleanup {
            started: true.into(),
            attempted: false.into(),
            ..Default::default()
        };
        assert!(
            cleanup
                .run(
                    false,
                    || Err(Error::adapter_failed("already stopped")
                        .with_details(json!({"sc_error":-3808}))),
                    || Ok(())
                )
                .is_ok()
        );
    }

    use super::*;

    fn canvas(width: usize, height: usize, drawn: (usize, usize)) -> Vec<u8> {
        let mut rgba = vec![0u8; width * height * 4];
        for y in 0..drawn.1 {
            for x in 0..drawn.0 {
                rgba[(y * width + x) * 4 + 3] = 255;
            }
        }
        rgba
    }

    #[test]
    fn a_1x_surface_in_a_2x_canvas_is_found() {
        let rgba = canvas(200, 100, (100, 50));
        assert_eq!(shrunk_extent(&rgba, 200, 100, 2.0), Some((100, 50)));
        let rounded = canvas(200, 100, (98, 49));
        assert_eq!(shrunk_extent(&rounded, 200, 100, 2.0), Some((100, 50)));
    }

    #[test]
    fn a_full_or_empty_canvas_is_left_alone() {
        let full = canvas(200, 100, (200, 100));
        assert_eq!(shrunk_extent(&full, 200, 100, 2.0), None);
        let empty = canvas(200, 100, (0, 0));
        assert_eq!(shrunk_extent(&empty, 200, 100, 2.0), None);
        let mut stray = canvas(200, 100, (100, 50));
        stray[(90 * 200 + 190) * 4 + 3] = 1;
        assert_eq!(shrunk_extent(&stray, 200, 100, 2.0), None);
        let one_x = canvas(200, 100, (100, 50));
        assert_eq!(shrunk_extent(&one_x, 200, 100, 1.0), None);
    }

    #[test]
    fn a_decoded_png_keeps_its_pixels() {
        let rgba_in = canvas(16, 8, (8, 4));
        let space = CGColorSpace::new_device_rgb().unwrap();
        let mut copy = rgba_in.clone();
        // SAFETY: `copy` holds 8 rows of 64 bytes and outlives the context.
        let context = unsafe {
            CGBitmapContextCreate(
                copy.as_mut_ptr().cast(),
                16,
                8,
                8,
                64,
                Some(&space),
                CGImageAlphaInfo::PremultipliedLast.0,
            )
        }
        .unwrap();
        let image = CGBitmapContextCreateImage(Some(&context)).unwrap();
        let encoded = png(&image).unwrap();
        let decoded = decode_png(&encoded).unwrap();
        let (pixels, w, h) = rgba(&decoded).unwrap();
        assert_eq!((w, h), (16, 8));
        assert_eq!(shrunk_extent(&pixels, w, h, 2.0), Some((8, 4)));
    }
}

#[cfg(test)]
mod overlay_scene_tests {
    use super::*;
    use objc2_core_foundation::{CGPoint, CGSize};

    #[test]
    fn modal_dialog_uses_only_a_unique_symmetric_backing_surface() {
        let logical = CGRect::new(CGPoint::new(3410.0, 45.0), CGSize::new(260.0, 219.0));
        let surface = CGRect::new(CGPoint::new(3335.0, -30.0), CGSize::new(410.0, 369.0));
        let window = OverlayWindow {
            pid: 10,
            window: 2,
            frame: surface,
            layer: 0.0,
            alpha: 1.0,
        };
        assert!(overlay_scene_from_windows(10, 1, &[window], None).is_none());
        let scene = overlay_scene_from_windows(10, 1, &[window], Some(logical)).unwrap();
        assert_eq!(scene.window, 2);
        assert!(scene.above.is_empty());
        for invalid in [
            OverlayWindow { pid: 11, ..window },
            OverlayWindow {
                layer: 1.0,
                ..window
            },
            OverlayWindow {
                alpha: 0.0,
                ..window
            },
            OverlayWindow {
                frame: logical,
                ..window
            },
            OverlayWindow {
                frame: CGRect::new(CGPoint::new(3333.0, -30.0), CGSize::new(412.0, 369.0)),
                ..window
            },
        ] {
            assert!(overlay_scene_from_windows(10, 1, &[invalid], Some(logical)).is_none());
        }
        let duplicate = OverlayWindow {
            window: 3,
            ..window
        };
        assert!(overlay_scene_from_windows(10, 1, &[window, duplicate], Some(logical)).is_none());
        let cover = OverlayWindow {
            pid: 20,
            window: 4,
            frame: logical,
            ..window
        };
        let exact = OverlayWindow {
            window: 1,
            frame: logical,
            ..window
        };
        let scene =
            overlay_scene_from_windows(10, 1, &[cover, window, exact], Some(logical)).unwrap();
        assert_eq!(scene.window, 1);
        assert_eq!(scene.above.len(), 2);
        let scene = overlay_scene_from_windows(10, 1, &[cover, window], Some(logical)).unwrap();
        assert_eq!(scene.above[0].window, 4);
    }

    #[test]
    fn covers_are_selected_above_the_target_even_when_an_overlay_is_in_front() {
        let frame = CGRect::new(CGPoint::new(373.0, 1230.0), CGSize::new(673.0, 439.0));
        let window = |pid, window, layer, alpha| OverlayWindow {
            pid,
            window,
            frame,
            layer,
            alpha,
        };
        let windows = [
            window(99, 1, 0.0, 1.0),
            window(10, 2, 0.0, 1.0),
            window(11, 3, 0.0, 0.0),
            window(12, 4, -1.0, 1.0),
            window(401, 8, 2147483630.0, 1.0),
            window(30, 9, 26.0, 1.0),
            window(10, 5, 0.0, 1.0),
            window(20, 6, 0.0, 1.0),
        ];
        let scene = overlay_scene_from_windows(10, 5, &windows, None).unwrap();
        assert_eq!(
            scene.above.iter().map(|w| w.window).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(scene.above[1].pid, 10);
        assert!(overlay_scene_from_windows(10, 7, &windows, None).is_none());
        assert!(overlay_scene_from_windows(11, 3, &windows, None).is_none());
    }
}
