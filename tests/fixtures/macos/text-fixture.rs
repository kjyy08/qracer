//! A synthetic AppKit text app for live checks of `select-text` and
//! `replace-text`. Like `fixture-app.rs` it is an agent app (no Dock icon,
//! no menu bar), never activates itself and orders its window to the back.
//!
//! Controls: a multi-line text view "Notes" holding 24 lines (more than 500
//! characters) of synthetic Hangul, emoji and repeated words, a text field
//! "Line" holding `값=old; 값=old;`, and a password field "Secret". No file,
//! network, account or clipboard is used.

#[cfg(target_os = "macos")]
mod app {
    use objc2::rc::Retained;
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSAccessibility as _, NSApplication, NSApplicationActivationPolicy, NSBackingStoreType,
        NSSecureTextField, NSTextField, NSTextView, NSWindow, NSWindowStyleMask,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

    fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }

    /// The same synthetic lines as the web fixture `text.html`.
    fn notes() -> String {
        (0..24)
            .map(|i| format!("줄 {i:02}: 한글 조합 확인 👩‍💻 값=old{i:02};\n"))
            .collect()
    }

    pub fn main() {
        let mtm = MainThreadMarker::new().expect("runs on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        // SAFETY: a plain window; it is kept alive until the app exits.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect(60.0, 60.0, 620.0, 420.0),
                NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: the window is owned by `window` below, not released on close.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str("qracer text fixture"));
        let content = window.contentView().expect("a window has a content view");

        let scroll = NSTextView::scrollableTextView(mtm);
        scroll.setFrame(rect(20.0, 110.0, 580.0, 290.0));
        let view: Retained<NSTextView> = scroll
            .documentView()
            .and_then(|view| view.downcast::<NSTextView>().ok())
            .expect("a scrollable text view holds a text view");
        view.setString(&NSString::from_str(&notes()));
        view.setAccessibilityLabel(Some(&NSString::from_str("Notes")));
        content.addSubview(&scroll);

        let line = NSTextField::textFieldWithString(&NSString::from_str("값=old; 값=old;"), mtm);
        line.setFrame(rect(20.0, 66.0, 580.0, 24.0));
        line.setAccessibilityLabel(Some(&NSString::from_str("Line")));
        content.addSubview(&line);

        let secret = NSSecureTextField::initWithFrame(
            NSSecureTextField::alloc(mtm),
            rect(20.0, 26.0, 580.0, 24.0),
        );
        secret.setStringValue(&NSString::from_str("synthetic-secret"));
        secret.setAccessibilityLabel(Some(&NSString::from_str("Secret")));
        content.addSubview(&secret);

        // Behind every other window, and the app stays inactive.
        window.orderBack(None);
        app.run();
        drop(window);
    }
}

#[cfg(target_os = "macos")]
fn main() {
    app::main();
}

#[cfg(not(target_os = "macos"))]
fn main() {}
