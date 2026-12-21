use super::*;

impl Session {
    pub(super) fn collect_diagnostics(&mut self) -> Option<Value> {
        let diagnostics = self.adapter.take_diagnostics();
        self.pending_diagnostics.get_or_insert_with(Vec::new);
        if let Some(diagnostics) = &diagnostics {
            self.attach_diagnostics(diagnostics);
            self.pending_diagnostics
                .as_mut()
                .unwrap()
                .push(diagnostics.clone());
        }
        diagnostics
    }

    pub(super) fn recorded_diagnostics(&mut self) -> Option<Value> {
        if self.pending_diagnostics.is_none() {
            let _ = self.collect_diagnostics();
        }
        let mut values = self
            .pending_diagnostics
            .take()
            .unwrap_or_default()
            .into_iter();
        let mut merged = values.next()?;
        for diagnostics in values {
            match (&mut merged, diagnostics) {
                (Value::Object(target), Value::Object(source)) => {
                    for (key, value) in source {
                        match target.get_mut(&key) {
                            Some(Value::Array(existing)) => match value {
                                Value::Array(mut more) => existing.append(&mut more),
                                other => existing.push(other),
                            },
                            Some(existing) if *existing != value => {
                                *existing = json!([existing.clone(), value]);
                            }
                            Some(_) => {}
                            None => {
                                target.insert(key, value);
                            }
                        }
                    }
                }
                (target, source) => {
                    *target = json!([target.clone(), source]);
                }
            }
        }
        Some(merged)
    }

    pub(super) fn attach_diagnostics(&mut self, diagnostics: &Value) {
        if diagnostics["notes"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|note| note.get("user_intervention").is_some())
        {
            self.person_used_app();
        }
        for warning in self
            .adapter
            .diagnose(diagnostics, &self.context.id)
            .into_iter()
            .filter_map(|d| d.warning())
        {
            if !self.warnings.iter().any(|w| w.code == warning.code) {
                self.warnings.push(warning);
            }
        }
    }
}
