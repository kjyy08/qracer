use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningCode {
    ScreenRecordingIndicator,
    WindowLayers,
    TreeCollapsed,
    TreeShrunk,
    ObservationStale,
    TextValuesUnverified,
    RequiresUnchecked,
    UnknownFeature,
    UnknownScene,
    ProjectPrepareIgnored,
    JudgeDisagreement,
    SemanticFallback,
    PrivateWindow,
    ProfileTemplateDrifted,
    UnsupportedIsolation,
    InheritEnvUnavailable,
}

impl WarningCode {
    pub const ALL: [WarningCode; 16] = [
        WarningCode::ScreenRecordingIndicator,
        WarningCode::WindowLayers,
        WarningCode::TreeCollapsed,
        WarningCode::TreeShrunk,
        WarningCode::ObservationStale,
        WarningCode::TextValuesUnverified,
        WarningCode::RequiresUnchecked,
        WarningCode::UnknownFeature,
        WarningCode::UnknownScene,
        WarningCode::ProjectPrepareIgnored,
        WarningCode::JudgeDisagreement,
        WarningCode::SemanticFallback,
        WarningCode::PrivateWindow,
        WarningCode::ProfileTemplateDrifted,
        WarningCode::UnsupportedIsolation,
        WarningCode::InheritEnvUnavailable,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            WarningCode::ScreenRecordingIndicator => "screen_recording_indicator",
            WarningCode::WindowLayers => "window_layers",
            WarningCode::TreeCollapsed => "tree_collapsed",
            WarningCode::TreeShrunk => "tree_shrunk",
            WarningCode::ObservationStale => "observation_stale",
            WarningCode::TextValuesUnverified => "text_values_unverified",
            WarningCode::RequiresUnchecked => "requires_unchecked",
            WarningCode::UnknownFeature => "unknown_feature",
            WarningCode::UnknownScene => "unknown_scene",
            WarningCode::ProjectPrepareIgnored => "project_prepare_ignored",
            WarningCode::JudgeDisagreement => "judge_disagreement",
            WarningCode::SemanticFallback => "semantic_fallback",
            WarningCode::PrivateWindow => "private_window",
            WarningCode::ProfileTemplateDrifted => "profile_template_drifted",
            WarningCode::UnsupportedIsolation => "unsupported_isolation",
            WarningCode::InheritEnvUnavailable => "inherit_env_unavailable",
        }
    }
}

impl fmt::Display for WarningCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Warning {
    pub code: WarningCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Value>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub details: Value,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Warning {
    pub fn new(code: WarningCode, message: impl Into<String>) -> Self {
        Warning {
            code,
            reason: None,
            message: message.into(),
            hint: None,
            details: Value::Null,
            extra: Map::new(),
        }
    }

    pub fn with_reason(mut self, reason: impl Into<Value>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    pub fn with_field(mut self, key: &str, value: Value) -> Self {
        self.extra.insert(key.to_owned(), value);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_names_match_serde() {
        for code in WarningCode::ALL {
            assert_eq!(serde_json::to_value(code).unwrap(), code.as_str());
        }
    }

    #[test]
    fn extra_fields_sit_at_the_top() {
        let warning = Warning::new(WarningCode::TreeShrunk, "m")
            .with_reason("node_count_halved")
            .with_field("window_size_changed", Value::Bool(false));
        let value = serde_json::to_value(&warning).unwrap();
        assert_eq!(value["window_size_changed"], false);
        assert_eq!(value["reason"], "node_count_halved");
        assert!(value.get("details").is_none());
        let back: Warning = serde_json::from_value(value).unwrap();
        assert_eq!(back, warning);
    }
}
