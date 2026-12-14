//! Configurable Pi models and reasoning (thinking) levels.
//!
//! Pi has no model list the executor can rely on, so the models offered in the
//! UI come from the `models` field of the Pi configuration.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum_macros::{AsRefStr, EnumString};
use ts_rs::TS;

use crate::{
    executors::pi::Pi,
    model_selector::{ModelInfo, ModelSelectorConfig, ReasoningOption},
};

/// Identifier of the reasoning option that keeps Pi's own default thinking level.
pub const DEFAULT_REASONING_ID: &str = "default";

/// A model the user can pick for Pi, e.g. `{ "id": "amazon-bedrock/us.anthropic.claude-opus-5-5", "name": "Opus 5.5" }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct PiModel {
    #[schemars(
        title = "Model ID",
        description = "Value passed to `pi --model`, e.g. amazon-bedrock/us.anthropic.claude-opus-5-5"
    )]
    pub id: String,
    #[schemars(title = "Name", description = "Name shown in the model picker")]
    pub name: String,
}

/// Thinking level passed to `pi --thinking`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema, AsRefStr, EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum PiThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl PiThinkingLevel {
    const ALL: [Self; 7] = [
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Minimal => "Minimal",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::Xhigh => "Extra High",
            Self::Max => "Max",
        }
    }

    /// Translate a reasoning option id from the UI.
    ///
    /// `"default"` and unknown ids mean "no explicit level", so Pi keeps its own default.
    ///
    /// ```ignore
    /// assert_eq!(PiThinkingLevel::from_reasoning_id("xhigh"), Some(PiThinkingLevel::Xhigh));
    /// assert_eq!(PiThinkingLevel::from_reasoning_id("default"), None);
    /// ```
    pub fn from_reasoning_id(reasoning_id: &str) -> Option<Self> {
        reasoning_id.parse().ok()
    }
}

/// Reasoning options offered for every Pi model: "Default" (selected, passes no
/// `--thinking`) followed by every Pi thinking level.
pub fn reasoning_options() -> Vec<ReasoningOption> {
    let default_option = ReasoningOption {
        id: DEFAULT_REASONING_ID.to_string(),
        label: "Default".to_string(),
        is_default: true,
    };
    let level_options = PiThinkingLevel::ALL.map(|level| ReasoningOption {
        id: level.as_ref().to_string(),
        label: level.label().to_string(),
        is_default: false,
    });
    std::iter::once(default_option)
        .chain(level_options)
        .collect()
}

/// Model picker content: exactly the configured models, each with the Pi reasoning options.
/// Pi has no per-tool approvals, so no permission policies are offered.
pub fn model_selector_config(pi: &Pi) -> ModelSelectorConfig {
    ModelSelectorConfig {
        models: pi
            .models
            .iter()
            .map(|model| ModelInfo {
                id: model.id.clone(),
                name: model.name.clone(),
                provider_id: None,
                reasoning_options: reasoning_options(),
            })
            .collect(),
        default_model: pi.model.clone(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_options_start_with_selected_default_then_every_level() {
        let options = reasoning_options();
        let ids: Vec<&str> = options.iter().map(|option| option.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "default", "off", "minimal", "low", "medium", "high", "xhigh", "max"
            ]
        );
        let labels: Vec<&str> = options.iter().map(|option| option.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Default",
                "Off",
                "Minimal",
                "Low",
                "Medium",
                "High",
                "Extra High",
                "Max"
            ]
        );
        assert_eq!(options.iter().filter(|option| option.is_default).count(), 1);
        assert!(options[0].is_default);
    }

    #[test]
    fn reasoning_id_maps_to_pi_level() {
        assert_eq!(
            PiThinkingLevel::from_reasoning_id("off"),
            Some(PiThinkingLevel::Off)
        );
        assert_eq!(
            PiThinkingLevel::from_reasoning_id("xhigh"),
            Some(PiThinkingLevel::Xhigh)
        );
        assert_eq!(
            PiThinkingLevel::from_reasoning_id("max"),
            Some(PiThinkingLevel::Max)
        );
        assert_eq!(
            PiThinkingLevel::from_reasoning_id(DEFAULT_REASONING_ID),
            None
        );
        assert_eq!(PiThinkingLevel::from_reasoning_id("bogus"), None);
    }

    #[test]
    fn every_reasoning_option_except_default_round_trips_through_pi_flag_value() {
        for option in reasoning_options().into_iter().skip(1) {
            let level = PiThinkingLevel::from_reasoning_id(&option.id).expect("known level");
            assert_eq!(level.as_ref(), option.id);
        }
    }
}
