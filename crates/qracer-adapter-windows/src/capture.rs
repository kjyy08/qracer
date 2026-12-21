//! Window screenshots with GDI.
//!
//! | Method | Covered window | Minimized | DirectX / composition content | Used |
//! |---|---|---|---|---|
//! | `PrintWindow(PW_RENDERFULLCONTENT)` | yes | no (refused) | usually; some windows give black | first |
//! | Screen-area crop (`BitBlt` from the screen) | no: shows what is on top | no | yes | when PrintWindow fails or is black and no window of another process above it overlaps it |
//! | Windows Graphics Capture | yes | no | yes | not implemented (needs WinRT, Direct3D and a capture item per window) |
//!
//! The method used, the size, the DPI and why a method was passed over go
//! into the step's notes. A DPI change during the capture is an error.
//! Every DC, bitmap and selection is released by a guard on drop.

use qracer_core::{Error, Result};
use serde_json::{Value, json};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
    SRCCOPY, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::PW_RENDERFULLCONTENT;

use crate::png::Capture;
use crate::policy::{self, ShotMethod};
use crate::win;

struct ScreenDc(HDC);

impl Drop for ScreenDc {
    fn drop(&mut self) {
        // SAFETY: the DC came from GetDC(None) and is released once.
        unsafe {
            ReleaseDC(None, self.0);
        }
    }
}

struct MemoryDc(HDC);

impl Drop for MemoryDc {
    fn drop(&mut self) {
        // SAFETY: the DC came from CreateCompatibleDC and is deleted once.
        unsafe {
            let _ = DeleteDC(self.0);
        }
    }
}

struct Bitmap(HBITMAP);

impl Drop for Bitmap {
    fn drop(&mut self) {
        // SAFETY: the bitmap came from CreateDIBSection, is no longer
        // selected (see `Selected`, dropped first) and is deleted once.
        unsafe {
            let _ = DeleteObject(HGDIOBJ::from(self.0));
        }
    }
}

/// A bitmap selected into a DC; dropping it selects the old object back.
struct Selected {
    dc: HDC,
    old: HGDIOBJ,
}

impl Drop for Selected {
    fn drop(&mut self) {
        // SAFETY: restores the object that was selected before.
        unsafe {
            SelectObject(self.dc, self.old);
        }
    }
}

/// Draws into a fresh top-down 32-bit DIB of `width` x `height` with
/// `draw(memory_dc, screen_dc)` and returns its pixels.
fn with_dib(width: i32, height: i32, draw: impl FnOnce(HDC, HDC) -> Result<()>) -> Result<Capture> {
    let failed = |what: &str| {
        Error::adapter_failed(format!("screenshot: {what} failed"))
            .with_details(json!({"reason": "gdi_failure"}))
    };
    // The outer rectangle PrintWindow draws can differ from the frame that
    // was checked; an empty or huge one is refused before allocating.
    let len = policy::bgra_len(width, height).ok_or_else(|| {
        Error::adapter_failed(format!(
            "screenshot: no image of {width}x{height} can be made"
        ))
        .with_details(json!({"reason": "zero_size", "width": width, "height": height}))
    })?;
    // SAFETY: plain GDI calls; every object is owned by a guard declared in
    // the order it must be released in reverse.
    unsafe {
        let screen = ScreenDc(GetDC(None));
        if screen.0.is_invalid() {
            return Err(failed("GetDC"));
        }
        let memory = MemoryDc(CreateCompatibleDC(Some(screen.0)));
        if memory.0.is_invalid() {
            return Err(failed("CreateCompatibleDC"));
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bitmap = Bitmap(
            CreateDIBSection(Some(memory.0), &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|_| failed("CreateDIBSection"))?,
        );
        if bits.is_null() {
            return Err(failed("CreateDIBSection"));
        }
        let selected = Selected {
            dc: memory.0,
            old: SelectObject(memory.0, HGDIOBJ::from(bitmap.0)),
        };
        draw(memory.0, screen.0)?;
        let _ = GdiFlush();
        let bgra = std::slice::from_raw_parts(bits.cast::<u8>(), len).to_vec();
        drop(selected);
        Ok(Capture {
            width: width as u32,
            height: height as u32,
            bgra,
        })
    }
}

/// The whole window rectangle rendered by the window itself.
fn print_window(hwnd: u64, width: i32, height: i32) -> Result<Capture> {
    with_dib(width, height, |memory, _| {
        // SAFETY: a window handle and a memory DC with a bitmap selected.
        let printed = unsafe {
            PrintWindow(
                win::hwnd_from(hwnd),
                memory,
                PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT),
            )
        };
        if printed.as_bool() {
            Ok(())
        } else {
            Err(Error::adapter_failed("PrintWindow failed")
                .with_details(json!({"reason": "print_window_failed"})))
        }
    })
}

/// A copy of the screen area `rect`.
fn screen_area(rect: &RECT) -> Result<Capture> {
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    with_dib(width, height, |memory, screen| {
        // SAFETY: two DCs and a rectangle inside the DIB.
        unsafe {
            BitBlt(
                memory,
                0,
                0,
                width,
                height,
                Some(screen),
                rect.left,
                rect.top,
                SRCCOPY | CAPTUREBLT,
            )
        }
        .map_err(|e| {
            Error::adapter_failed(format!("screen copy failed: {e}"))
                .with_details(json!({"reason": "gdi_failure"}))
        })
    })
}

/// Whether nothing of another program covers `frame` of `hwnd`: no window
/// of another process above it in z-order overlaps the frame (so a screen
/// crop shows only this program), and the window is on top at its centre
/// and near its corners.
fn uncovered(hwnd: u64, frame: &RECT) -> bool {
    if win::others_above(hwnd, frame) > 0 {
        return false;
    }
    let inset = |a: i32, b: i32| (a + 2).min((a + b) / 2);
    let points = [
        (
            (frame.left + frame.right) / 2,
            (frame.top + frame.bottom) / 2,
        ),
        (
            inset(frame.left, frame.right),
            inset(frame.top, frame.bottom),
        ),
        (frame.right - 3, inset(frame.top, frame.bottom)),
        (inset(frame.left, frame.right), frame.bottom - 3),
        (frame.right - 3, frame.bottom - 3),
    ];
    points
        .iter()
        .all(|(x, y)| win::root_at(*x, *y) == Some(hwnd))
}

/// Captures the visible frame of `hwnd`, or the part `element` of it (a
/// screen rectangle). Returns the pixels and the notes for the step.
pub fn shot(hwnd: u64, element: Option<RECT>) -> Result<(Capture, Value)> {
    if !win::is_window(hwnd) {
        return Err(Error::new(
            qracer_core::ErrorCode::StaleRef,
            format!("window 0x{hwnd:X} no longer exists"),
        )
        .with_details(json!({"reason": "window_gone"})));
    }
    let frame = win::frame_rect(hwnd).ok_or_else(|| {
        Error::adapter_failed("cannot read the window's position")
            .with_details(json!({"reason": "window_rect"}))
    })?;
    let outer = win::window_rect(hwnd).unwrap_or(frame);
    policy::check_shot_window(
        win::is_minimized(hwnd),
        frame.right - frame.left,
        frame.bottom - frame.top,
        win::remote_session(),
    )
    .map_err(|mut error| {
        if error.details["reason"] == "zero_size" {
            // Which window, and what Windows says its rectangle is.
            error.details["window"] = json!(format!("0x{hwnd:X}"));
            error.details["window_rect"] =
                json!([outer.left, outer.top, outer.right, outer.bottom]);
            error.details["class_name"] = json!(win::class_name(hwnd));
            error.details["visible"] = json!(win::is_visible(hwnd));
        }
        error
    })?;
    let dpi = win::dpi(hwnd);
    let mut skipped = Vec::new();
    let mut taken = None;
    match print_window(hwnd, outer.right - outer.left, outer.bottom - outer.top) {
        Ok(full) if policy::all_black(&full.bgra) => {
            skipped.push(
                "print_window: the image was black (the window draws with DirectX or composition)"
                    .to_owned(),
            );
        }
        Ok(full) => {
            // PrintWindow draws the whole window rectangle; keep the frame.
            taken = full
                .crop(
                    frame.left - outer.left,
                    frame.top - outer.top,
                    frame.right - frame.left,
                    frame.bottom - frame.top,
                )
                .map(|c| (c, ShotMethod::PrintWindow));
            if taken.is_none() {
                skipped.push(
                    "print_window: the window's frame lies outside the rectangle it drew"
                        .to_owned(),
                );
            }
        }
        Err(error) => skipped.push(format!("print_window: {}", error.message)),
    }
    if taken.is_none() {
        if !uncovered(hwnd, &frame) {
            return Err(Error::adapter_failed(format!(
                "cannot capture window 0x{hwnd:X}: {}; a screen crop would show the windows \
                 covering it. Uncover the window and try again",
                skipped.join("; ")
            ))
            .with_details(json!({"reason": "black_image", "skipped": skipped})));
        }
        let area = screen_area(&frame)?;
        if policy::all_black(&area.bgra) {
            return Err(Error::adapter_failed(
                "the window captured black with both PrintWindow and a screen crop (protected \
                 content, or the display is off)",
            )
            .with_details(json!({"reason": "black_image", "skipped": skipped})));
        }
        taken = Some((area, ShotMethod::ScreenCrop));
    }
    let (mut capture, method) = taken.expect("one method succeeded");
    if win::dpi(hwnd) != dpi {
        return Err(Error::adapter_failed(
            "the window's DPI changed during the screenshot (moved to another monitor or the \
             scale changed); take it again",
        )
        .with_details(json!({"reason": "dpi_changed"})));
    }
    if let Some(rect) = element {
        capture = capture
            .crop(
                rect.left - frame.left,
                rect.top - frame.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
            )
            .ok_or_else(|| {
                Error::adapter_failed("the element is outside its window's visible frame")
                    .with_details(json!({"reason": "element_outside_window"}))
            })?;
    }
    let notes = policy::shot_notes(method, capture.width, capture.height, dpi, &skipped);
    Ok((capture, notes))
}
