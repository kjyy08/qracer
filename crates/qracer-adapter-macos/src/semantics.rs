//! Whether the macOS accessibility tree shows what a Flutter app itself holds
//! in its semantics, dumped by its Dart VM service.
//!
//! The two diverge in the engine. A text field hands its value to AppKit only
//! while it has the accessibility focus (`FlutterTextField startEditing` and
//! `updateString`), so a field recreated since, for example after another
//! session switched the app's accessibility off, reads as empty. An update the
//! engine rejects leaves the whole tree at an earlier screen. A newly drawn
//! frame shows neither.
//!
//! The dump is text for people, so it only confirms: a value counts when it
//! equals the app's to the character, and nothing is restored from it.
use crate::tree;
use qracer_core::adapter::Node;
use qracer_core::privacy::PROTECTED_STATE;
use serde_json::{Value, json};

/// AppKit insets a text field against the rectangle the framework reports.
const FIELD_SIZE_TOLERANCE: f64 = 4.0;
const EXAMPLES: usize = 3;

#[derive(Debug, Clone, Default, PartialEq)]
struct Field {
    size: (f64, f64),
    /// `None` when the dump does not show the value in one whole line.
    value: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Semantics {
    /// The labels that the dump shows in one whole line.
    labels: Vec<String>,
    fields: Vec<Field>,
    /// The whole dump without its lines and line breaks.
    text: String,
}

/// How the accessibility tree differs from the app's semantics.
#[derive(Debug, Default, PartialEq)]
pub struct Comparison {
    missing: Vec<String>,
    unexpected: Vec<String>,
    /// Text fields whose value was left out or that the tree lacks.
    pub values_unverified: u32,
}

impl Comparison {
    pub fn tree_differs(&self) -> bool {
        !self.missing.is_empty() || !self.unexpected.is_empty()
    }

    pub fn evidence(&self) -> Value {
        let examples = |texts: &[String]| texts.iter().take(EXAMPLES).cloned().collect::<Vec<_>>();
        json!({
            "missing": self.missing.len(),
            "missing_examples": examples(&self.missing),
            "unexpected": self.unexpected.len(),
            "unexpected_examples": examples(&self.unexpected),
        })
    }
}

fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn quoted(line: &str) -> Option<&str> {
    line.split_once(": \"")?.1.strip_suffix('"')
}

fn rect_size(line: &str) -> Option<(f64, f64)> {
    let numbers = line.split_once("LTRB(")?.1.split_once(')')?.0;
    let sides: Vec<f64> = numbers
        .split(", ")
        .filter_map(|side| side.parse().ok())
        .collect();
    let [left, top, right, bottom] = sides[..] else {
        return None;
    };
    Some((right - left, bottom - top))
}

impl Semantics {
    /// Reads `ext.flutter.debugDumpSemanticsTreeInTraversalOrder`; `None`
    /// when the app has no semantics to show.
    pub fn parse(dump: &str) -> Option<Self> {
        let is_drawn = |c: char| c.is_whitespace() || ('\u{2500}'..='\u{257f}').contains(&c);
        let lines: Vec<&str> = dump
            .lines()
            .map(|line| line.trim_start_matches(is_drawn).trim_end())
            .collect();
        let starts: Vec<usize> = (0..lines.len())
            .filter(|at| lines[*at].starts_with("SemanticsNode#"))
            .collect();
        let mut semantics = Self {
            text: normalized(&lines.join(" ")),
            ..Self::default()
        };
        for (nth, start) in starts.iter().enumerate() {
            let end = starts.get(nth + 1).copied().unwrap_or(lines.len());
            semantics.read_node(&lines[*start..end]);
        }
        (!starts.is_empty()).then_some(semantics)
    }

    fn read_node(&mut self, lines: &[&str]) {
        let property = |name: &str| lines.iter().find(|line| line.starts_with(name));
        let has_flag = |flag: &str| {
            lines
                .iter()
                .any(|line| !line.contains('"') && line.contains(flag))
        };
        if lines.contains(&"HIDDEN") || lines.contains(&"invisible") {
            return;
        }
        // The engine shows a button or a read-only field in another role.
        if has_flag("isTextField") && !has_flag("isReadOnly") && !has_flag("isButton") {
            let length: Option<usize> = property("currentValueLength: ")
                .and_then(|line| line.rsplit(' ').next()?.parse().ok());
            let value = property("value: ").map_or(Some(""), |line| quoted(line));
            self.fields.push(Field {
                size: property("Rect.")
                    .and_then(|line| rect_size(line))
                    .unwrap_or_default(),
                value: value
                    .filter(|value| length.is_none_or(|length| length == value.chars().count()))
                    .map(str::to_owned),
            });
        } else {
            let label = property("label: ").and_then(|line| quoted(line));
            self.labels.extend(label.map(str::to_owned));
        }
    }
}

/// Compares `root` with the app's semantics from just before and just after
/// it was read, so that a change in between counts for neither side, and
/// takes the value from every text field that does not show the app's. A field
/// that the tree lacks altogether is counted on the group around the content.
/// `complete`: no node of the window was left out of `root`.
pub fn compare(
    root: &mut Node,
    before: &Semantics,
    after: &Semantics,
    complete: bool,
) -> Comparison {
    let mut comparison = Comparison::default();
    let mut boxes = 0;
    let mut shown: Vec<String> = Vec::new();
    let mut title = None;
    tree::in_flutter_content(root, &mut |node| {
        if node.role == "textbox" {
            boxes += 1;
            return;
        }
        // The group around the content is named after the window.
        if title.is_none() {
            title = Some(node.name.clone().unwrap_or_default());
            return;
        }
        let texts = [&node.name, &node.value];
        let used = if node.role == "text" { 2 } else { 1 };
        for text in texts.into_iter().take(used).flatten() {
            shown.extend(text.lines().map(normalized));
        }
    });
    if title.is_none() {
        return comparison;
    }
    // Native views inside the app show texts the framework does not know.
    if !after.text.contains("platformViewId: ") {
        shown.iter().for_each(|text| {
            if !before.text.contains(text) && !after.text.contains(text) {
                comparison.unexpected.push(text.clone());
            }
        });
    }
    if complete {
        let lasting = after.labels.iter().filter(|l| before.labels.contains(l));
        for label in lasting.map(|label| normalized(label)) {
            if !label.is_empty() && !shown.contains(&label) {
                comparison.missing.push(label);
            }
        }
    }
    let lasting_fields = before.fields.len().min(after.fields.len());
    let mut missing_fields = lasting_fields.saturating_sub(boxes);
    comparison.values_unverified += missing_fields as u32;
    let mut nth = 0;
    tree::in_flutter_content(root, &mut |node| {
        if missing_fields > 0 {
            let platform = node.platform.get_or_insert_with(|| json!({}));
            platform["text_fields_missing"] = json!(std::mem::take(&mut missing_fields));
        }
        if node.role != "textbox" {
            return;
        }
        let confirmed = [before, after].into_iter().any(|semantics| {
            semantics.fields.len() == boxes
                && semantics.fields[nth].value.as_deref()
                    == Some(node.value.as_deref().unwrap_or(""))
                && has_size(node, semantics.fields[nth].size)
        });
        nth += 1;
        if !confirmed {
            comparison.values_unverified += u32::from(withhold_value(node));
        }
    });
    comparison
}

/// Without the app's semantics, only the text field that has the
/// accessibility focus is known to hand its value over: takes the value from
/// the others.
pub fn withhold_unfocused_values(root: &mut Node) -> Comparison {
    let mut comparison = Comparison::default();
    tree::in_flutter_content(root, &mut |node| {
        if node.role == "textbox" && !has_state(node, "focused") {
            comparison.values_unverified += u32::from(withhold_value(node));
        }
    });
    comparison
}

fn withhold_value(node: &mut Node) -> bool {
    if has_state(node, PROTECTED_STATE) {
        return false;
    }
    let ax_value = node.value.take();
    let platform = node.platform.get_or_insert_with(|| json!({}));
    platform["ax_value"] = json!(ax_value);
    platform["value_reliable"] = json!(false);
    true
}

fn has_state(node: &Node, name: &str) -> bool {
    node.states.iter().any(|state| state == name)
}

fn has_size(node: &Node, (width, height): (f64, f64)) -> bool {
    node.bounds.is_some_and(|bounds| {
        (bounds.w - width).abs() <= FIELD_SIZE_TOLERANCE
            && (bounds.h - height).abs() <= FIELD_SIZE_TOLERANCE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMP: &str = r#"SemanticsNode#0
 │ Rect.fromLTRB(0.0, 0.0, 2560.0, 1600.0)
 │
 └─SemanticsNode#1
   │ Rect.fromLTRB(0.0, 0.0, 1280.0, 800.0) scaled by 2.0x
   │
   ├─SemanticsNode#35
   │ │ merge boundary ⛔️
   │ │ Rect.fromLTRB(84.0, 6.5, 168.6, 38.5)
   │ │ label: "탭 2개 중 1번째"
   │ │ tooltip: "에이전트로 이동"
   │ │
   │ └─SemanticsNode#36
   │     merged up ⬆️
   │     Rect.fromLTRB(0.0, 0.0, 84.6, 32.0)
   │     label: "작업별"
   │
   ├─SemanticsNode#37
   │   Rect.fromLTRB(0.0, 0.0, 700.0, 40.0)
   │   label: "할 일을 적어 주세요. 작업 이름은 AI가 붙여 드립니다. 그리고 나서
   │     목록에서 고릅니다."
   │
   ├─SemanticsNode#38
   │   Rect.fromLTRB(0.0, 0.0, 0.0, 0.0)
   │   HIDDEN
   │   label: "안 보임"
   │
   └─SemanticsNode#100
       Rect.fromLTRB(4.0, 4.0, 748.0, 50.0)
       flags: hasEnabledState, isEnabled, isMultiline,
         isTextField, isFocusable
       label: "메시지를 입력하세요"
       value: "그는 "안녕" 하고 말했다"
       textDirection: ltr
       currentValueLength: 14
"#;
    const VALUE: &str = "그는 \"안녕\" 하고 말했다";

    fn node(role: &str, name: Option<&str>, value: Option<&str>, size: (f64, f64)) -> Node {
        Node {
            role: role.into(),
            name: name.map(str::to_owned),
            value: value.map(str::to_owned),
            bounds: Some(qracer_core::adapter::Bounds {
                x: 0.0,
                y: 0.0,
                w: size.0,
                h: size.1,
            }),
            ..Node::default()
        }
    }

    fn window(tab: &str, field: &str) -> Node {
        let full = (1280.0, 800.0);
        let advice =
            "할 일을 적어 주세요. 작업 이름은 AI가 붙여 드립니다. 그리고 나서 목록에서 고릅니다.";
        let mut content = node("group", Some("Demo"), None, full);
        content.children = vec![
            node("text", None, Some(tab), (84.0, 32.0)),
            node("text", None, Some(advice), (700.0, 40.0)),
            node("textbox", None, Some(field), (742.0, 48.0)),
        ];
        let mut window = node("window", Some("Demo"), None, full);
        window.children = vec![content];
        window
    }

    const TAB: &str = "탭 2개 중 1번째\n작업별";

    #[test]
    fn a_tree_that_shows_the_same_differs_in_nothing_and_keeps_its_values() {
        assert_eq!(
            Semantics::parse("Semantics not generated for _View#1."),
            None
        );
        let semantics = Semantics::parse(DUMP).unwrap();
        let mut root = window(TAB, VALUE);
        let same = compare(&mut root, &semantics, &semantics, true);
        assert_eq!(same, Comparison::default());
        assert_eq!(root, window(TAB, VALUE));
    }

    /// Harm if it fails: a value that was not compared to the character
    /// passes as what the app holds.
    #[test]
    fn only_a_value_equal_to_the_same_fields_counts() {
        let semantics = Semantics::parse(DUMP).unwrap();
        let mut two = semantics.clone();
        two.fields.push(two.fields[0].clone());
        let mut other_size = semantics.clone();
        other_size.fields[0].size = (100.0, 46.0);
        let broken_line = Semantics::parse(&DUMP.replace("하고 말", "하고\n         말")).unwrap();
        let other_length = Semantics::parse(&DUMP.replace("Length: 14", "Length: 15")).unwrap();
        for (semantics, value, unverified) in [
            (semantics, "", 1),
            (two, VALUE, 2),
            (other_size, VALUE, 1),
            (broken_line, VALUE, 1),
            (other_length, VALUE, 1),
        ] {
            let mut root = window(TAB, value);
            let comparison = compare(&mut root, &semantics, &semantics, true);
            assert_eq!(comparison.values_unverified, unverified, "{semantics:?}");
            assert!(!comparison.tree_differs(), "{comparison:?}");
            let field = &root.children[0].children[2];
            assert_eq!(field.value, None);
            assert_eq!(
                field.platform,
                Some(json!({"value_reliable": false, "ax_value": value}))
            );
        }
    }

    /// Harm if it fails: an earlier screen passes as the current one, or a
    /// clock that ticks while the tree is read makes every look uncertain.
    #[test]
    fn only_a_lasting_difference_counts() {
        let before = Semantics::parse(DUMP).unwrap();
        let after = Semantics::parse(&DUMP.replace("1번째", "2번째")).unwrap();
        for (tab, differs) in [
            (TAB, false),
            ("탭 2개 중 2번째\n작업별", false),
            ("탭 2개 중 3번째\n작업별", true),
            ("탭 2개 중 1번째", true),
        ] {
            let compared = compare(&mut window(tab, VALUE), &before, &after, true);
            assert_eq!(compared.tree_differs(), differs, "{tab}: {compared:?}");
        }
    }

    /// Harm if it fails: a field the tree lacks passes as gone, or a field
    /// that came or went during the read, or that macOS shows as a button,
    /// makes the observation unverified for good.
    #[test]
    fn only_a_lasting_text_field_counts_as_missing_from_the_tree() {
        let with_field = Semantics::parse(DUMP).unwrap();
        let without = Semantics::parse(&DUMP.replace("isTextField, ", "")).unwrap();
        let button = Semantics::parse(&DUMP.replace("isTextField, ", "isTextField, isButton, "));
        let button = button.unwrap();
        for (before, after, missing) in [
            (&with_field, &with_field, 1),
            (&with_field, &without, 0),
            (&without, &with_field, 0),
            (&button, &button, 0),
        ] {
            let mut root = window(TAB, VALUE);
            root.children[0].children.pop();
            let compared = compare(&mut root, before, after, false);
            assert_eq!(compared.values_unverified, missing);
            let marked = root.children[0].platform.as_ref();
            assert_eq!(
                marked.map(|platform| platform["text_fields_missing"].clone()),
                (missing > 0).then(|| json!(missing))
            );
        }
    }
}
