//! Where a Flutter app itself places a semantics node, read from the two
//! debug dumps of its semantics tree.
//!
//! The engine can report an accessibility frame that is not where the node is
//! drawn. A node that `OverlayPortal` moves under another node for traversal
//! (a popover or menu anchored to a chip) keeps its geometry in the overlay,
//! yet AppKit gets a one-point-high frame on the anchor's edge.
//!
//! The traversal-order dump has the same shape as the accessibility tree; the
//! inverse-hit-test-order dump nests each node under the node its rectangle
//! and transform are relative to.
use std::collections::HashMap;

/// One step from the group that holds a Flutter view down to an element:
/// which child was taken and how many children the node at this step has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxStep {
    pub index: usize,
    pub children: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// How a node's printed rectangle relates to its parent's coordinates, as
/// `SemanticsNode.debugFillProperties` prints it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Placement {
    /// A translation, already added to the printed rectangle.
    Shifted,
    Scaled(f64),
    Transformed(Affine),
}

/// `x' = a·x + b·y + tx`, `y' = c·x + d·y + ty`, as `[a, b, tx, c, d, ty]`.
type Affine = [f64; 6];

const IDENTITY: Affine = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
const TEXT_PROPERTIES: [&str; 4] = ["label", "value", "hint", "tooltip"];

#[derive(Debug, Clone, PartialEq)]
struct DumpNode {
    id: u32,
    rect: Rect,
    placement: Placement,
    texts: Vec<String>,
    labels: Vec<String>,
    /// Shown by AppKit as part of the merge boundary above it.
    merged_up: bool,
    children: Vec<usize>,
}

impl Placement {
    /// The transform into the parent's coordinates and the rectangle in the
    /// node's own.
    fn local(self, printed: Rect) -> (Affine, Rect) {
        match self {
            Self::Shifted => (
                [1.0, 0.0, printed.x, 0.0, 1.0, printed.y],
                Rect {
                    x: 0.0,
                    y: 0.0,
                    ..printed
                },
            ),
            Self::Scaled(scale) => ([scale, 0.0, 0.0, 0.0, scale, 0.0], printed),
            Self::Transformed(affine) => (affine, printed),
        }
    }
}

fn compose(outer: Affine, inner: Affine) -> Affine {
    let [a, b, tx, c, d, ty] = outer;
    let [e, f, ux, g, h, uy] = inner;
    [
        a * e + b * g,
        a * f + b * h,
        a * ux + b * uy + tx,
        c * e + d * g,
        c * f + d * h,
        c * ux + d * uy + ty,
    ]
}

fn bounds(affine: Affine, rect: Rect) -> Rect {
    let [a, b, tx, c, d, ty] = affine;
    let corners = [
        (rect.x, rect.y),
        (rect.x + rect.w, rect.y),
        (rect.x, rect.y + rect.h),
        (rect.x + rect.w, rect.y + rect.h),
    ]
    .map(|(x, y)| (a * x + b * y + tx, c * x + d * y + ty));
    let (mut left, mut top) = (f64::INFINITY, f64::INFINITY);
    let (mut right, mut bottom) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for (x, y) in corners {
        left = left.min(x);
        top = top.min(y);
        right = right.max(x);
        bottom = bottom.max(y);
    }
    Rect {
        x: left,
        y: top,
        w: right - left,
        h: bottom - top,
    }
}

fn numbers(text: &str, separator: char) -> Option<Vec<f64>> {
    text.split(separator)
        .map(|number| number.trim().parse().ok())
        .collect()
}

/// `Rect.fromLTRB(l, t, r, b)` and what follows it.
fn rect_line(line: &str) -> Option<(Rect, Placement)> {
    let (sides, rest) = line.strip_prefix("Rect.fromLTRB(")?.split_once(')')?;
    let [left, top, right, bottom] = numbers(sides, ',')?[..] else {
        return None;
    };
    let rect = Rect {
        x: left,
        y: top,
        w: right - left,
        h: bottom - top,
    };
    let rest = rest.trim();
    let placement = if rest.is_empty() {
        Placement::Shifted
    } else if let Some(scale) = rest.strip_prefix("scaled by ") {
        Placement::Scaled(scale.strip_suffix('x')?.parse().ok()?)
    } else {
        let rows = rest
            .strip_prefix("with transform [")?
            .strip_suffix(']')?
            .split("; ")
            .map(|row| numbers(row, ','))
            .collect::<Option<Vec<_>>>()?;
        let (Some([a, b, _, tx]), Some([c, d, _, ty])) = (
            rows.first()
                .and_then(|row| <[f64; 4]>::try_from(row.as_slice()).ok()),
            rows.get(1)
                .and_then(|row| <[f64; 4]>::try_from(row.as_slice()).ok()),
        ) else {
            return None;
        };
        Placement::Transformed([a, b, tx, c, d, ty])
    };
    Some((rect, placement))
}

/// The nodes of one dump, the root first, each with its children in the
/// dump's order.
fn parse_dump(dump: &str) -> Option<Vec<DumpNode>> {
    let is_drawn = |c: char| c.is_whitespace() || ('\u{2500}'..='\u{257f}').contains(&c);
    let mut nodes: Vec<DumpNode> = Vec::new();
    let mut rects: Vec<Option<(Rect, Placement)>> = Vec::new();
    let mut open: Vec<(usize, usize)> = Vec::new();
    let mut quoted: Option<(&str, String)> = None;
    let mut named: Option<&str> = None;
    for raw in dump.lines() {
        let line = raw.trim_start_matches(is_drawn).trim_end();
        if let Some((property, text)) = quoted.as_mut() {
            text.push('\n');
            text.push_str(line);
            if let Some(whole) = text.strip_suffix('"') {
                let whole = whole.to_owned();
                nodes.last_mut()?.add_text(property, whole);
                quoted = None;
            }
            continue;
        }
        // A text with a line break is printed as a quoted block below its
        // bare name.
        if let Some(property) = named.take()
            && let Some(text) = line.strip_prefix('"')
        {
            match text.strip_suffix('"') {
                Some(whole) => nodes.last_mut()?.add_text(property, whole.to_owned()),
                None => quoted = Some((property, text.to_owned())),
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("SemanticsNode#") {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let id = digits.parse().ok()?;
            let column = raw.chars().count() - raw.trim_start_matches(is_drawn).chars().count();
            while open.last().is_some_and(|(at, _)| *at >= column) {
                open.pop();
            }
            let index = nodes.len();
            match open.last() {
                Some((_, parent)) => nodes[*parent].children.push(index),
                None if index > 0 => return None,
                None => {}
            }
            nodes.push(DumpNode {
                id,
                rect: Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 0.0,
                    h: 0.0,
                },
                placement: Placement::Shifted,
                texts: Vec::new(),
                labels: Vec::new(),
                merged_up: false,
                children: Vec::new(),
            });
            rects.push(None);
            open.push((column, index));
            continue;
        }
        let Some(node) = nodes.last_mut() else {
            continue;
        };
        if line.starts_with("Rect.") {
            *rects.last_mut()? = Some(rect_line(line)?);
        } else if line.starts_with("merged up") {
            node.merged_up = true;
        } else if let Some((property, rest)) = TEXT_PROPERTIES
            .iter()
            .find_map(|property| Some((*property, line.strip_prefix(property)?.strip_prefix(':')?)))
        {
            if rest.is_empty() {
                named = Some(property);
            } else if let Some(text) = rest.strip_prefix(" \"") {
                match text.strip_suffix('"') {
                    Some(whole) => node.add_text(property, whole.to_owned()),
                    None => quoted = Some((property, text.to_owned())),
                }
            }
        }
    }
    for (node, rect) in nodes.iter_mut().zip(rects) {
        (node.rect, node.placement) = rect?;
    }
    (!nodes.is_empty() && quoted.is_none()).then_some(nodes)
}

impl DumpNode {
    fn add_text(&mut self, property: &str, text: String) {
        if property == "label" {
            self.labels.push(text.clone());
        }
        self.texts.push(text);
    }
}

fn merged_labels(nodes: &[DumpNode], index: usize, labels: &mut Vec<String>) {
    labels.extend(nodes[index].labels.iter().cloned());
    for child in &nodes[index].children {
        merged_labels(nodes, *child, labels);
    }
}

/// Folds every subtree merged up into a merge boundary into that node, as
/// AppKit shows it: without those children, labelled with every label of the
/// boundary and the merged nodes, one per line.
fn fold_merged(nodes: &mut [DumpNode]) {
    for index in 0..nodes.len() {
        let (merged, kept): (Vec<usize>, Vec<usize>) = nodes[index]
            .children
            .iter()
            .partition(|child| nodes[**child].merged_up);
        if merged.is_empty() {
            continue;
        }
        let mut labels = nodes[index].labels.clone();
        for child in merged {
            merged_labels(nodes, child, &mut labels);
        }
        nodes[index].children = kept;
        nodes[index].texts.push(labels.join("\n"));
    }
}

fn place(nodes: &[DumpNode], index: usize, parent: Affine, placed: &mut HashMap<u32, Rect>) {
    let node = &nodes[index];
    let (to_parent, local) = node.placement.local(node.rect);
    let to_root = compose(parent, to_parent);
    placed.insert(node.id, bounds(to_root, local));
    for child in &node.children {
        place(nodes, *child, to_root, placed);
    }
}

fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The app's own geometry of its semantics nodes and the shape of its
/// accessibility tree.
#[derive(Debug, Clone, PartialEq)]
pub struct SemanticsGeometry {
    traversal: Vec<DumpNode>,
    /// Every node's rectangle in the root node's coordinates.
    placed: HashMap<u32, Rect>,
    root: Rect,
}

impl SemanticsGeometry {
    /// Reads `debugDumpSemanticsTreeInTraversalOrder` and
    /// `debugDumpSemanticsTreeInInverseHitTestOrder`; `None` unless both show
    /// the same nodes, each once.
    pub fn parse(traversal: &str, hit_test: &str) -> Option<Self> {
        let mut traversal = parse_dump(traversal)?;
        let hit_test = parse_dump(hit_test)?;
        let ids = |nodes: &[DumpNode]| {
            let mut ids: Vec<u32> = nodes.iter().map(|node| node.id).collect();
            ids.sort_unstable();
            ids.dedup();
            (ids.len() == nodes.len()).then_some(ids)
        };
        if ids(&traversal)? != ids(&hit_test)? {
            return None;
        }
        fold_merged(&mut traversal);
        let mut placed = HashMap::new();
        place(&hit_test, 0, IDENTITY, &mut placed);
        let root = placed[&hit_test[0].id];
        (root.w > 0.0 && root.h > 0.0).then_some(Self {
            traversal,
            placed,
            root,
        })
    }

    /// The rectangle, in the points of a Flutter view of size `view`, of the
    /// node at `path`. `None` unless every node on the way has as many
    /// children as the accessibility tree shows, the element has
    /// `element_children`, and the node shows one of the element's `texts`
    /// (or neither shows any).
    pub fn locate(
        &self,
        path: &[AxStep],
        element_children: usize,
        texts: &[&str],
        view: (f64, f64),
    ) -> Option<Rect> {
        let mut siblings = vec![0];
        let mut found = None;
        for step in path {
            if step.children != siblings.len() {
                return None;
            }
            let index = *siblings.get(step.index)?;
            found = Some(index);
            siblings.clone_from(&self.traversal[index].children);
        }
        let node = &self.traversal[found?];
        if node.children.len() != element_children {
            return None;
        }
        let shown = |texts: &mut dyn Iterator<Item = &str>| {
            texts
                .map(normalized)
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
        };
        let element = shown(&mut texts.iter().copied());
        let own = shown(&mut node.texts.iter().map(String::as_str));
        if (!element.is_empty() || !own.is_empty()) && !element.iter().any(|t| own.contains(t)) {
            return None;
        }
        let rect = self.placed.get(&node.id)?;
        let (scale_x, scale_y) = (view.0 / self.root.w, view.1 / self.root.h);
        Some(Rect {
            x: (rect.x - self.root.x) * scale_x,
            y: (rect.y - self.root.y) * scale_y,
            w: rect.w * scale_x,
            h: rect.h * scale_y,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRAVERSAL: &str = "SemanticsNode#0
 │ Rect.fromLTRB(0.0, 0.0, 800.0, 600.0)
 │
 └─SemanticsNode#1
   │ Rect.fromLTRB(0.0, 0.0, 800.0, 600.0)
   │ textDirection: ltr
   │
   └─SemanticsNode#2
     │ Rect.fromLTRB(0.0, 0.0, 800.0, 600.0)
     │ sortKey: OrdinalSortKey#a39a7(order: 0.0)
     │
     └─SemanticsNode#3
       │ Rect.fromLTRB(0.0, 0.0, 800.0, 600.0)
       │ flags: scopesRoute
       │
       ├─SemanticsNode#4
       │   Rect.fromLTRB(40.0, 300.0, 160.0, 332.0)
       │   actions: focus, tap
       │   flags: isButton, hasEnabledState, isEnabled, isFocusable
       │   label: \"Target 0\"
       │   textDirection: ltr
       │
       └─SemanticsNode#5
         │ Rect.fromLTRB(500.0, 540.0, 640.0, 568.0)
         │ traversalParentIdentifier: _OverlayPortalState#1c37d
         │
         ├─SemanticsNode#7
         │ │ Rect.fromLTRB(0.0, 0.0, 800.0, 600.0)
         │ │ traversalChildIdentifier: _OverlayPortalState#1c37d
         │ │
         │ ├─SemanticsNode#8
         │ │   Rect.fromLTRB(340.0, 380.0, 640.0, 420.0)
         │ │   actions: focus, tap
         │ │   flags: isButton, hasEnabledState, isEnabled, isFocusable
         │ │   label: \"PopItemA\"
         │ │   textDirection: ltr
         │ │
         │ └─SemanticsNode#9
         │     Rect.fromLTRB(340.0, 420.0, 640.0, 460.0)
         │     actions: focus, tap
         │     flags: isButton, hasEnabledState, isEnabled, isFocusable
         │     label: \"PopItemB\"
         │     textDirection: ltr
         │
         └─SemanticsNode#6
             Rect.fromLTRB(0.0, 0.0, 140.0, 28.0)
             actions: focus, tap
             flags: isButton, hasEnabledState, isEnabled, isFocusable
             label: \"Chip\"
             textDirection: ltr
";

    const HIT_TEST: &str = "SemanticsNode#0
 │ Rect.fromLTRB(0.0, 0.0, 800.0, 600.0)
 │
 └─SemanticsNode#1
   │ Rect.fromLTRB(0.0, 0.0, 800.0, 600.0)
   │ textDirection: ltr
   │
   ├─SemanticsNode#2
   │ │ Rect.fromLTRB(0.0, 0.0, 800.0, 600.0)
   │ │ sortKey: OrdinalSortKey#a39a7(order: 0.0)
   │ │
   │ └─SemanticsNode#3
   │   │ Rect.fromLTRB(0.0, 0.0, 800.0, 600.0)
   │   │ flags: scopesRoute
   │   │
   │   ├─SemanticsNode#4
   │   │   Rect.fromLTRB(40.0, 300.0, 160.0, 332.0)
   │   │   actions: focus, tap
   │   │   flags: isButton, hasEnabledState, isEnabled, isFocusable
   │   │   label: \"Target 0\"
   │   │   textDirection: ltr
   │   │
   │   └─SemanticsNode#5
   │     │ Rect.fromLTRB(500.0, 540.0, 640.0, 568.0)
   │     │ traversalParentIdentifier: _OverlayPortalState#1c37d
   │     │
   │     └─SemanticsNode#6
   │         Rect.fromLTRB(0.0, 0.0, 140.0, 28.0)
   │         actions: focus, tap
   │         flags: isButton, hasEnabledState, isEnabled, isFocusable
   │         label: \"Chip\"
   │         textDirection: ltr
   │
   └─SemanticsNode#7
     │ Rect.fromLTRB(0.0, 0.0, 800.0, 600.0)
     │ traversalChildIdentifier: _OverlayPortalState#1c37d
     │
     ├─SemanticsNode#8
     │   Rect.fromLTRB(340.0, 380.0, 640.0, 420.0)
     │   actions: focus, tap
     │   flags: isButton, hasEnabledState, isEnabled, isFocusable
     │   label: \"PopItemA\"
     │   textDirection: ltr
     │
     └─SemanticsNode#9
         Rect.fromLTRB(340.0, 420.0, 640.0, 460.0)
         actions: focus, tap
         flags: isButton, hasEnabledState, isEnabled, isFocusable
         label: \"PopItemB\"
         textDirection: ltr
";

    fn step(index: usize, children: usize) -> AxStep {
        AxStep { index, children }
    }

    /// The accessibility path to `PopItemA`: the view's group holds the root,
    /// then nodes 1, 2, 3, 5 and 7.
    fn path_to_pop_item_a() -> Vec<AxStep> {
        vec![
            step(0, 1),
            step(0, 1),
            step(0, 1),
            step(0, 1),
            step(1, 2),
            step(0, 2),
            step(0, 2),
        ]
    }

    /// Harm if it fails: the drawn ring of an accessibility press on a popover
    /// item lands on the one-point-high frame AppKit reports on the anchor's
    /// edge (measured: 340,540 300x1) instead of on the item.
    #[test]
    fn an_overlay_child_is_placed_by_its_geometric_parent_not_its_traversal_parent() {
        let geometry = SemanticsGeometry::parse(TRAVERSAL, HIT_TEST).unwrap();
        let rect = geometry
            .locate(&path_to_pop_item_a(), 0, &["PopItemA"], (800.0, 600.0))
            .unwrap();
        assert_eq!(
            rect,
            Rect {
                x: 340.0,
                y: 380.0,
                w: 300.0,
                h: 40.0
            }
        );
    }

    /// Harm if it fails: a node inside a translated parent is drawn at the
    /// parent's origin instead of its own place.
    #[test]
    fn a_child_rectangle_is_offset_by_its_parent_translation() {
        let geometry = SemanticsGeometry::parse(TRAVERSAL, HIT_TEST).unwrap();
        let path = [
            step(0, 1),
            step(0, 1),
            step(0, 1),
            step(0, 1),
            step(1, 2),
            step(1, 2),
        ];
        assert_eq!(
            geometry.locate(&path, 0, &["Chip"], (800.0, 600.0)),
            Some(Rect {
                x: 500.0,
                y: 540.0,
                w: 140.0,
                h: 28.0
            })
        );
    }

    /// Harm if it fails: on a Retina display the root is in physical pixels
    /// and the ring lands at twice the distance from the view's origin.
    #[test]
    fn a_physical_pixel_root_maps_to_view_points() {
        let traversal = "SemanticsNode#0
 │ Rect.fromLTRB(0.0, 0.0, 1604.0, 1200.0)
 │
 └─SemanticsNode#1
   │ Rect.fromLTRB(0.0, 0.0, 802.0, 600.0) scaled by 2.0x
   │
   └─SemanticsNode#4
       Rect.fromLTRB(40.0, 300.0, 160.0, 332.0)
       label: \"Target 0\"
";
        let geometry = SemanticsGeometry::parse(traversal, traversal).unwrap();
        let path = [step(0, 1), step(0, 1), step(0, 1)];
        assert_eq!(
            geometry.locate(&path, 0, &["Target 0"], (802.0, 600.0)),
            Some(Rect {
                x: 40.0,
                y: 300.0,
                w: 120.0,
                h: 32.0
            })
        );
    }

    /// Harm if it fails: a rotated or skewed subtree is placed as if it were
    /// only translated.
    #[test]
    fn a_general_transform_maps_every_corner() {
        let dump = "SemanticsNode#0
 │ Rect.fromLTRB(0.0, 0.0, 800.0, 600.0)
 │
 └─SemanticsNode#1
   │ Rect.fromLTRB(0.0, 0.0, 100.0, 50.0) with transform [0.0,-1.0,0.0,300.0; 1.0,0.0,0.0,200.0; 0.0,0.0,1.0,0.0; 0.0,0.0,0.0,1.0]
   │
   └─SemanticsNode#2
       Rect.fromLTRB(10.0, 10.0, 30.0, 20.0)
       label: \"Turned\"
";
        let geometry = SemanticsGeometry::parse(dump, dump).unwrap();
        let path = [step(0, 1), step(0, 1), step(0, 1)];
        assert_eq!(
            geometry.locate(&path, 0, &["Turned"], (800.0, 600.0)),
            Some(Rect {
                x: 280.0,
                y: 210.0,
                w: 10.0,
                h: 20.0
            })
        );
    }

    /// Harm if it fails: an engine that hides or flattens a node shifts the
    /// accessibility tree against the dump, and the ring lands on a
    /// neighbouring node.
    #[test]
    fn a_path_whose_shape_differs_from_the_dump_is_not_located() {
        let geometry = SemanticsGeometry::parse(TRAVERSAL, HIT_TEST).unwrap();
        let mut path = path_to_pop_item_a();
        path[4] = step(1, 3);
        assert_eq!(
            geometry.locate(&path, 0, &["PopItemA"], (800.0, 600.0)),
            None
        );
        assert_eq!(
            geometry.locate(&path_to_pop_item_a(), 1, &["PopItemA"], (800.0, 600.0)),
            None
        );
        let mut beyond = path_to_pop_item_a();
        beyond[6] = step(2, 2);
        assert_eq!(
            geometry.locate(&beyond, 0, &["PopItemA"], (800.0, 600.0)),
            None
        );
    }

    /// Harm if it fails: a node at the same place in a tree that changed
    /// between the snapshot and the dump is taken for the element.
    #[test]
    fn a_node_whose_texts_differ_from_the_element_is_not_located() {
        let geometry = SemanticsGeometry::parse(TRAVERSAL, HIT_TEST).unwrap();
        assert_eq!(
            geometry.locate(&path_to_pop_item_a(), 0, &["PopItemB"], (800.0, 600.0)),
            None
        );
        assert_eq!(
            geometry.locate(&path_to_pop_item_a(), 0, &[], (800.0, 600.0)),
            None
        );
    }

    /// Harm if it fails: a label the dump breaks over lines never matches,
    /// so the ring of a multi-line button keeps the engine's frame.
    #[test]
    fn a_label_broken_over_lines_matches_the_element() {
        let dump = "SemanticsNode#0
 │ Rect.fromLTRB(0.0, 0.0, 800.0, 600.0)
 │
 └─SemanticsNode#1
     Rect.fromLTRB(10.0, 20.0, 110.0, 44.0)
     label: \"Codex
     Codex\"
";
        let geometry = SemanticsGeometry::parse(dump, dump).unwrap();
        assert!(
            geometry
                .locate(
                    &[step(0, 1), step(0, 1)],
                    0,
                    &["Codex\nCodex"],
                    (800.0, 600.0)
                )
                .is_some()
        );
    }

    /// Harm if it fails: dumps taken across a tree change are combined, and a
    /// node is placed by a parent it no longer has.
    #[test]
    fn dumps_that_do_not_hold_the_same_nodes_are_rejected() {
        let changed = HIT_TEST.replace("SemanticsNode#9", "SemanticsNode#10");
        assert_eq!(SemanticsGeometry::parse(TRAVERSAL, &changed), None);
        assert_eq!(
            SemanticsGeometry::parse("Semantics not generated.", HIT_TEST),
            None
        );
    }

    const OVERLAY_TRAVERSAL: &str = include_str!("testdata/flutter_overlay_traversal.txt");
    const OVERLAY_HIT_TEST: &str = include_str!("testdata/flutter_overlay_hit_test.txt");

    /// The accessibility path from the view's group to the overlay root
    /// (node 8) of the measured app, then one more step.
    fn into_measured_overlay(last: AxStep) -> Vec<AxStep> {
        vec![
            step(0, 1),
            step(0, 1),
            step(0, 1),
            step(0, 1),
            step(2, 3),
            step(0, 2),
            last,
        ]
    }

    fn measured() -> SemanticsGeometry {
        SemanticsGeometry::parse(OVERLAY_TRAVERSAL, OVERLAY_HIT_TEST).unwrap()
    }

    /// Harm if it fails: a label with a line break, which Flutter prints as a
    /// quoted block below a bare `label:`, never matches, and the ring of a
    /// `MergeSemantics` popover item stays on the anchor's edge (measured:
    /// 286.5 pt off).
    #[test]
    fn a_label_printed_below_its_name_is_read_from_the_quoted_block() {
        assert_eq!(
            measured().locate(
                &into_measured_overlay(step(1, 5)),
                0,
                &["MergedTitle\nMergedSub"],
                (800.0, 600.0)
            ),
            Some(Rect {
                x: 340.0,
                y: 212.0,
                w: 300.0,
                h: 44.0
            })
        );
    }

    /// Harm if it fails: AppKit shows a merge boundary without the children
    /// merged up into it and with their labels joined, so the dump never lines
    /// up and the ring stays on the anchor's edge (measured: 240.5 pt off).
    #[test]
    fn children_merged_up_fold_into_their_merge_boundary() {
        assert_eq!(
            measured().locate(
                &into_measured_overlay(step(2, 5)),
                0,
                &["OuterTab\nInnerTab\nInnerTab"],
                (800.0, 600.0)
            ),
            Some(Rect {
                x: 340.0,
                y: 260.0,
                w: 300.0,
                h: 40.0
            })
        );
    }

    /// Harm if it fails: rows of a scrolled list inside the overlay, hidden
    /// rows included, are placed by the wrong parent.
    #[test]
    fn a_scrolled_row_in_the_measured_overlay_is_placed_through_its_viewport() {
        let mut path = into_measured_overlay(step(4, 5));
        path.extend([step(0, 1), step(2, 6), step(0, 1)]);
        assert_eq!(
            measured().locate(&path, 0, &["ScrollRow2"], (800.0, 600.0)),
            Some(Rect {
                x: 340.0,
                y: 368.0,
                w: 300.0,
                h: 40.0
            })
        );
    }
}
