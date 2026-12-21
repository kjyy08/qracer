use super::*;

/// The small AX surface needed by the shared pre-operation gate. Tests use
/// an in-memory surface; they never create AX objects or deliver native input.
pub(super) trait Surface {
    type Element: Clone;
    fn role(&self, element: &Self::Element) -> Step<Option<String>>;
    fn window(&self, element: &Self::Element) -> Step<Option<Self::Element>>;
    fn parent(&self, element: &Self::Element) -> Step<Option<Self::Element>>;
    fn windows(&self, element: &Self::Element) -> Step<Vec<Self::Element>>;
    fn minimized(&self, window: &Self::Element) -> Step<bool>;
}

pub(super) fn run<S: Surface, T>(
    surface: &S,
    root: &S::Element,
    what: &str,
    operation: impl FnOnce() -> Step<T>,
) -> Step<T> {
    let windows = match surface.role(root)?.as_deref() {
        Some("AXApplication") => surface.windows(root)?,
        Some("AXWindow") => vec![root.clone()],
        _ => owning_windows(surface, root, what)?,
    };
    for window in windows {
        if surface.minimized(&window)? {
            return Err(refused(
                "window_minimized",
                format!("{what}: the window is minimized"),
            ));
        }
    }
    operation()
}

fn owning_windows<S: Surface>(surface: &S, root: &S::Element, what: &str) -> Step<Vec<S::Element>> {
    let mut current = root.clone();
    for _ in 0..16 {
        if let Some(window) = surface.window(&current)? {
            return Ok(vec![window]);
        }
        let Some(parent) = surface.parent(&current)? else {
            break;
        };
        current = parent;
        match surface.role(&current)?.as_deref() {
            Some("AXWindow") => return Ok(vec![current]),
            Some("AXApplication") => return surface.windows(&current),
            _ => {}
        }
    }
    Err(refused(
        "not_in_window",
        format!("{what}: could not resolve the element's owning window or application"),
    ))
}

struct Native;

impl Surface for Native {
    type Element = CFRetained<AXUIElement>;
    fn role(&self, element: &Self::Element) -> Step<Option<String>> {
        ax::text_attribute(element, "AXRole").map_err(ax_step("checking the AX scope"))
    }
    fn window(&self, element: &Self::Element) -> Step<Option<Self::Element>> {
        ax::element_attribute(element, "AXWindow").map_err(ax_step("checking the element window"))
    }
    fn parent(&self, element: &Self::Element) -> Step<Option<Self::Element>> {
        ax::element_attribute(element, "AXParent").map_err(ax_step("checking the AX parent"))
    }
    fn windows(&self, element: &Self::Element) -> Step<Vec<Self::Element>> {
        ax::elements_attribute(element, "AXWindows")
            .map_err(ax_step("checking application windows"))
    }
    fn minimized(&self, window: &Self::Element) -> Step<bool> {
        Ok(
            ax::bool_attribute(window, "AXMinimized").map_err(ax_step("checking minimization"))?
                == Some(true),
        )
    }
}

pub(super) fn checked<T>(
    root: &CFRetained<AXUIElement>,
    what: &str,
    operation: impl FnOnce() -> Step<T>,
) -> Step<T> {
    run(&Native, root, what, operation)
}

/// Preparation failures release only the process created by this prepare.
pub(super) async fn prepare_result<T>(
    result: Result<T>,
    launched: bool,
    quit: impl AsyncFnOnce(),
) -> Result<T> {
    if result.is_err() && launched {
        quit().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct FakeAx;
    impl Surface for FakeAx {
        type Element = u8;
        fn role(&self, element: &u8) -> Step<Option<String>> {
            Ok(Some(
                match element {
                    0 => "AXApplication",
                    1 | 2 => "AXWindow",
                    _ => "AXTextField",
                }
                .into(),
            ))
        }
        fn window(&self, element: &u8) -> Step<Option<u8>> {
            Ok(match element {
                3 => Some(2),
                5 | 6 => None,
                _ => Some(1),
            })
        }
        fn parent(&self, element: &u8) -> Step<Option<u8>> {
            Ok((*element == 5).then_some(2))
        }
        fn windows(&self, _: &u8) -> Step<Vec<u8>> {
            Ok(vec![1, 2])
        }
        fn minimized(&self, window: &u8) -> Step<bool> {
            Ok(*window == 2)
        }
    }
    fn assert_minimized<T>(result: Step<T>) {
        match result {
            Err(Failure::Other(error)) => assert_eq!(error.details["reason"], "window_minimized"),
            _ => panic!("expected window_minimized before the operation"),
        }
    }
    #[test]
    fn fake_ax_actual_element_window_blocks_every_nonpointer_action() {
        let sends = Cell::new(0);
        for op in [
            ActionOp::Press,
            ActionOp::Confirm,
            ActionOp::Cancel,
            ActionOp::ShowMenu,
            ActionOp::Increment,
            ActionOp::Decrement,
            ActionOp::ScrollIntoView,
            ActionOp::Focus,
            ActionOp::SetValue,
            ActionOp::Toggle,
            ActionOp::Select,
            ActionOp::TypeText,
            ActionOp::Key,
        ] {
            assert_minimized(run(&FakeAx, &3, op.as_str(), || {
                sends.set(sends.get() + 1);
                Ok(())
            }));
        }
        assert_eq!(sends.get(), 0);
        run(&FakeAx, &4, "normal element", || {
            sends.set(1);
            Ok(())
        })
        .unwrap();
        assert_eq!(sends.get(), 1);
    }
    #[test]
    fn fake_ax_observations_reject_minimized_scopes_before_reading() {
        let reads = Cell::new(0);
        for (what, root) in [
            ("fingerprint element", 3),
            ("fingerprint focus", 5),
            ("fingerprint window", 2),
            ("window", 2),
            ("application snapshot", 0),
        ] {
            assert_minimized(run(&FakeAx, &root, what, || {
                reads.set(reads.get() + 1);
                Ok(())
            }));
        }
        assert_eq!(reads.get(), 0);
        run(&FakeAx, &1, "selected normal window", || Ok(())).unwrap();
    }
    #[test]
    fn fake_ax_missing_window_uses_parent_and_unknown_ownership_is_refused() {
        assert_minimized(run(&FakeAx, &5, "press", || Ok(())));
        match run(&FakeAx, &6, "press", || -> Step<()> {
            panic!("unresolved ownership must never dispatch")
        }) {
            Err(Failure::Other(error)) => assert_eq!(error.details["reason"], "not_in_window"),
            _ => panic!("expected unresolved ownership refusal"),
        }
    }
    #[tokio::test]
    async fn failed_prepare_quits_owned_but_preserves_attached_process() {
        let quits = Cell::new(0);
        for launched in [false, true] {
            let result: Result<()> = Err(Error::adapter_failed("window_minimized"));
            assert!(
                prepare_result(result, launched, async || {
                    quits.set(quits.get() + 1);
                })
                .await
                .is_err()
            );
            assert_eq!(quits.get(), usize::from(launched));
        }
        prepare_result(Ok(()), true, async || {
            quits.set(99);
        })
        .await
        .unwrap();
        assert_eq!(quits.get(), 1);
    }
}
