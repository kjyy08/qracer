//! A small AppKit app for the macOS adapter's live tests, built as a cargo
//! example and wrapped into a minimal `.app` bundle by the tests (see
//! tests/support/macos.rs). It is an agent app (LSUIElement, accessory
//! activation policy): no Dock icon, no menu bar, and it never activates
//! itself. Its window is ordered to the back, behind the user's windows.
//!
//! Controls: a button "Add item" that counts into the label "Items: N", a
//! text field "Title", a checkbox "Done", a slider "Level" (0 to 10), a
//! button "Remove me" that removes itself when pressed, a pad that
//! reports the last pointer gesture it got in the label "Pad: ...", and a
//! button "Covered" (counts like "Add item") under the label "Overlay",
//! which a person's click cannot reach.

#[cfg(target_os = "macos")]
mod app {
    use std::cell::{Cell, OnceCell};

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject};
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSAccessibility as _, NSApplication, NSApplicationActivationPolicy, NSBackingStoreType,
        NSButton, NSEvent, NSResponder, NSSlider, NSTextField, NSView, NSWindow, NSWindowStyleMask,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

    #[derive(Default)]
    struct Ivars {
        count: Cell<u32>,
        label: OnceCell<Retained<NSTextField>>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "QracerFixtureHandler"]
        #[ivars = Ivars]
        struct Handler;

        impl Handler {
            #[unsafe(method(removeSender:))]
            fn remove_sender(&self, sender: Option<&AnyObject>) {
                if let Some(view) = sender.and_then(|s| s.downcast_ref::<NSView>()) {
                    view.removeFromSuperview();
                }
            }

            #[unsafe(method(addItem:))]
            fn add_item(&self, _sender: Option<&AnyObject>) {
                let count = self.ivars().count.get() + 1;
                self.ivars().count.set(count);
                if let Some(label) = self.ivars().label.get() {
                    label.setStringValue(&NSString::from_str(&format!("Items: {count}")));
                }
            }
        }
    );

    #[derive(Default)]
    struct PadIvars {
        log: OnceCell<Retained<NSTextField>>,
        drags: Cell<u32>,
    }

    define_class!(
        #[unsafe(super(NSView, NSResponder, NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "QracerFixturePad"]
        #[ivars = PadIvars]
        struct Pad;

        impl Pad {
            #[unsafe(method(acceptsFirstMouse:))]
            fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
                true
            }

            #[unsafe(method(mouseDown:))]
            fn mouse_down(&self, event: &NSEvent) {
                eprintln!("APPKIT_POINTER type=mouseDown flags={}", event.modifierFlags().0);
                self.ivars().drags.set(0);
                self.log(&format!("Pad: click {}", event.clickCount()));
            }

            #[unsafe(method(rightMouseDown:))]
            fn right_mouse_down(&self, event: &NSEvent) {
                eprintln!("APPKIT_POINTER type=rightMouseDown flags={}", event.modifierFlags().0);
                self.log("Pad: right click");
            }

            #[unsafe(method(mouseDragged:))]
            fn mouse_dragged(&self, _event: &NSEvent) {
                self.ivars().drags.set(self.ivars().drags.get() + 1);
            }

            #[unsafe(method(mouseUp:))]
            fn mouse_up(&self, _event: &NSEvent) {
                let drags = self.ivars().drags.get();
                if drags > 0 {
                    self.log(&format!("Pad: drag {drags}"));
                }
            }

            #[unsafe(method(scrollWheel:))]
            fn scroll_wheel(&self, event: &NSEvent) {
                self.log(&format!("Pad: scroll {:+}", event.scrollingDeltaY().round()));
            }
        }
    );

    impl Pad {
        fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(PadIvars::default());
            // SAFETY: NSView's designated initializer.
            unsafe { msg_send![super(this), initWithFrame: frame] }
        }

        fn log(&self, text: &str) {
            if let Some(label) = self.ivars().log.get() {
                label.setStringValue(&NSString::from_str(text));
            }
        }
    }

    impl Handler {
        fn new(mtm: MainThreadMarker) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(Ivars::default());
            // SAFETY: NSObject's designated initializer.
            unsafe { msg_send![super(this), init] }
        }
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }

    pub fn main() {
        let mtm = MainThreadMarker::new().expect("runs on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        let handler = Handler::new(mtm);
        // SAFETY: a plain window; it is kept alive until the app exits.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect(40.0, 40.0, 340.0, 330.0),
                NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: the window is owned by `window` below, not released on close.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str("qracer fixture"));
        let content = window.contentView().expect("a window has a content view");

        let label = NSTextField::labelWithString(&NSString::from_str("Items: 0"), mtm);
        label.setFrame(rect(20.0, 150.0, 200.0, 22.0));
        content.addSubview(&label);
        let _ = handler.ivars().label.set(label);

        // SAFETY: the target outlives the button (both live until exit).
        let add = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Add item"),
                Some(&handler),
                Some(sel!(addItem:)),
                mtm,
            )
        };
        add.setFrame(rect(220.0, 145.0, 100.0, 30.0));
        content.addSubview(&add);

        let title = NSTextField::textFieldWithString(&NSString::from_str(""), mtm);
        title.setFrame(rect(20.0, 105.0, 300.0, 24.0));
        title.setAccessibilityLabel(Some(&NSString::from_str("Title")));
        content.addSubview(&title);

        // SAFETY: the target outlives the button (both live until exit).
        let remove = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Remove me"),
                Some(&handler),
                Some(sel!(removeSender:)),
                mtm,
            )
        };
        remove.setFrame(rect(200.0, 62.0, 120.0, 30.0));
        content.addSubview(&remove);

        // SAFETY: no target or action.
        let done = unsafe {
            NSButton::checkboxWithTitle_target_action(&NSString::from_str("Done"), None, None, mtm)
        };
        done.setFrame(rect(20.0, 65.0, 120.0, 24.0));
        content.addSubview(&done);

        // SAFETY: no target or action.
        let level = unsafe {
            NSSlider::sliderWithValue_minValue_maxValue_target_action(
                5.0, 0.0, 10.0, None, None, mtm,
            )
        };
        level.setFrame(rect(20.0, 25.0, 300.0, 24.0));
        level.setAccessibilityLabel(Some(&NSString::from_str("Level")));
        content.addSubview(&level);

        let pad = Pad::new(mtm, rect(20.0, 190.0, 300.0, 90.0));
        pad.setAccessibilityElement(true);
        pad.setAccessibilityRole(Some(&NSString::from_str("AXGroup")));
        pad.setAccessibilityLabel(Some(&NSString::from_str("Pointer pad")));
        content.addSubview(&pad);
        let log = NSTextField::labelWithString(&NSString::from_str("Pad: none"), mtm);
        log.setFrame(rect(20.0, 2.0, 300.0, 20.0));
        content.addSubview(&log);
        let _ = pad.ivars().log.set(log);

        // SAFETY: the target outlives the button (both live until exit).
        let covered = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Covered"),
                Some(&handler),
                Some(sel!(addItem:)),
                mtm,
            )
        };
        covered.setFrame(rect(20.0, 292.0, 120.0, 30.0));
        content.addSubview(&covered);
        let overlay = NSTextField::labelWithString(&NSString::from_str("Overlay"), mtm);
        overlay.setFrame(rect(10.0, 288.0, 140.0, 38.0));
        overlay.setDrawsBackground(true);
        content.addSubview(&overlay);

        if std::env::var("QRACER_MACOS_FIXTURE_VISIBLE").as_deref() == Ok("1") {
            window.orderFrontRegardless();
        } else {
            window.orderBack(None);
        }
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
