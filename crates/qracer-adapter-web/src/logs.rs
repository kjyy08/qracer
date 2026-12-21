//! Console messages, uncaught page errors and browser log entries collected
//! between two steps, bounded in count and length.

use serde_json::{Value, json};

#[derive(Debug)]
pub struct LogBuffer {
    max_entries: usize,
    max_chars: usize,
    console: Vec<Value>,
    page_errors: Vec<Value>,
    dropped: u64,
    notes: Vec<Value>,
}

impl LogBuffer {
    pub fn new(max_entries: usize, max_chars: usize) -> Self {
        LogBuffer {
            max_entries,
            max_chars,
            console: Vec::new(),
            page_errors: Vec::new(),
            dropped: 0,
            notes: Vec::new(),
        }
    }

    fn cut(&self, text: &str) -> (String, bool) {
        match text.char_indices().nth(self.max_chars) {
            Some((end, _)) => (text[..end].to_owned(), true),
            None => (text.to_owned(), false),
        }
    }

    fn full(&self) -> bool {
        self.console.len() + self.page_errors.len() >= self.max_entries
    }

    fn entry(&self, kind: &str, level: &str, text: &str, url: Option<&str>) -> Value {
        let (text, truncated) = self.cut(text);
        let mut entry = json!({"source": kind, "level": level, "text": text});
        if truncated {
            entry["truncated"] = json!(true);
        }
        if let Some(url) = url.filter(|u| !u.is_empty()) {
            // A data: URL can be as long as the page wants; bound it too.
            let (url, url_truncated) = self.cut(url);
            entry["url"] = json!(url);
            if url_truncated {
                entry["truncated"] = json!(true);
            }
        }
        entry
    }

    /// `console.*` calls and browser log entries (network errors, interventions).
    pub fn push_console(&mut self, source: &str, level: &str, text: &str, url: Option<&str>) {
        if self.full() {
            self.dropped += 1;
            return;
        }
        let entry = self.entry(source, level, text, url);
        self.console.push(entry);
    }

    /// Uncaught exceptions and unhandled rejections.
    pub fn push_page_error(&mut self, text: &str, url: Option<&str>, line: Option<i64>) {
        if self.full() {
            self.dropped += 1;
            return;
        }
        let mut entry = self.entry("exception", "error", text, url);
        if let Some(line) = line {
            entry["line"] = json!(line);
        }
        self.page_errors.push(entry);
    }

    /// Adapter notes for the step record (for example frames left out of a snapshot).
    pub fn note(&mut self, note: Value) {
        self.notes.push(note);
    }

    /// Everything collected since the last call, or `None`.
    pub fn take(&mut self) -> Option<Value> {
        if self.console.is_empty()
            && self.page_errors.is_empty()
            && self.dropped == 0
            && self.notes.is_empty()
        {
            return None;
        }
        let mut value = json!({});
        if !self.console.is_empty() {
            value["console"] = Value::Array(std::mem::take(&mut self.console));
        }
        if !self.page_errors.is_empty() {
            value["page_errors"] = Value::Array(std::mem::take(&mut self.page_errors));
        }
        if self.dropped > 0 {
            value["dropped"] = json!(std::mem::take(&mut self.dropped));
        }
        if !self.notes.is_empty() {
            value["notes"] = Value::Array(std::mem::take(&mut self.notes));
        }
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_and_drained() {
        let mut logs = LogBuffer::new(2, 5);
        assert!(logs.take().is_none());
        logs.push_console("console", "log", "hello world", None);
        logs.push_page_error("boom", Some("http://x/app.js"), Some(3));
        logs.push_console("console", "warn", "third", None);
        let taken = logs.take().unwrap();
        assert_eq!(taken["console"][0]["text"], "hello");
        assert_eq!(taken["console"][0]["truncated"], true);
        assert_eq!(taken["page_errors"][0]["line"], 3);
        assert_eq!(taken["dropped"], 1);
        assert!(logs.take().is_none(), "drained");
        logs.note(json!({"frame": "F"}));
        assert_eq!(logs.take().unwrap()["notes"][0]["frame"], "F");
    }

    #[test]
    fn long_urls_are_cut_like_text() {
        let mut logs = LogBuffer::new(5, 10);
        let url = format!("data:text/html,{}", "x".repeat(100_000));
        logs.push_console("console", "log", "short", Some(&url));
        logs.push_page_error("boom", Some(&url), Some(3));
        let taken = logs.take().unwrap();
        for entry in [&taken["console"][0], &taken["page_errors"][0]] {
            assert_eq!(entry["url"], "data:text/", "{entry}");
            assert_eq!(entry["truncated"], true, "{entry}");
        }
    }

    #[test]
    fn cuts_on_character_boundaries() {
        let mut logs = LogBuffer::new(5, 2);
        logs.push_console("console", "log", "한글입니다", None);
        assert_eq!(logs.take().unwrap()["console"][0]["text"], "한글");
    }
}
