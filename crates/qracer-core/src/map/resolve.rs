//! Finding the node a scene step names in a snapshot (`qracer map run`).

use crate::adapter::Node;
use crate::session::ElementRef;

use super::scene::TargetSpec;
use super::validate::FeatureMap;
use crate::condition::Find;

/// A `find` narrowed by an enclosing node and a 1-based pick.
#[derive(Debug, Clone, PartialEq)]
pub struct Selector {
    pub find: Find,
    pub within: Option<Box<Selector>>,
    pub nth: Option<u32>,
}

/// What a selector found in one snapshot.
#[derive(Debug, Clone, PartialEq)]
pub enum Resolution {
    /// Exactly one node; its `@<generation>:e<n>` ref.
    Found(String),
    Missing,
    /// Several nodes and no `nth` to pick one.
    Ambiguous(usize),
}

impl Resolution {
    pub fn status(&self) -> &'static str {
        match self {
            Resolution::Found(_) => "resolved",
            Resolution::Missing => "missing",
            Resolution::Ambiguous(_) => "ambiguous",
        }
    }
}

/// The selector of a step's target. Element ids are expanded through the
/// map, including an element's `within` chain.
pub fn selector(map: &FeatureMap, target: TargetSpec<'_>) -> Result<Selector, String> {
    let base = match (target.find, target.element) {
        (Some(find), None) => Selector {
            find: find.clone(),
            within: None,
            nth: None,
        },
        (None, Some(id)) => element_selector(map, id, 0)?,
        _ => return Err("the step needs exactly one of find or element".into()),
    };
    Ok(Selector {
        within: match target.within {
            Some(find) => Some(Box::new(Selector {
                find: find.clone(),
                within: base.within.clone(),
                nth: None,
            })),
            None => base.within,
        },
        nth: target.nth.or(base.nth),
        find: base.find,
    })
}

fn element_selector(map: &FeatureMap, id: &str, depth: usize) -> Result<Selector, String> {
    if depth > 32 {
        return Err(format!("element {id:?} is nested too deeply (a cycle?)"));
    }
    let (_, element) = map
        .element(id)
        .ok_or_else(|| format!("element {id:?} is not defined"))?;
    let within = match &element.within {
        Some(parent) => Some(Box::new(element_selector(map, parent, depth + 1)?)),
        None => None,
    };
    Ok(Selector {
        find: element.find.clone(),
        within,
        nth: element.nth,
    })
}

/// Looks for the selector's node in `root` (a snapshot tree with refs).
pub fn resolve(root: &Node, selector: &Selector, generation: u64) -> Resolution {
    let scope: &Node = match &selector.within {
        Some(within) => match resolve_node(root, within) {
            Ok(node) => node,
            Err(resolution) => {
                return match resolution {
                    Resolution::Ambiguous(n) => Resolution::Ambiguous(n),
                    _ => Resolution::Missing,
                };
            }
        },
        None => root,
    };
    let mut matches = Vec::new();
    let skip_scope = selector.within.is_some();
    walk(scope, skip_scope, &mut |node| {
        if selector.find.matches(node) {
            matches.push(node);
        }
    });
    pick(matches, selector.nth).map_or_else(
        |r| r,
        |node| Resolution::Found(ElementRef::new(generation, node.element).to_string()),
    )
}

fn resolve_node<'a>(root: &'a Node, selector: &Selector) -> Result<&'a Node, Resolution> {
    let scope: &Node = match &selector.within {
        Some(within) => resolve_node(root, within)?,
        None => root,
    };
    let mut matches = Vec::new();
    walk(scope, selector.within.is_some(), &mut |node| {
        if selector.find.matches(node) {
            matches.push(node);
        }
    });
    pick(matches, selector.nth)
}

fn pick(matches: Vec<&Node>, nth: Option<u32>) -> Result<&Node, Resolution> {
    match nth {
        Some(n) => matches
            .get((n as usize).saturating_sub(1))
            .copied()
            .ok_or(Resolution::Missing),
        None => match matches.len() {
            0 => Err(Resolution::Missing),
            1 => Ok(matches[0]),
            n => Err(Resolution::Ambiguous(n)),
        },
    }
}

/// Pre-order walk; `skip_root` leaves out `node` itself (a `within` scope).
fn walk<'a>(node: &'a Node, skip_root: bool, visit: &mut impl FnMut(&'a Node)) {
    if !skip_root {
        visit(node);
    }
    for child in &node.children {
        walk(child, false, visit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tree() -> Node {
        Node::from_ref_value(
            &json!({"ref": "@1:e1", "role": "window", "name": "설정", "children": [
                {"ref": "@1:e2", "role": "group", "name": "앱 설정", "children": [
                    {"ref": "@1:e3", "role": "button", "name": "일반"}
                ]},
                {"ref": "@1:e4", "role": "group", "name": "AI", "children": [
                    {"ref": "@1:e5", "role": "button", "name": "일반"},
                    {"ref": "@1:e6", "role": "button", "name": "AI 모델 및 도구"}
                ]}
            ]}),
        )
        .unwrap()
    }

    fn find(role: &str, name: &str) -> Find {
        Find {
            role: Some(role.into()),
            name: Some(name.into()),
            ..Find::default()
        }
    }

    fn plain(find: Find) -> Selector {
        Selector {
            find,
            within: None,
            nth: None,
        }
    }

    #[test]
    fn a_unique_match_resolves_and_duplicates_are_ambiguous() {
        let tree = tree();
        assert_eq!(
            resolve(&tree, &plain(find("button", "AI 모델 및 도구")), 1),
            Resolution::Found("@1:e6".into())
        );
        assert_eq!(
            resolve(&tree, &plain(find("button", "일반")), 1),
            Resolution::Ambiguous(2)
        );
        assert_eq!(
            resolve(&tree, &plain(find("button", "없음")), 1),
            Resolution::Missing
        );
    }

    #[test]
    fn within_and_nth_pick_one_of_the_same_names() {
        let tree = tree();
        let in_ai = Selector {
            within: Some(Box::new(plain(find("group", "AI")))),
            ..plain(find("button", "일반"))
        };
        assert_eq!(resolve(&tree, &in_ai, 1), Resolution::Found("@1:e5".into()));
        let first = Selector {
            nth: Some(1),
            ..plain(find("button", "일반"))
        };
        assert_eq!(resolve(&tree, &first, 1), Resolution::Found("@1:e3".into()));
        let third = Selector {
            nth: Some(3),
            ..plain(find("button", "일반"))
        };
        assert_eq!(resolve(&tree, &third, 1), Resolution::Missing);
        let missing_scope = Selector {
            within: Some(Box::new(plain(find("group", "음성")))),
            ..plain(find("button", "일반"))
        };
        assert_eq!(resolve(&tree, &missing_scope, 1), Resolution::Missing);
        let scope_itself = Selector {
            within: Some(Box::new(plain(find("group", "AI")))),
            ..plain(find("group", "AI"))
        };
        assert_eq!(resolve(&tree, &scope_itself, 1), Resolution::Missing);
    }
}
