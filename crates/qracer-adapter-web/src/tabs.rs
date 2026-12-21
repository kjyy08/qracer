use std::collections::HashSet;

use qracer_core::adapter::TabInfo;
use qracer_core::{Error, Result};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageTarget {
    pub id: String,
    pub url: String,
    pub title: String,
    pub opener: Option<String>,
}

pub fn page_targets(answer: &Value) -> Vec<PageTarget> {
    answer["targetInfos"]
        .as_array()
        .map(|infos| {
            infos
                .iter()
                .filter(|info| info["type"] == "page")
                .filter_map(|info| {
                    Some(PageTarget {
                        id: info["targetId"].as_str()?.to_owned(),
                        url: info["url"].as_str().unwrap_or_default().to_owned(),
                        title: info["title"].as_str().unwrap_or_default().to_owned(),
                        opener: info["openerId"].as_str().map(str::to_owned),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn pick<'a>(pages: &'a [PageTarget], wanted: &str, prefix: bool) -> Result<&'a PageTarget> {
    let exact: Vec<&PageTarget> = pages.iter().filter(|p| p.url == wanted).collect();
    let found = if exact.is_empty() && prefix {
        pages.iter().filter(|p| p.url.starts_with(wanted)).collect()
    } else {
        exact
    };
    let listed = || {
        pages
            .iter()
            .map(|p| json!({"url": p.url, "title": p.title}))
            .collect::<Vec<_>>()
    };
    match found.as_slice() {
        [one] => Ok(one),
        [] => Err(Error::adapter_failed(format!(
            "no page of the connected browser has the URL {wanted:?}{}",
            if prefix { " or starts with it" } else { "" }
        ))
        .with_details(json!({"reason": "no_matching_page", "wanted": wanted, "pages": listed()}))),
        many => Err(Error::adapter_failed(format!(
            "{} pages of the connected browser match {wanted:?}; give a longer URL",
            many.len()
        ))
        .with_details(json!({"reason": "ambiguous_page", "wanted": wanted, "pages": listed()}))),
    }
}

/// The session's tab and what it opened. A page belongs to the session only
/// when the browser names one of these as its opener, so pages the user or
/// another client opened are never listed, attached to or closed.
///
/// The opener alone proves nothing in a browser others use too: another
/// client attached to the same tab opens popups with that same opener, at
/// any moment, and the browser does not say which client opened a page. So
/// in a shared browser (connected or attached) no popup is ever taken in:
/// the session keeps its one tab, and pages opened from it are only counted.
/// Only in a browser the session launched for itself is the opener enough.
#[derive(Debug, Default)]
pub struct TabSet {
    tabs: Vec<Tab>,
    /// Pages that were already open when the session took its tab, and in a
    /// shared browser the popups already counted.
    foreign: HashSet<String>,
    /// The browser is not one this session launched for itself alone.
    shared: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tab {
    pub id: String,
    pub url: String,
    pub title: String,
    pub opener: Option<usize>,
    pub closed: bool,
}

/// What a refresh found; indexes into the set.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub opened: Vec<usize>,
    pub closed: Vec<usize>,
    /// In a shared browser: pages first seen whose opener is the session's
    /// tab. Nothing tells who opened them, so they are not taken in.
    pub untracked: usize,
}

impl TabSet {
    pub fn new(first: &str, foreign: impl IntoIterator<Item = String>, shared: bool) -> Self {
        let mut foreign: HashSet<String> = foreign.into_iter().collect();
        foreign.remove(first);
        TabSet {
            shared,
            tabs: vec![Tab {
                id: first.to_owned(),
                url: String::new(),
                title: String::new(),
                opener: None,
                closed: false,
            }],
            foreign,
        }
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn get(&self, index: usize) -> &Tab {
        &self.tabs[index]
    }

    pub fn position(&self, id: &str) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == id)
    }

    pub fn label(index: usize) -> String {
        format!("t{}", index + 1)
    }

    pub fn index(&self, label: &str) -> Option<usize> {
        (0..self.tabs.len()).find(|&index| Self::label(index) == label)
    }

    pub fn shared(&self) -> bool {
        self.shared
    }

    /// The tab with `id` when the set knows it is closed, however many tabs
    /// it holds.
    pub fn closed_index(&self, id: &str) -> Option<usize> {
        self.position(id).filter(|&index| self.tabs[index].closed)
    }

    /// Takes in the browser's current pages. Without `adopt` (the look after
    /// a failed action) new popups are left for a later look, which takes
    /// them in; in a shared browser they are never taken in.
    pub fn refresh(&mut self, pages: &[PageTarget], adopt: bool) -> Changes {
        let mut changes = Changes::default();
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            match pages.iter().find(|page| page.id == tab.id) {
                Some(page) => {
                    tab.url.clone_from(&page.url);
                    tab.title.clone_from(&page.title);
                }
                None if !tab.closed => {
                    tab.closed = true;
                    changes.closed.push(index);
                }
                None => {}
            }
        }
        // A popup of a popup may be listed before its opener.
        loop {
            let found = pages.iter().find_map(|page| {
                if self.foreign.contains(&page.id) || self.position(&page.id).is_some() {
                    return None;
                }
                let opener = self.position(page.opener.as_deref()?)?;
                Some((page, opener))
            });
            let Some((page, opener)) = found else {
                return changes;
            };
            if self.shared {
                self.foreign.insert(page.id.clone());
                changes.untracked += 1;
                continue;
            }
            if !adopt {
                return changes;
            }
            changes.opened.push(self.tabs.len());
            self.tabs.push(Tab {
                id: page.id.clone(),
                url: page.url.clone(),
                title: page.title.clone(),
                opener: Some(opener),
                closed: false,
            });
        }
    }

    pub fn info(&self, index: usize) -> TabInfo {
        let tab = &self.tabs[index];
        TabInfo {
            tab: Self::label(index),
            url: shown_url(&tab.url),
            title: tab.title.chars().take(TITLE_CHARS).collect(),
            opener: tab.opener.map(Self::label),
            closed: tab.closed,
        }
    }

    pub fn infos(&self) -> Vec<TabInfo> {
        (0..self.tabs.len()).map(|index| self.info(index)).collect()
    }

    /// Open popups the session took in, newest first.
    #[cfg(test)]
    pub fn open_popups(&self) -> Vec<String> {
        self.tabs
            .iter()
            .skip(1)
            .rev()
            .filter(|tab| !tab.closed)
            .map(|tab| tab.id.clone())
            .collect()
    }
}

const TITLE_CHARS: usize = 200;

/// A URL as tab listings record it: sign-in popups carry tokens in the query
/// and fragment, and evidence bundles are passed on.
pub fn shown_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("data:") {
        let media = rest.split([',', ';']).next().unwrap_or_default();
        return format!("data:{media},…");
    }
    let (base, cut) = match url.find(['?', '#']) {
        Some(at) => (&url[..at], Some(&url[at..at + 1])),
        None => (url, None),
    };
    let mut shown = base.to_owned();
    if let Some(start) = base.find("://").map(|at| at + 3) {
        let authority = base[start..].find('/').unwrap_or(base.len() - start);
        if let Some(user) = base[start..start + authority].rfind('@') {
            shown.replace_range(start..start + user + 1, "");
        }
    }
    if let Some(mark) = cut {
        shown.push_str(mark);
        shown.push('…');
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;
    use qracer_core::ErrorCode;

    fn answer() -> Value {
        json!({"targetInfos": [
            {"targetId": "A", "type": "page", "url": "file:///app/index.html", "title": "Main"},
            {"targetId": "B", "type": "page", "url": "file:///app/index.html#/settings", "title": "Settings"},
            {"targetId": "C", "type": "service_worker", "url": "file:///app/sw.js"},
            {"targetId": "D", "type": "page", "url": "https://example.com/a", "title": "Ex"},
            {"type": "page", "url": "https://broken/"}
        ]})
    }

    fn page(id: &str, opener: Option<&str>) -> PageTarget {
        PageTarget {
            id: id.to_owned(),
            url: format!("http://127.0.0.1/{id}"),
            title: id.to_owned(),
            opener: opener.map(str::to_owned),
        }
    }

    /// Harm if it fails: qracer lists, drives or closes a tab of the user.
    #[test]
    fn only_pages_the_session_tab_led_to_belong_to_it() {
        let mut tabs = TabSet::new("own", ["user".to_owned(), "earlier".to_owned()], false);
        let changes = tabs.refresh(
            &[
                page("user", None),
                page("user-popup", Some("user")),
                page("unrelated", None),
                // Already open when the session attached, although `own` opened it.
                page("earlier", Some("own")),
                page("grandchild", Some("child")),
                page("child", Some("own")),
                page("own", None),
            ],
            true,
        );
        assert_eq!(changes.opened, [1, 2]);
        let listed: Vec<_> = tabs
            .infos()
            .into_iter()
            .map(|t| (t.tab, t.title, t.opener))
            .collect();
        assert_eq!(
            listed,
            [
                ("t1".into(), "own".into(), None),
                ("t2".into(), "child".into(), Some("t1".into())),
                ("t3".into(), "grandchild".into(), Some("t2".into())),
            ]
        );
        assert_eq!(tabs.open_popups(), ["grandchild", "child"]);
    }

    /// Harm if it fails: an old label silently names another page, and input
    /// meant for a closed popup lands elsewhere.
    #[test]
    fn a_closed_tab_keeps_its_label_and_later_popups_get_new_ones() {
        let mut tabs = TabSet::new("own", [], false);
        tabs.refresh(&[page("own", None), page("first", Some("own"))], true);
        let changes = tabs.refresh(&[page("own", None), page("second", Some("own"))], true);
        assert_eq!(
            changes,
            Changes {
                opened: vec![2],
                closed: vec![1],
                untracked: 0,
            }
        );
        assert!(tabs.info(1).closed);
        assert_eq!(tabs.info(2).tab, "t3");
        assert_eq!(tabs.index("t2"), Some(1));
        assert_eq!(tabs.index("t4"), None);
        assert_eq!(tabs.index("t02"), None);
        assert_eq!(tabs.open_popups(), ["second"]);
    }

    /// Harm if it fails: a session lists, drives or closes a popup that
    /// another client attached to the same tab opened, even when both look
    /// right after their own actions at the same moment.
    #[test]
    fn in_a_shared_browser_no_popup_is_taken_in_even_when_looks_overlap() {
        // A opened `shared` in a browser it connected to; B attached to it.
        let mut a = TabSet::new("shared", ["user".to_owned()], true);
        let mut b = TabSet::new("shared", ["user".to_owned()], true);
        let mut pages = vec![page("user", None), page("shared", None)];
        a.refresh(&pages, true);
        b.refresh(&pages, true);

        // Both act at once; both popups are there when both look.
        pages.push(page("a-pop", Some("shared")));
        pages.push(page("b-pop", Some("shared")));
        pages.push(page("b-child", Some("b-pop")));
        for set in [&mut a, &mut b] {
            let changes = set.refresh(&pages, true);
            assert!(changes.opened.is_empty());
            assert_eq!(changes.untracked, 2, "only pages opened from `shared`");
            assert_eq!(set.len(), 1);
            assert!(set.open_popups().is_empty());
            assert_eq!(set.index("t2"), None);
        }
        // Counted once, never taken in later either.
        let again = a.refresh(&pages, true);
        assert_eq!((again.opened.len(), again.untracked), (0, 0));

        // A browser launched for the session alone takes them by opener.
        let mut own = TabSet::new("shared", [], false);
        assert_eq!(own.refresh(&pages, true).opened.len(), 3);
    }

    /// Harm if it fails: a popup that appeared around a failed action is
    /// taken as that action's result.
    #[test]
    fn a_failed_action_takes_no_popup_in() {
        let mut own = TabSet::new("own", [], false);
        let pages = [page("own", None), page("pop", Some("own"))];
        let failed = own.refresh(&pages, false);
        assert!(failed.opened.is_empty());
        assert!(own.open_popups().is_empty());
        // In the session's own browser the opener still proves it later.
        assert_eq!(own.refresh(&pages, true).opened, [1]);

        let mut shared = TabSet::new("own", [], true);
        assert!(shared.refresh(&pages, false).opened.is_empty());
        assert!(shared.refresh(&pages, true).opened.is_empty());
        assert!(shared.open_popups().is_empty());
    }

    /// Harm if it fails: with no popup ever opened, input still goes to a
    /// session tab that is already known to be closed.
    #[test]
    fn a_closed_first_tab_is_known_without_any_popup() {
        let mut tabs = TabSet::new("own", [], false);
        assert_eq!(tabs.closed_index("own"), None);
        tabs.refresh(&[page("other", None)], false);
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs.closed_index("own"), Some(0));
    }

    /// Harm if it fails: a sign-in token is written into an evidence bundle.
    #[test]
    fn listed_urls_carry_no_query_fragment_or_user_info() {
        for (url, shown) in [
            (
                "https://id.example/cb?code=secret#x",
                "https://id.example/cb?…",
            ),
            (
                "https://id.example/cb#access_token=secret",
                "https://id.example/cb#…",
            ),
            ("https://me:pw@id.example/a@b", "https://id.example/a@b"),
            ("data:text/html,<p>secret</p>", "data:text/html,…"),
            ("about:blank", "about:blank"),
        ] {
            assert_eq!(shown_url(url), shown, "{url}");
        }
    }

    #[test]
    fn only_pages_with_an_id_are_listed() {
        let pages = page_targets(&answer());
        let ids: Vec<&str> = pages.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["A", "B", "D"]);
        assert!(page_targets(&json!({})).is_empty());
    }

    #[test]
    fn an_exact_url_wins_over_prefix_matches() {
        let pages = page_targets(&answer());
        assert_eq!(
            pick(&pages, "file:///app/index.html", true).unwrap().id,
            "A"
        );
        assert_eq!(
            pick(&pages, "file:///app/index.html", false).unwrap().id,
            "A"
        );
        assert_eq!(pick(&pages, "https://example.com/", true).unwrap().id, "D");
    }

    #[test]
    fn no_match_and_several_matches_are_refused_with_the_pages() {
        let pages = page_targets(&answer());
        let none = pick(&pages, "https://example.com/", false).unwrap_err();
        assert_eq!(none.code, ErrorCode::AdapterFailed);
        assert_eq!(none.details["reason"], "no_matching_page");
        assert_eq!(none.details["pages"].as_array().unwrap().len(), 3);
        let many = pick(&pages, "file:///app/", true).unwrap_err();
        assert_eq!(many.details["reason"], "ambiguous_page");
    }
}
