pub mod openai;

use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

use async_trait::async_trait;

pub use crate::errors::GenerationError;
use plana_config::model_category::GenerationModality;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerationRequest {
    pub modality: GenerationModality,
    pub prompt: String,
    /// Model pin. `None` = the router selects a model from `modality` +
    /// `requirements` (callers never name a model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// What the caller needs from the generation, stated without naming a
    /// model: matched by the router against candidate models.
    #[serde(default)]
    pub requirements: GenerationRequirements,
    pub params: serde_json::Value,
}

/// Caller-side requirements for a generation request: what must be true of
/// the chosen model / its output, with no model or provider named.
///
/// The gateway matches these against a candidate model's declared
/// generation parameters (format / resolution / streaming / input
/// modalities); an empty `GenerationRequirements` (the serde default)
/// accepts any model that serves the requested `modality`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GenerationRequirements {
    /// Required output format, e.g. `"png"`, `"mp4"`, `"mp3"`. `None` = any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Largest output resolution the caller accepts, e.g. `"1024x1024"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_resolution: Option<String>,
    /// Required duration in seconds for time-based output (video / audio).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    /// Whether the caller needs a streaming (partial) answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub streaming: bool,
    /// Input modalities the model must accept, e.g. `["image"]` for
    /// image-to-video. Empty = no required input modality.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_modalities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerationOutput {
    pub modality: GenerationModality,
    pub model: String,
    pub data: GenerationOutputData,
    pub usage: Option<GenerationUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GenerationOutputData {
    Image {
        url: Option<String>,
        base64: Option<String>,
        revised_prompt: Option<String>,
        width: Option<u32>,
        height: Option<u32>,
        format: String,
    },
    Audio {
        url: Option<String>,
        base64: Option<String>,
        duration_seconds: Option<f64>,
        format: String,
        sample_rate_hz: Option<u32>,
        voice: Option<String>,
    },
    Video {
        url: Option<String>,
        duration_seconds: Option<f64>,
        width: Option<u32>,
        height: Option<u32>,
        format: String,
    },
    Model3D {
        url: Option<String>,
        format: String,
        vertex_count: Option<u32>,
        face_count: Option<u32>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerationUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost: Option<f64>,
}

#[async_trait]
pub trait GenerationProvider: Send + Sync {
    fn provider_name(&self) -> &str;
    fn supported_modalities(&self) -> Vec<GenerationModality>;
    fn list_models(&self) -> Vec<String>;
    async fn generate(
        &self,
        request: GenerationRequest,
    ) -> Result<GenerationOutput, GenerationError>;
}

pub struct GenerationRegistry {
    providers: RwLock<HashMap<String, Arc<Box<dyn GenerationProvider>>>>,
}

impl GenerationRegistry {
    fn new() -> Self {
        Self {
            providers: RwLock::new(HashMap::new()),
        }
    }

    pub fn global() -> Arc<Self> {
        static INSTANCE: std::sync::OnceLock<Arc<GenerationRegistry>> = std::sync::OnceLock::new();
        INSTANCE.get_or_init(|| Arc::new(Self::new())).clone()
    }

    pub fn register(&self, provider: Box<dyn GenerationProvider>) {
        let name = provider.provider_name().to_string();
        let mut providers = self.providers.write().unwrap_or_else(|e| e.into_inner());
        providers.insert(name, Arc::new(provider));
    }

    pub fn get(&self, name: &str) -> Option<Arc<Box<dyn GenerationProvider>>> {
        let providers = self.providers.read().unwrap_or_else(|e| e.into_inner());
        providers.get(name).cloned()
    }

    pub fn list_providers(&self) -> Vec<String> {
        let providers = self.providers.read().unwrap_or_else(|e| e.into_inner());
        providers.keys().cloned().collect()
    }

    pub fn find_provider_for_model(&self, model: &str) -> Option<Arc<Box<dyn GenerationProvider>>> {
        let providers = self.providers.read().unwrap_or_else(|e| e.into_inner());
        providers
            .values()
            .find(|p| p.list_models().iter().any(|m| m == model))
            .cloned()
    }
}

pub fn register_all_generation_providers() {
    let registry = GenerationRegistry::global();
    registry.register(Box::new(openai::OpenAiGenerationProvider::new()));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pre-W7a payload (model pinned, no `requirements` key) still parses;
    /// the new optional field takes its default.
    #[test]
    fn generation_request_accepts_the_pinned_model_shape_without_requirements() {
        let req: GenerationRequest = serde_json::from_value(serde_json::json!({
            "modality": "image",
            "prompt": "a red fox in fresh snow",
            "model": "dall-e-3",
            "params": {},
        }))
        .expect("old shape parses");
        assert_eq!(req.model.as_deref(), Some("dall-e-3"));
        assert_eq!(req.requirements, GenerationRequirements::default());
        assert_eq!(req.params, serde_json::json!({}));
    }

    /// `model` is optional: the router fills it from modality + requirements.
    #[test]
    fn generation_request_allows_an_unpinned_model() {
        let req: GenerationRequest = serde_json::from_value(serde_json::json!({
            "modality": "audio",
            "prompt": "hello there",
            "params": {},
        }))
        .expect("model may be omitted");
        assert_eq!(req.model, None);
        assert_eq!(req.requirements, GenerationRequirements::default());
        // The crate-root re-exports are the public names (lib.rs).
        let _: &crate::GenerationRequest = &req;
        let _: crate::GenerationRequirements = req.requirements.clone();
    }

    /// Requirements round-trip and default every omitted field.
    #[test]
    fn generation_requirements_defaults_and_round_trip() {
        let req: GenerationRequest = serde_json::from_value(serde_json::json!({
            "modality": "video",
            "prompt": "waves at dusk",
            "requirements": {
                "format": "mp4",
                "duration_seconds": 4.0,
                "streaming": true,
                "input_modalities": ["image"],
            },
            "params": {},
        }))
        .expect("requirements parse");
        assert_eq!(
            req.requirements,
            GenerationRequirements {
                format: Some("mp4".to_string()),
                max_resolution: None,
                duration_seconds: Some(4.0),
                streaming: true,
                input_modalities: vec!["image".to_string()],
            }
        );
        // Serialize back: omitted fields stay absent (not null), and the
        // round-trip value equals the parsed one.
        let value = serde_json::to_value(&req).expect("serializes");
        assert!(value["requirements"].get("max_resolution").is_none());
        let back: GenerationRequest = serde_json::from_value(value).expect("round-trips");
        assert_eq!(back.requirements, req.requirements);
        assert_eq!(back.model, None);
    }

    /// Defaults serialize without noise: an unpinned request skips `model`
    /// and an empty requirement block is `{}`.
    #[test]
    fn defaults_serialize_without_noise() {
        let req = GenerationRequest {
            modality: GenerationModality::Image,
            prompt: "x".to_string(),
            model: None,
            requirements: GenerationRequirements::default(),
            params: serde_json::json!({}),
        };
        let value = serde_json::to_value(&req).expect("serializes");
        assert!(
            value.get("model").is_none(),
            "unpinned model is omitted: {value}"
        );
        assert_eq!(value["requirements"], serde_json::json!({}), "{value}");
    }

    /// A partial `requirements` object defaults every omitted field
    /// (the bool and vec fields carry `#[serde(default)]` too).
    #[test]
    fn partial_requirements_object_defaults_the_rest() {
        let req: GenerationRequest = serde_json::from_value(serde_json::json!({
            "modality": "image",
            "prompt": "x",
            "requirements": { "format": "png" },
            "params": {},
        }))
        .expect("partial requirements parse");
        assert_eq!(
            req.requirements,
            GenerationRequirements {
                format: Some("png".to_string()),
                ..GenerationRequirements::default()
            }
        );
    }

    /// An explicit `"model": null` is the same as omitting the pin.
    #[test]
    fn null_model_is_unpinned() {
        let req: GenerationRequest = serde_json::from_value(serde_json::json!({
            "modality": "image",
            "prompt": "x",
            "model": null,
            "params": {},
        }))
        .expect("null model parses");
        assert_eq!(req.model, None);
    }
}
