//! Test-only AX transport. Real AX references are opaque tokens constructed
//! for nonexistent PIDs; all reads, writes and input are intercepted in memory.
//! Unknown tokens panic instead of reaching an operating-system query.
use super::*;
use std::cell::RefCell;

thread_local! { static STATE: RefCell<Option<State>> = const { RefCell::new(None) }; }
static ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static ACTIVATIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static OFF_THREAD_WRITES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn active() -> bool {
    ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
}

/// How many synthetic activations the app got since the transport was installed.
pub(crate) fn activations() -> usize {
    ACTIVATIONS.load(std::sync::atomic::Ordering::SeqCst)
}

/// How a Flutter app rebuilds its accessibility tree: only in a frame.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Semantics {
    Drawing,
    WakesOnActivation,
    NeverWakes,
}

pub(crate) fn with<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    STATE.with(|slot| {
        slot.borrow_mut().as_mut().map(|state| {
            let mut pending = OFF_THREAD_WRITES.lock().unwrap_or_else(|p| p.into_inner());
            if !pending.is_empty() {
                state.writes.extend(pending.drain(..));
            }
            drop(pending);
            f(state)
        })
    })
}

/// Records an input event from any thread when the fake AX transport is active.
pub(crate) fn record_event(kind: &str) -> bool {
    if kind == "activation" && active() {
        ACTIVATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    if with(|s| s.event(kind)).is_some() {
        return true;
    }
    if active() {
        OFF_THREAD_WRITES
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(format!("input:{kind}"));
        return true;
    }
    false
}

fn cf<T: objc2_core_foundation::Type>(value: CFRetained<T>) -> CFRetained<CFType> {
    // SAFETY: every Core Foundation type is a CFType.
    unsafe { CFRetained::cast_unchecked(value) }
}
fn flag(value: bool) -> CFRetained<CFType> {
    // SAFETY: these are immortal Core Foundation boolean constants.
    cf(unsafe { CFRetained::retain(NonNull::from(CFBoolean::new(value))) })
}

pub(crate) struct State {
    pub nodes: Vec<CFRetained<AXUIElement>>,
    pub writes: Vec<String>,
    pub reads: Vec<usize>,
    pub focus: Option<usize>,
    pub shell: bool,
    pub windows: Vec<usize>,
    pub hit: Option<usize>,
    /// The app accepts a write of `AXSelectedText` but does not apply it.
    pub ignore_selected_text: bool,
    /// Like an AppKit text field: the selection can be set only while the
    /// element has the focus (is being edited).
    pub selection_needs_focus: bool,
    /// Titles changed in the app without a notification.
    pub retitled: HashMap<usize, String>,
    /// Subroles of nodes, such as a window's title bar buttons.
    pub subroles: HashMap<usize, String>,
    /// A person who types this over the next value qracer sets, right
    /// after it was set; their press is logged like the tap would.
    pub person_overwrites: Option<String>,
    /// A person who presses in the app right after qracer sets this
    /// attribute; the press is logged like the tap would.
    pub person_presses_after: Option<&'static str>,
    /// The node whose value takes the text typed as keys.
    pub typing_target: Option<usize>,
    /// The pause asked for after each typed key.
    pub typing_paces: Vec<std::time::Duration>,
    pub semantics: Option<Semantics>,
    /// Window A shows Flutter content: a check box (node 4) and a text field
    /// (node 5) for which the accessibility tree has this value.
    pub text_field: Option<String>,
    /// The tree has a check box, as on an earlier screen, instead of the
    /// text field.
    pub lacks_text_field: bool,
    /// The app keeps its accessibility on when asked to switch it off.
    pub ignores_accessibility_off: bool,
    minimized: [bool; 2],
    values: HashMap<(usize, String), CFRetained<CFType>>,
}

impl State {
    fn id(&self, element: &AXUIElement) -> usize {
        self.nodes
            .iter()
            .position(|node| std::ptr::eq(&**node, element))
            .expect("unexpected AX token: native messaging is forbidden in fake tests")
    }
    pub fn window_id(&self, element: &AXUIElement) -> Option<u32> {
        Some(1000 + self.id(element) as u32)
    }
    pub fn frame(&mut self, element: &AXUIElement) -> AxResult<Option<CGRect>> {
        self.reads.push(self.id(element));
        Ok(Some(CGRect {
            origin: CGPoint::new(100.0, 100.0),
            size: CGSize::new(800.0, 632.0),
        }))
    }
    fn children(&self, id: usize) -> Vec<usize> {
        match id {
            0 => self.windows.clone(),
            1 if !self.shell => vec![3],
            2 => vec![4],
            3 if self.text_field.is_some() => vec![4, 5],
            3 => vec![5],
            _ => vec![],
        }
    }
    pub fn attribute(
        &mut self,
        element: &AXUIElement,
        name: &str,
    ) -> AxResult<Option<CFRetained<CFType>>> {
        let id = self.id(element);
        if name == "AXSelectedText"
            && let Some((content, (start, len))) = self.text_and_range(id)
        {
            let units: Vec<u16> = content.encode_utf16().collect();
            let end = (start + len).min(units.len());
            let selected = String::from_utf16_lossy(&units[start.min(end)..end]);
            return Ok(Some(cf(CFString::from_str(&selected))));
        }
        if let Some(value) = self.values.get(&(id, name.into())) {
            return Ok(Some(value.clone()));
        }
        let text = match name {
            "AXRole" => Some(match id {
                0 => "AXApplication",
                1 | 2 => "AXWindow",
                _ => "AXCheckBox",
            }),
            "AXTitle" => Some(match id {
                1 => "A",
                2 => "B",
                5 => "pick",
                _ => "field",
            }),
            "AXValue" if id >= 3 => Some(""),
            _ => None,
        };
        if let Some(text) = text {
            return Ok(Some(cf(CFString::from_str(text))));
        }
        let linked = match name {
            "AXWindow" => Some(if id == 2 || id == 4 { 2 } else { 1 }),
            "AXMainWindow" | "AXFocusedWindow" => self.windows.first().copied(),
            "AXFocusedUIElement" => self.focus,
            "AXParent" => Some(if id <= 2 {
                0
            } else if id == 4 {
                2
            } else {
                1
            }),
            _ => None,
        };
        if let Some(linked) = linked {
            return Ok(Some(cf(self.nodes[linked].clone())));
        }
        match name {
            "AXWindows" | "AXChildren" => {
                let indices = if name == "AXWindows" {
                    self.windows.clone()
                } else {
                    self.children(id)
                };
                let refs: Vec<_> = indices.into_iter().map(|i| self.nodes[i].clone()).collect();
                Ok(Some(cf(CFArray::from_retained_objects(&refs))))
            }
            "AXMinimized" => Ok(Some(flag(
                (id == 1 && self.minimized[0]) || (id == 2 && self.minimized[1]),
            ))),
            "AXEnabled" => Ok(Some(flag(true))),
            "AXFocused" | "AXSelected" | "AXEnhancedUserInterface" | "AXManualAccessibility" => {
                Ok(Some(flag(false)))
            }
            _ => Ok(None),
        }
    }
    pub fn set(&mut self, element: &AXUIElement, name: &str, value: &CFType) -> AxResult<()> {
        let id = self.id(element);
        self.writes.push(format!("set:{id}:{name}"));
        // SAFETY: the borrowed CF value remains valid while retained here.
        let value = unsafe { CFRetained::retain(NonNull::from(value)) };
        if name == "AXSelectedText" {
            // A field with a selection replaces it as a text view does and
            // leaves the caret after the inserted text.
            if let Some((content, (start, len))) = self.text_and_range(id) {
                let inserted = value
                    .downcast_ref::<CFString>()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                if self.ignore_selected_text {
                    return Ok(());
                }
                let units: Vec<u16> = content.encode_utf16().collect();
                let end = (start + len).min(units.len());
                let mut after = String::from_utf16_lossy(&units[..start.min(end)]);
                after.push_str(&inserted);
                after.push_str(&String::from_utf16_lossy(&units[end..]));
                self.put_text(id, "AXValue", &after);
                let caret = start + inserted.encode_utf16().count();
                self.put_range(id, (caret, 0));
                return Ok(());
            }
            self.values.insert((id, "AXValue".into()), value.clone());
        }
        if id == 0 && (name == "AXManualAccessibility" || name == "AXEnhancedUserInterface") {
            let on = value
                .downcast_ref::<CFBoolean>()
                .is_none_or(|on| on.as_bool());
            if !on && self.ignores_accessibility_off {
                self.values.insert((id, name.into()), flag(true));
                return Ok(());
            }
            self.shell = match self.semantics {
                None => false,
                Some(_) if !on => true,
                Some(Semantics::Drawing) => false,
                Some(Semantics::WakesOnActivation) => activations() == 0,
                Some(Semantics::NeverWakes) => true,
            };
            // The engine makes the field anew and hands it no value.
            if !on && let Some(value) = &mut self.text_field {
                value.clear();
            }
        }
        self.values.insert((id, name.into()), value);
        if name == "AXValue"
            && let Some(text) = self.person_overwrites.take()
        {
            self.values.insert(
                (id, "AXValue".into()),
                cf(objc2_core_foundation::CFString::from_str(&text)),
            );
            crate::guard::test_input::push(
                crate::intervention::UserInput::Press,
                (1.0, 1.0),
                Some(0x7fff_fff0),
                None,
            );
        }
        if self.person_presses_after == Some(name) {
            self.person_presses_after = None;
            crate::guard::test_input::push(
                crate::intervention::UserInput::Press,
                (1.0, 1.0),
                Some(0x7fff_fff0),
                None,
            );
        }
        Ok(())
    }
    pub fn settable(&mut self, element: &AXUIElement, name: &str) -> bool {
        let id = self.id(element);
        if self.selection_needs_focus && name.starts_with("AXSelectedText") {
            return self
                .values
                .get(&(id, "AXFocused".into()))
                .and_then(|v| v.downcast_ref::<CFBoolean>().map(|b| b.as_bool()))
                .unwrap_or(false);
        }
        true
    }
    /// Sets a text attribute of node `id`, as the app would report it.
    pub fn put_text(&mut self, id: usize, name: &str, text: &str) {
        self.values
            .insert((id, name.into()), cf(CFString::from_str(text)));
    }
    fn put_range(&mut self, id: usize, (start, len): (usize, usize)) {
        let mut range = CFRange::new(start as isize, len as isize);
        // SAFETY: `range` has the C layout of a CFRange; the call copies it.
        let value = unsafe { AXValue::new(AXValueType::CFRange, NonNull::from(&mut range).cast()) }
            .expect("a CFRange AXValue");
        self.values
            .insert((id, "AXSelectedTextRange".into()), cf(value));
    }
    /// The node's text and selected range, once a range has been set.
    fn text_and_range(&self, id: usize) -> Option<(String, (usize, usize))> {
        let range = self.values.get(&(id, "AXSelectedTextRange".into()))?;
        let range = geometry(range, AXValueType::CFRange, CFRange::new(0, 0))?;
        let content = self
            .values
            .get(&(id, "AXValue".into()))
            .and_then(|v| v.downcast_ref::<CFString>().map(|s| s.to_string()))
            .unwrap_or_default();
        Some((content, (range.location as usize, range.length as usize)))
    }
    pub fn perform(&mut self, element: &AXUIElement, action: &str) -> AxResult<()> {
        let id = self.id(element);
        self.writes.push(format!("action:{id}:{action}"));
        Ok(())
    }
    pub fn event(&mut self, name: &str) {
        self.writes.push(format!("input:{name}"));
    }
    pub fn typed(&mut self, text: &str, pace: std::time::Duration) {
        self.event("text");
        self.typing_paces.push(pace);
        if let Some(id) = self.typing_target {
            let before = self
                .values
                .get(&(id, "AXValue".into()))
                .and_then(|v| v.downcast_ref::<CFString>().map(|s| s.to_string()))
                .unwrap_or_default();
            self.put_text(id, "AXValue", &format!("{before}{text}"));
        }
    }
    pub fn read_node(
        &mut self,
        element: &AXUIElement,
    ) -> AxResult<(AxAttrs, Vec<CFRetained<AXUIElement>>)> {
        let id = self.id(element);
        self.reads.push(id);
        let attrs = AxAttrs {
            role: Some(
                match id {
                    0 => "AXApplication",
                    1 | 2 => "AXWindow",
                    3 if self.text_field.is_some() => "AXGroup",
                    5 if self.text_field.is_some() && !self.lacks_text_field => "AXTextField",
                    _ => "AXCheckBox",
                }
                .into(),
            ),
            subrole: self.subroles.get(&id).cloned(),
            title: Some(self.retitled.get(&id).cloned().unwrap_or_else(|| {
                match id {
                    1 => "A",
                    2 => "B",
                    3 if self.text_field.is_some() => "A",
                    _ => "content",
                }
                .into()
            })),
            enabled: Some(true),
            value: AxValue::Text(match &self.text_field {
                Some(value) if id == 5 => value.clone(),
                _ => "content".into(),
            }),
            position: Some((100.0, 100.0)),
            size: Some((800.0, 632.0)),
            actions: if id >= 3 {
                vec!["AXPress".into()]
            } else {
                vec![]
            },
            ..Default::default()
        };
        Ok((
            attrs,
            self.children(id)
                .into_iter()
                .map(|i| self.nodes[i].clone())
                .collect(),
        ))
    }
}

pub(crate) fn install(
    world: &mut World,
    key: u64,
    minimized: [bool; 2],
    focus: Option<usize>,
    shell: bool,
) {
    assert!(!ACTIVE.swap(true, std::sync::atomic::Ordering::SeqCst));
    ACTIVATIONS.store(0, std::sync::atomic::Ordering::SeqCst);
    OFF_THREAD_WRITES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
    let nodes: Vec<_> = (0..6)
        .map(|i| {
            // SAFETY: creates an opaque reference only; no process is launched or queried.
            unsafe { AXUIElement::new_application(i32::MAX - i) }
        })
        .collect();
    world.sessions.insert(
        key,
        Elements {
            generation: 1,
            list: nodes.clone(),
        },
    );
    STATE.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(State {
            nodes,
            minimized,
            focus,
            shell,
            writes: vec![],
            reads: vec![],
            values: HashMap::new(),
            windows: vec![1, 2],
            hit: None,
            ignore_selected_text: false,
            selection_needs_focus: false,
            retitled: HashMap::new(),
            subroles: HashMap::new(),
            person_overwrites: None,
            person_presses_after: None,
            typing_target: None,
            typing_paces: Vec::new(),
            semantics: None,
            ignores_accessibility_off: false,
            text_field: None,
            lacks_text_field: false,
        });
    });
}
pub(crate) fn clear(world: &mut World, key: u64) -> (Vec<String>, Vec<usize>) {
    world.sessions.remove(&key);
    world.pending.remove(&key);
    let result = STATE.with(|slot| {
        let mut state = slot.borrow_mut().take().unwrap();
        let mut pending = OFF_THREAD_WRITES.lock().unwrap_or_else(|p| p.into_inner());
        if !pending.is_empty() {
            state.writes.extend(pending.drain(..));
        }
        (state.writes, state.reads)
    });
    ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
    result
}
