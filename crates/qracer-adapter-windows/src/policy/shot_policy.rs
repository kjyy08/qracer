use super::*;

/// The byte length of a 32-bit `width` x `height` image, or `None` when
/// the size is empty, negative or too large to allocate.
pub fn bgra_len(width: i32, height: i32) -> Option<usize> {
    if width <= 0 || height <= 0 {
        return None;
    }
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)
        .filter(|len| *len <= isize::MAX as usize)
}

/// The screenshot methods, tried in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShotMethod {
    /// `PrintWindow(PW_RENDERFULLCONTENT)`: the window renders itself into
    /// our bitmap; works while it is covered, not while it is minimized.
    PrintWindow,
    /// A copy of the screen area of the window: shows whatever is on top
    /// there, so it is used only when nothing covers the window.
    ScreenCrop,
}

impl ShotMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            ShotMethod::PrintWindow => "print_window",
            ShotMethod::ScreenCrop => "screen_crop",
        }
    }
}

/// Refusals before any capture: a minimized window or an empty rectangle.
/// An empty rectangle on a remote desktop session says so: a remote session
/// whose client window is minimized or hidden may stop drawing windows.
pub fn check_shot_window(
    minimized: bool,
    width: i32,
    height: i32,
    remote_session: bool,
) -> Result<(), Error> {
    if minimized {
        return Err(Error::new(
            ErrorCode::Unsupported,
            "the window is minimized: Windows does not render minimized windows, so there is \
             nothing to capture. Restore it first",
        )
        .with_details(json!({"reason": "window_minimized"})));
    }
    if width <= 0 || height <= 0 {
        let hint = if remote_session {
            "; this is a remote desktop session, which may not draw windows while its client \
             window is minimized or hidden: keep the remote desktop visible"
        } else {
            ""
        };
        return Err(Error::adapter_failed(format!(
            "the window has no area to capture ({width}x{height}){hint}"
        ))
        .with_details(json!({
            "reason": "zero_size",
            "width": width,
            "height": height,
            "remote_session": remote_session,
        })));
    }
    Ok(())
}

/// Whether a rectangle `(left, top, right, bottom)` covers any pixel.
pub fn has_area(rect: (i32, i32, i32, i32)) -> bool {
    rect.2 > rect.0 && rect.3 > rect.1
}

/// Whether two screen rectangles `(left, top, right, bottom)` (right and
/// bottom exclusive) share at least one pixel.
pub fn rects_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    let empty = |r: (i32, i32, i32, i32)| r.0 >= r.2 || r.1 >= r.3;
    !empty(a) && !empty(b) && a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
}

/// Whether every pixel (BGRA) is black: what PrintWindow returns for
/// windows that draw through DirectX/DirectComposition and ignore it.
pub fn all_black(bgra: &[u8]) -> bool {
    bgra.chunks_exact(4)
        .all(|p| p[0] == 0 && p[1] == 0 && p[2] == 0)
}

/// Notes recorded with a screenshot: the method used, the size, the DPI
/// scale, and why an earlier method was passed over.
pub fn shot_notes(
    method: ShotMethod,
    width: u32,
    height: u32,
    dpi: u32,
    skipped: &[String],
) -> Value {
    json!({
        "method": method.as_str(),
        "width": width,
        "height": height,
        "dpi": dpi,
        "scale": f64::from(dpi) / 96.0,
        "skipped": skipped,
    })
}
