//! The tabs and popups of one web session: finding the ones its own tab
//! opened, moving between them on request, and naming the launched browser
//! whose native windows another session may drive.

use std::time::Duration;

use chromiumoxide::{Browser, Page};
use qracer_core::adapter::{ActOutcome, FocusPolicy, TabReport, TabRequest};
use qracer_core::{Error, Result};
use serde_json::{Value, json};

use super::{Live, WebAdapter};
use crate::cdp::{self, call};
use crate::refs;
use crate::tabs::{self, PageTarget, TabSet};

/// Limit of the look for new popups after an action: the action has already
/// run, so its result must not wait long for a list.
const AFTER_ACT: Duration = Duration::from_secs(2);

impl WebAdapter {
    pub(super) async fn page_list(&self, browser: &Browser) -> Result<Vec<PageTarget>> {
        let answer = cdp::call_browser(
            browser,
            self.config.timeout(),
            "Target.getTargets",
            json!({}),
        )
        .await?;
        Ok(tabs::page_targets(&answer))
    }

    /// The page object of a target the connection knows about.
    pub(super) async fn page_of(&self, browser: &Browser, id: &str, what: &str) -> Result<Page> {
        let deadline = tokio::time::Instant::now() + self.config.launch_timeout();
        loop {
            if let Ok(page) = browser.get_page(id.to_owned().into()).await {
                return Ok(page);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(cdp::timeout(what, self.config.launch_timeout()));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A look at the pages outside an action of this session (`qracer tab`,
    /// the check before a call, cleanup).
    pub(super) async fn refresh_tabs(&self, live: &mut Live) -> Result<()> {
        let pages = self.page_list(&live.browser).await?;
        look(&mut live.tabs, &pages);
        Ok(())
    }

    /// Refuses when the selected tab was closed, before anything is sent to
    /// it. Never picks another tab. A tab already known to be closed is
    /// refused even when it is the only one. In a shared browser the pages
    /// are looked at before every call, so that popups other clients opened
    /// meanwhile are not taken for the result of the next action; in a
    /// browser of the session alone only once it has popups.
    pub(super) async fn require_open_tab(&self, live: &mut Live) -> Result<()> {
        if live.tabs.len() > 1 || live.tabs.shared() {
            self.refresh_tabs(live).await?;
        }
        match live.tabs.closed_index(&live.target_id) {
            Some(index) => {
                // Nothing is held in a page that is gone.
                live.pending_key_releases.clear();
                live.last_pointer = None;
                live.refs.invalidate();
                Err(closed_tab(&live.tabs, index))
            }
            None => Ok(()),
        }
    }

    /// The one check before every snapshot, action, screenshot and page size
    /// read: the selected tab is open and, where nobody can see it, drawn.
    /// With `visible` a tab of a browser with windows (ours with --headful,
    /// or a connected one) must also be shown, whatever the number of tabs:
    /// Chrome neither draws nor takes input in a hidden or minimized one.
    pub(super) async fn ready_tab(&self, live: &mut Live, visible: bool) -> Result<()> {
        self.limited("checking the selected tab", async {
            self.require_open_tab(live).await?;
            self.keep_rendered(live).await?;
            if visible && !self.in_own_headless(live) {
                self.require_visible_tab(live).await?;
            }
            Ok(())
        })
        .await
    }

    async fn require_visible_tab(&self, live: &Live) -> Result<()> {
        let state = call(
            &live.page,
            self.config.timeout(),
            "Runtime.evaluate",
            json!({"expression": "document.visibilityState", "returnByValue": true}),
        )
        .await?;
        if state["result"]["value"] != "hidden" {
            return Ok(());
        }
        let active = live.tabs.position(&live.target_id).unwrap_or(0);
        let label = TabSet::label(active);
        Err(Error::new(
            qracer_core::ErrorCode::FocusRequired,
            "the tab is in the background; Chrome does not render hidden tabs, so it cannot be captured or given input without bringing it to the front",
        )
        .with_details(json!({
            "reason": "tab_hidden",
            "tab": label,
            "hint": format!("qracer tab --switch {label} --allow-foreground shows it"),
        })))
    }

    /// With several tabs only one is drawn, and Chrome neither captures nor
    /// takes input in a hidden one. Our own headless browser can show the
    /// selected tab without anyone seeing it; a window of the user or a
    /// headful one is left as it is.
    async fn keep_rendered(&self, live: &Live) -> Result<()> {
        if live.tabs.len() > 1 && self.in_own_headless(live) {
            call(
                &live.page,
                self.config.timeout(),
                "Page.bringToFront",
                json!({}),
            )
            .await?;
        }
        Ok(())
    }

    fn in_own_headless(&self, live: &Live) -> bool {
        live.launched.is_some() && self.config.headless
    }

    pub(super) async fn tab_report(&self, live: &mut Live, req: &TabRequest) -> Result<TabReport> {
        self.refresh_tabs(live).await?;
        let mut activated = false;
        if let Some(label) = &req.switch {
            let index = live.tabs.index(label).ok_or_else(|| {
                Error::invalid_args(format!("this session has no tab {label:?}"))
                    .with_details(json!({"reason": "unknown_tab", "tabs": live.tabs.infos()}))
            })?;
            activated = self.switch_tab(live, index, req.focus_policy).await?;
        }
        let active = live.tabs.position(&live.target_id).unwrap_or(0);
        Ok(TabReport {
            tabs: live.tabs.infos(),
            active: TabSet::label(active),
            activated,
        })
    }

    /// Makes `index` the tab of later calls; returns whether the browser was
    /// told to show it.
    async fn switch_tab(&self, live: &mut Live, index: usize, policy: FocusPolicy) -> Result<bool> {
        let tab = live.tabs.get(index);
        if tab.closed {
            return Err(closed_tab(&live.tabs, index));
        }
        let id = tab.id.clone();
        // Keys held in the tab being left are released there; a closed tab
        // holds none.
        let current_closed = live
            .tabs
            .position(&live.target_id)
            .is_some_and(|current| live.tabs.get(current).closed);
        if current_closed {
            live.pending_key_releases.clear();
        } else {
            self.release_keys(live).await?;
        }
        let page = if id == live.target_id {
            live.page.clone()
        } else {
            self.page_of(&live.browser, &id, "attaching to the tab")
                .await?
        };
        if !live.listened.contains(&id) {
            live.listeners.extend(self.listen(&page, index != 0).await?);
            live.listened.insert(id.clone());
        }
        let activate = self.in_own_headless(live) || policy == FocusPolicy::AllowForeground;
        if activate {
            call(&page, self.config.timeout(), "Page.bringToFront", json!({})).await?;
        }
        live.refs.invalidate();
        live.last_pointer = None;
        live.page = page;
        live.target_id = id;
        Ok(activate)
    }

    /// Adds to an action's result the tabs found since the last look and
    /// whether the selected one is gone. A failed action takes no popup in:
    /// nothing says the page came from it. In a shared browser popups are
    /// only counted (`untracked_popups`).
    pub(super) async fn report_tab_changes(
        &self,
        live: &mut Live,
        result: &mut Result<ActOutcome>,
    ) {
        let Ok(Ok(pages)) = tokio::time::timeout(AFTER_ACT, self.page_list(&live.browser)).await
        else {
            return;
        };
        let changes = look_after_action(&mut live.tabs, &pages, result.is_ok());
        let untracked = changes.untracked;
        let closed = live
            .tabs
            .position(&live.target_id)
            .is_some_and(|index| live.tabs.get(index).closed);
        let opened: Vec<_> = changes
            .opened
            .into_iter()
            .map(|index| live.tabs.info(index))
            .collect();
        match result {
            Ok(outcome) if closed || !opened.is_empty() || untracked > 0 => {
                if !outcome.detail.is_object() {
                    outcome.detail = json!({"adapter_detail": outcome.detail});
                }
                if !opened.is_empty() {
                    outcome.detail["opened_tabs"] = json!(opened);
                }
                if untracked > 0 {
                    outcome.detail["untracked_popups"] = json!(untracked);
                }
                if closed {
                    outcome.detail["tab_closed"] = Value::Bool(true);
                }
            }
            Err(error) if closed => error.details["tab_closed"] = Value::Bool(true),
            _ => {}
        }
    }

    /// The process of the browser this session launched with a window. A
    /// connected browser is the user's, and a headless one has no windows.
    pub(super) fn launched_window_process(&self, live: &mut Live) -> Result<u32> {
        let refuse = |reason: &str, message: &str| {
            Error::new(qracer_core::ErrorCode::Unsupported, message)
                .with_details(json!({"reason": reason}))
        };
        let Some(launched) = live.launched.as_mut() else {
            return Err(refuse(
                "no_owned_native_process",
                "this session uses a browser it did not start; its windows belong to the user",
            ));
        };
        if self.config.headless {
            return Err(refuse(
                "headless_has_no_windows",
                "a headless browser opens no native windows; prepare the web session with --headful",
            ));
        }
        // While the child has not been waited for, its pid cannot name
        // another process.
        match (launched.child.try_wait(), launched.pid) {
            (Ok(None), Some(pid)) => Ok(pid),
            _ => Err(refuse(
                "process_exited",
                "the browser of this session has exited",
            )),
        }
    }
}

/// A plain look takes in popups the session's tab led to, by opener, in a
/// browser the session launched (a popup that opened late shows up in the
/// next `qracer tab`); a shared browser takes none in.
fn look(tabs: &mut TabSet, pages: &[PageTarget]) -> tabs::Changes {
    tabs.refresh(pages, true)
}

/// The look after an action: a failed action takes no popup in, since
/// nothing says the page came from it; a later plain look still may.
fn look_after_action(tabs: &mut TabSet, pages: &[PageTarget], succeeded: bool) -> tabs::Changes {
    tabs.refresh(pages, succeeded)
}

fn closed_tab(tabs: &TabSet, index: usize) -> Error {
    let label = TabSet::label(index);
    let open: Vec<_> = tabs.infos().into_iter().filter(|tab| !tab.closed).collect();
    refs::stale(format!(
        "tab {label} was closed; choose another with `qracer tab --switch`"
    ))
    .with_details(json!({"reason": "tab_closed", "tab": label, "open_tabs": open}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(id: &str, opener: Option<&str>) -> PageTarget {
        PageTarget {
            id: id.to_owned(),
            url: format!("http://127.0.0.1/{id}"),
            title: id.to_owned(),
            opener: opener.map(str::to_owned),
        }
    }

    /// Harm if it fails: a popup that opened after the action's look is
    /// missing from `qracer tab` until some later action succeeds, or a
    /// failed action or a shared browser takes it in.
    #[test]
    fn a_late_popup_shows_up_in_the_next_tab_listing_of_a_launched_browser() {
        let mut own = TabSet::new("own", [], false);
        let before = [page("own", None)];
        assert!(look_after_action(&mut own, &before, true).opened.is_empty());
        let late = [page("own", None), page("late", Some("own"))];
        assert_eq!(look(&mut own, &late).opened, [1]);
        assert_eq!(own.infos()[1].tab, "t2");

        let mut failed = TabSet::new("own", [], false);
        assert!(
            look_after_action(&mut failed, &late, false)
                .opened
                .is_empty()
        );
        assert_eq!(failed.len(), 1);
        assert_eq!(look(&mut failed, &late).opened, [1]);

        let mut shared = TabSet::new("own", [], true);
        assert!(look(&mut shared, &late).opened.is_empty());
        assert!(
            look_after_action(&mut shared, &late, true)
                .opened
                .is_empty()
        );
        assert_eq!(shared.len(), 1);
    }
}
