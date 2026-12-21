//! Element numbers of web snapshots and what they point to.
//!
//! An element is a DOM node (`backendDOMNodeId`) in one document. A document
//! is identified by its frame and the loader that loaded it: when a frame
//! navigates, or an iframe's document is replaced, the loader changes and the
//! refs into the old document become stale. Element numbers stay the same for
//! the same node of the same document across snapshots, so an agent can tell
//! that `@3:e12` and `@4:e12` are the same button; the core still accepts only
//! refs of the latest generation.

use std::collections::{HashMap, HashSet};

use qracer_core::{Error, ErrorCode, Result};
use serde_json::json;

/// One loaded document.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DocKey {
    pub frame_id: String,
    pub loader_id: String,
}

/// A node within a document: its DOM node, or for accessibility nodes without
/// one, the accessibility node id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NodeKey {
    Dom(i64),
    Ax(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefTarget {
    pub doc: DocKey,
    pub node: NodeKey,
}

#[derive(Debug, Default)]
pub struct RefTable {
    next: u32,
    numbers: HashMap<(DocKey, NodeKey), u32>,
    generation: Option<u64>,
    current: HashMap<u32, RefTarget>,
}

impl RefTable {
    /// Starts the snapshot of `generation`. Elements of the previous snapshot
    /// are forgotten; numbers of documents that no longer exist are dropped.
    pub fn begin(&mut self, generation: u64, live_docs: &HashSet<DocKey>) {
        self.generation = Some(generation);
        self.current.clear();
        self.numbers.retain(|(doc, _), _| live_docs.contains(doc));
    }

    /// Generation of the latest successful snapshot.
    pub fn generation(&self) -> Option<u64> {
        self.generation
    }

    /// Forgets the current snapshot (it failed); every ref is stale until the
    /// next successful snapshot.
    pub fn invalidate(&mut self) {
        self.generation = None;
        self.current.clear();
    }

    /// Number for a node of the snapshot being built. `dom` is the node's
    /// `backendDOMNodeId`; `ax_id` its accessibility node id, used when there
    /// is no DOM node or the DOM node already appeared in this snapshot.
    pub fn assign(&mut self, doc: &DocKey, dom: Option<i64>, ax_id: &str) -> u32 {
        let primary = match dom {
            Some(id) => NodeKey::Dom(id),
            None => NodeKey::Ax(ax_id.to_owned()),
        };
        let key = match self.numbers.get(&(doc.clone(), primary.clone())) {
            Some(n) if self.current.contains_key(n) => NodeKey::Ax(ax_id.to_owned()),
            _ => primary,
        };
        let number = match self.numbers.get(&(doc.clone(), key.clone())) {
            Some(&n) => n,
            None => {
                self.next += 1;
                self.numbers.insert((doc.clone(), key.clone()), self.next);
                self.next
            }
        };
        self.current.insert(
            number,
            RefTarget {
                doc: doc.clone(),
                node: key,
            },
        );
        number
    }

    /// Element number of a DOM node in the current snapshot.
    pub fn element_of(&self, doc: &DocKey, dom: i64) -> Option<u32> {
        self.numbers
            .get(&(doc.clone(), NodeKey::Dom(dom)))
            .copied()
            .filter(|n| self.current.contains_key(n))
    }

    /// What `element` of `generation` points to.
    pub fn resolve(&self, generation: u64, element: u32) -> Result<&RefTarget> {
        if self.generation != Some(generation) {
            return Err(stale(format!(
                "@{generation}:e{element} is not from the latest web snapshot"
            )));
        }
        self.current.get(&element).ok_or_else(|| {
            stale(format!(
                "e{element} is not in the snapshot of generation {generation}"
            ))
        })
    }
}

/// Checks that the target's document is still the one loaded in its frame.
pub fn check_document(target: &RefTarget, live_docs: &HashSet<DocKey>) -> Result<()> {
    if live_docs.contains(&target.doc) {
        return Ok(());
    }
    let replaced = live_docs
        .iter()
        .any(|doc| doc.frame_id == target.doc.frame_id);
    let message = if replaced {
        "the element's document was replaced (the frame navigated); take a new snapshot"
    } else {
        "the element's frame no longer exists; take a new snapshot"
    };
    Err(stale(message).with_details(json!({
        "frame_id": target.doc.frame_id,
        "reason": if replaced { "document_replaced" } else { "frame_removed" },
    })))
}

pub fn stale(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::StaleRef, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(frame: &str, loader: &str) -> DocKey {
        DocKey {
            frame_id: frame.into(),
            loader_id: loader.into(),
        }
    }

    fn live(docs: &[&DocKey]) -> HashSet<DocKey> {
        docs.iter().map(|d| (*d).clone()).collect()
    }

    #[test]
    fn numbers_are_stable_within_a_document() {
        let main = doc("F1", "L1");
        let mut table = RefTable::default();
        table.begin(1, &live(&[&main]));
        let a = table.assign(&main, Some(10), "1");
        let b = table.assign(&main, Some(11), "2");
        assert_ne!(a, b);
        assert_eq!(
            table.resolve(1, a).unwrap().node,
            NodeKey::Dom(10),
            "element maps to its backend node"
        );

        table.begin(2, &live(&[&main]));
        let b2 = table.assign(&main, Some(11), "7");
        assert_eq!(b2, b, "same node, same number");
        assert!(table.resolve(1, b).is_err(), "older generation is stale");
        assert_eq!(
            table.resolve(2, a).unwrap_err().code,
            ErrorCode::StaleRef,
            "node missing from the new snapshot"
        );
        assert_eq!(table.element_of(&main, 11), Some(b));
        assert_eq!(table.element_of(&main, 10), None);
    }

    #[test]
    fn replaced_document_gets_new_numbers_and_old_refs_go_stale() {
        let main = doc("F1", "L1");
        let frame_old = doc("F2", "L2");
        let mut table = RefTable::default();
        table.begin(1, &live(&[&main, &frame_old]));
        let inner = table.assign(&frame_old, Some(50), "9");
        let target = table.resolve(1, inner).unwrap().clone();
        assert!(check_document(&target, &live(&[&main, &frame_old])).is_ok());

        // The iframe navigates: same frame, new loader.
        let frame_new = doc("F2", "L3");
        let error = check_document(&target, &live(&[&main, &frame_new])).unwrap_err();
        assert_eq!(error.code, ErrorCode::StaleRef);
        assert_eq!(error.details["reason"], "document_replaced");

        // The iframe element is removed: the frame is gone.
        let error = check_document(&target, &live(&[&main])).unwrap_err();
        assert_eq!(error.details["reason"], "frame_removed");

        // Next snapshot: the same backend id in the new document is a new element.
        table.begin(2, &live(&[&main, &frame_new]));
        let renewed = table.assign(&frame_new, Some(50), "9");
        assert_ne!(renewed, inner);
    }

    #[test]
    fn duplicate_dom_node_and_missing_dom_node_get_their_own_numbers() {
        let main = doc("F1", "L1");
        let mut table = RefTable::default();
        table.begin(1, &live(&[&main]));
        let first = table.assign(&main, Some(5), "1");
        let second = table.assign(&main, Some(5), "2");
        let text = table.assign(&main, None, "3");
        assert_eq!(
            [first, second, text].iter().collect::<HashSet<_>>().len(),
            3
        );
        assert_eq!(
            table.resolve(1, text).unwrap().node,
            NodeKey::Ax("3".into())
        );
    }

    #[test]
    fn failed_snapshot_invalidates_everything() {
        let main = doc("F1", "L1");
        let mut table = RefTable::default();
        table.begin(1, &live(&[&main]));
        let a = table.assign(&main, Some(1), "1");
        table.invalidate();
        assert_eq!(table.resolve(1, a).unwrap_err().code, ErrorCode::StaleRef);
    }
}
