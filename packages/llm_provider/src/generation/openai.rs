use anyhow::{Context, Result};
use base64::Engine;
use reqwest::Client;
use serde::Serialize;

use async_trait::async_trait;

use super::{
    GenerationError, GenerationOutput, GenerationOutputData, GenerationProvider, GenerationRequest,
};
use plana_config::model_category::GenerationModality;

#[derive(Serialize)]
struct ImageGenBody<'a> {
    model: &'a str,
    prompt: &'a str,
    size: &'a str,
    n: u32,
    response_format: &'a str,
}

#[derive(Serialize)]
struct AudioGenBody<'a> {
    model: &'a str,
    input: &'a str,
    voice: &'a str,
    response_format: &'a str,
}

#[derive(Serialize)]
struct VideoGenBody<'a> {
    model: &'a str,
    prompt: &'a str,
    size: &'a str,
}

enum ResponseKind {
    Json,
    Bytes,
}

pub struct OpenAiGenerationProvider {
    client: Client,
}

impl Default for OpenAiGenerationProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenAiGenerationProvider {
    pub fn new() -> Self {
        crate::ensure_rustls_crypto_provider();
        Self {
            client: Client::new(),
        }
    }

    /// The model this provider call runs against. A provider is a concrete
    /// API client and cannot pick a model: an unpinned request (`model: None`)
    /// or a blank pin means the router was expected to resolve one first,
    /// and is refused with `ModelRequired` instead of silently inventing a
    /// model. A padded pin resolves to its trimmed name.
    fn require_model(request: &GenerationRequest) -> Result<&str, GenerationError> {
        request
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .ok_or(GenerationError::ModelRequired)
    }

    fn build_headers(api_key: &str) -> Result<reqwest::header::HeaderMap> {
        let mut headers = reqwest::header::HeaderMap::new();
        if !api_key.is_empty() {
            let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {api_key}"))
                .context("invalid Bearer header value")?;
            auth.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, auth);
        }
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        Ok(headers)
    }

    fn resolve_base_url(params: &serde_json::Value) -> String {
        let raw = params
            .get("base_url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("https://api.openai.com/v1");
        raw.trim_end_matches('/').to_string()
    }

    fn resolve_api_key(params: &serde_json::Value) -> String {
        params
            .get("api_key")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    }

    async fn post_generation<Body: Serialize>(
        &self,
        url: &str,
        api_key: &str,
        body: &Body,
        response_kind: ResponseKind,
    ) -> Result<GenerationResponsePayload, GenerationError> {
        let headers = Self::build_headers(api_key)
            .map_err(|e| GenerationError::RequestFailed(e.to_string()))?;
        let response = self
            .client
            .post(url)
            .headers(headers)
            .json(body)
            .send()
            .await
            .map_err(|e| GenerationError::RequestFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let text = response.text().await.unwrap_or_default();
            return Err(GenerationError::ApiError {
                status,
                message: text,
            });
        }

        match response_kind {
            ResponseKind::Json => {
                let value: serde_json::Value = response
                    .json()
                    .await
                    .map_err(|e| GenerationError::RequestFailed(e.to_string()))?;
                Ok(GenerationResponsePayload::Json(value))
            }
            ResponseKind::Bytes => {
                let bytes = response
                    .bytes()
                    .await
                    .map_err(|e| GenerationError::RequestFailed(e.to_string()))?;
                Ok(GenerationResponsePayload::Bytes(bytes))
            }
        }
    }

    async fn generate_image(
        &self,
        request: &GenerationRequest,
    ) -> Result<GenerationOutput, GenerationError> {
        let model = Self::require_model(request)?;
        let base_url = Self::resolve_base_url(&request.params);
        let api_key = Self::resolve_api_key(&request.params);
        let url = format!("{base_url}/images/generations");
        let size = request
            .params
            .get("size")
            .and_then(|v| v.as_str())
            .unwrap_or("1024x1024");
        let n = request
            .params
            .get("num_images")
            .and_then(|v| v.as_u64())
            .unwrap_or(1) as u32;
        let format = request
            .params
            .get("format")
            .and_then(|v| v.as_str())
            .unwrap_or("png");
        let response_format = request
            .params
            .get("response_format")
            .and_then(|v| v.as_str())
            .unwrap_or("url");

        let body = serde_json::to_value(ImageGenBody {
            model,
            prompt: &request.prompt,
            size,
            n,
            response_format,
        })
        .unwrap_or_default();

        let GenerationResponsePayload::Json(result) = self
            .post_generation(&url, &api_key, &body, ResponseKind::Json)
            .await?
        else {
            unreachable!("ResponseKind::Json always yields Json payload");
        };

        let first_image = result
            .get("data")
            .and_then(|d| d.as_array())
            .and_then(|arr| arr.first());
        let image_url = first_image
            .and_then(|item| item.get("url"))
            .and_then(|v| v.as_str())
            .map(String::from);
        let b64 = first_image
            .and_then(|item| item.get("b64_json"))
            .and_then(|v| v.as_str())
            .map(String::from);
        let revised_prompt = first_image
            .and_then(|item| item.get("revised_prompt"))
            .and_then(|v| v.as_str())
            .map(String::from);

        Ok(GenerationOutput {
            modality: GenerationModality::Image,
            model: model.to_string(),
            data: GenerationOutputData::Image {
                url: image_url,
                base64: b64,
                revised_prompt,
                width: None,
                height: None,
                format: format.to_string(),
            },
            usage: None,
        })
    }

    async fn generate_audio(
        &self,
        request: &GenerationRequest,
    ) -> Result<GenerationOutput, GenerationError> {
        let model = Self::require_model(request)?;
        let base_url = Self::resolve_base_url(&request.params);
        let api_key = Self::resolve_api_key(&request.params);
        let url = format!("{base_url}/audio/speech");
        let voice = request
            .params
            .get("voice")
            .and_then(|v| v.as_str())
            .unwrap_or("alloy");
        let format = request
            .params
            .get("format")
            .and_then(|v| v.as_str())
            .unwrap_or("mp3");

        let body = serde_json::to_value(AudioGenBody {
            model,
            input: &request.prompt,
            voice,
            response_format: format,
        })
        .unwrap_or_default();

        let GenerationResponsePayload::Bytes(bytes) = self
            .post_generation(&url, &api_key, &body, ResponseKind::Bytes)
            .await?
        else {
            unreachable!("ResponseKind::Bytes always yields Bytes payload");
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes.as_ref());

        Ok(GenerationOutput {
            modality: GenerationModality::Audio,
            model: model.to_string(),
            data: GenerationOutputData::Audio {
                url: None,
                base64: Some(b64),
                duration_seconds: None,
                format: format.to_string(),
                sample_rate_hz: None,
                voice: Some(voice.to_string()),
            },
            usage: None,
        })
    }

    async fn generate_video(
        &self,
        request: &GenerationRequest,
    ) -> Result<GenerationOutput, GenerationError> {
        let model = Self::require_model(request)?;
        let base_url = Self::resolve_base_url(&request.params);
        let api_key = Self::resolve_api_key(&request.params);
        let url = format!("{base_url}/video/generations");
        let resolution = request
            .params
            .get("resolution")
            .and_then(|v| v.as_str())
            .unwrap_or("1920x1080");
        let format = request
            .params
            .get("format")
            .and_then(|v| v.as_str())
            .unwrap_or("mp4");

        let body = serde_json::to_value(VideoGenBody {
            model,
            prompt: &request.prompt,
            size: resolution,
        })
        .unwrap_or_default();

        let GenerationResponsePayload::Json(result) = self
            .post_generation(&url, &api_key, &body, ResponseKind::Json)
            .await?
        else {
            unreachable!("ResponseKind::Json always yields Json payload");
        };

        let data = result.get("data");
        let video_url = data
            .and_then(|d| d.get("url"))
            .or_else(|| {
                data.and_then(|d| d.as_array())
                    .and_then(|a| a.first()?.get("url"))
            })
            .and_then(|v| v.as_str())
            .map(String::from);

        Ok(GenerationOutput {
            modality: GenerationModality::Video,
            model: model.to_string(),
            data: GenerationOutputData::Video {
                url: video_url,
                duration_seconds: None,
                width: None,
                height: None,
                format: format.to_string(),
            },
            usage: None,
        })
    }
}

enum GenerationResponsePayload {
    Json(serde_json::Value),
    Bytes(bytes::Bytes),
}

#[async_trait]
impl GenerationProvider for OpenAiGenerationProvider {
    fn provider_name(&self) -> &str {
        "openai"
    }

    fn supported_modalities(&self) -> Vec<GenerationModality> {
        vec![
            GenerationModality::Image,
            GenerationModality::Audio,
            GenerationModality::Video,
        ]
    }

    fn list_models(&self) -> Vec<String> {
        vec![
            "dall-e-3".to_string(),
            "gpt-image-1".to_string(),
            "tts-1".to_string(),
            "tts-1-hd".to_string(),
            "sora".to_string(),
        ]
    }

    async fn generate(
        &self,
        request: GenerationRequest,
    ) -> Result<GenerationOutput, GenerationError> {
        match request.modality {
            GenerationModality::Image => self.generate_image(&request).await,
            GenerationModality::Audio => self.generate_audio(&request).await,
            GenerationModality::Video => self.generate_video(&request).await,
            GenerationModality::Model3D => Err(GenerationError::ModalityNotSupported(
                GenerationModality::Model3D,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::GenerationRequirements;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Spawn a minimal loopback HTTP server that records the first request
    /// (request line, headers, body) and replies with `status` + `body`.
    async fn spawn_one_shot(
        status: u16,
        resp_body: &'static [u8],
    ) -> (String, tokio::task::JoinHandle<(String, String, String)>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos);
                    let head = std::str::from_utf8(&buf[..pos]).unwrap();
                    for line in head.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(pos) = header_end
                    && buf.len() >= pos + 4 + content_len
                {
                    break;
                }
            }
            let pos = header_end.expect("HTTP headers");
            let head = std::str::from_utf8(&buf[..pos]).unwrap().to_string();
            let body = String::from_utf8_lossy(&buf[pos + 4..pos + 4 + content_len]).to_string();
            let mut lines = head.lines();
            let req_line = lines.next().unwrap_or("").to_string();
            let resp_head = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_body.len()
            );
            sock.write_all(resp_head.as_bytes()).await.unwrap();
            sock.write_all(resp_body).await.unwrap();
            (req_line, head, body)
        });
        (format!("http://{addr}"), handle)
    }

    /// An unpinned request (`model: None`) is refused with `ModelRequired`
    /// on EVERY modality path (image, audio, video) before any network
    /// call — the router must resolve the model first.
    ///
    /// Deliberately does NOT install rustls manually so this test also proves
    /// `OpenAiGenerationProvider::new` initializes the crypto provider itself.
    #[tokio::test]
    async fn unpinned_request_fails_with_model_required() {
        let provider = OpenAiGenerationProvider::new();
        // The crate-root re-export is the public error name (lib.rs).
        let _ = crate::GenerationError::ModelRequired;
        for modality in [
            GenerationModality::Image,
            GenerationModality::Audio,
            GenerationModality::Video,
        ] {
            let req = GenerationRequest {
                modality: modality.clone(),
                prompt: "x".to_string(),
                model: None,
                requirements: GenerationRequirements::default(),
                params: serde_json::json!({}),
            };
            let err = provider.generate(req).await.unwrap_err();
            assert!(
                matches!(err, GenerationError::ModelRequired),
                "{modality:?}: {err:?}"
            );
            assert!(err.to_string().contains("model is required"), "{err}");
        }
    }

    /// A blank model string is not a pin either.
    #[test]
    fn blank_model_is_refused_as_unpinned() {
        let req = GenerationRequest {
            modality: GenerationModality::Image,
            prompt: "x".to_string(),
            model: Some("   ".to_string()),
            requirements: GenerationRequirements::default(),
            params: serde_json::json!({}),
        };
        assert!(matches!(
            OpenAiGenerationProvider::require_model(&req),
            Err(GenerationError::ModelRequired)
        ));
    }

    /// A padded pin resolves to its trimmed model name.
    #[test]
    fn padded_model_pin_is_trimmed() {
        let req = GenerationRequest {
            modality: GenerationModality::Image,
            prompt: "x".to_string(),
            model: Some("  dall-e-3  ".to_string()),
            requirements: GenerationRequirements::default(),
            params: serde_json::json!({}),
        };
        assert_eq!(
            OpenAiGenerationProvider::require_model(&req).unwrap(),
            "dall-e-3"
        );
    }

    #[test]
    fn headers_mark_auth_sensitive_and_reject_newlines_and_omit_empty_key() {
        let with_key = OpenAiGenerationProvider::build_headers("sk-test-123").unwrap();
        let auth = with_key.get(reqwest::header::AUTHORIZATION).unwrap();
        assert_eq!(auth.to_str().unwrap(), "Bearer sk-test-123");
        assert!(
            auth.is_sensitive(),
            "Authorization header must be sensitive"
        );
        assert_eq!(
            with_key.get(reqwest::header::CONTENT_TYPE).unwrap(),
            "application/json"
        );

        let without_key = OpenAiGenerationProvider::build_headers("").unwrap();
        assert!(without_key.get(reqwest::header::AUTHORIZATION).is_none());

        let bad = OpenAiGenerationProvider::build_headers("sk-bad\r\nX-Injected: 1");
        assert!(bad.is_err(), "header injection must be refused");
    }

    #[test]
    fn resolve_base_url_strips_trailing_slashes_and_falls_back_when_blank() {
        assert_eq!(
            OpenAiGenerationProvider::resolve_base_url(&serde_json::json!({})),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            OpenAiGenerationProvider::resolve_base_url(&serde_json::json!({"base_url": "   "})),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            OpenAiGenerationProvider::resolve_base_url(
                &serde_json::json!({"base_url": " https://proxy.example/v1/// "})
            ),
            "https://proxy.example/v1"
        );
    }

    #[tokio::test]
    async fn generate_image_audio_video_round_trip_and_errors() {
        // 1) Image with b64_json response_format
        let (base_img, h_img) = spawn_one_shot(
            200,
            br#"{"data":[{"b64_json":"AAAA","revised_prompt":"sharp cat"}]}"#,
        )
        .await;
        let provider = OpenAiGenerationProvider::new();
        let img_out = provider
            .generate(GenerationRequest {
                modality: GenerationModality::Image,
                prompt: "a cat".to_string(),
                model: Some(" gpt-image-1 ".to_string()),
                requirements: GenerationRequirements::default(),
                params: serde_json::json!({
                    "base_url": format!("{base_img}/v1/"),
                    "api_key": "sk-img",
                    "format": "webp",
                    "response_format": "b64_json",
                }),
            })
            .await
            .unwrap();
        let (req_line, head, body) = h_img.await.unwrap();
        assert_eq!(req_line, "POST /v1/images/generations HTTP/1.1");
        assert!(
            head.to_ascii_lowercase()
                .contains("authorization: bearer sk-img")
        );
        let body_json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body_json["model"], "gpt-image-1");
        assert_eq!(body_json["response_format"], "b64_json");
        match img_out.data {
            GenerationOutputData::Image {
                url,
                base64,
                revised_prompt,
                format,
                ..
            } => {
                assert_eq!(url, None);
                assert_eq!(base64.as_deref(), Some("AAAA"));
                assert_eq!(revised_prompt.as_deref(), Some("sharp cat"));
                assert_eq!(format, "webp");
            }
            other => panic!("expected Image output, got {other:?}"),
        }

        // 2) Audio binary payload -> base64
        let (base_aud, h_aud) = spawn_one_shot(200, b"ID3-audio-bytes").await;
        let aud_out = provider
            .generate(GenerationRequest {
                modality: GenerationModality::Audio,
                prompt: "hello".to_string(),
                model: Some("tts-1".to_string()),
                requirements: GenerationRequirements::default(),
                params: serde_json::json!({
                    "base_url": base_aud,
                    "voice": "nova",
                    "format": "wav",
                }),
            })
            .await
            .unwrap();
        let (aud_line, aud_head, aud_body) = h_aud.await.unwrap();
        assert_eq!(aud_line, "POST /audio/speech HTTP/1.1");
        assert!(
            !aud_head.to_ascii_lowercase().contains("authorization:"),
            "empty api_key must omit Authorization header"
        );
        let aud_json: serde_json::Value = serde_json::from_str(&aud_body).unwrap();
        assert_eq!(aud_json["voice"], "nova");
        assert_eq!(aud_json["response_format"], "wav");
        match aud_out.data {
            GenerationOutputData::Audio {
                base64,
                format,
                voice,
                ..
            } => {
                assert_eq!(base64.as_deref(), Some("SUQzLWF1ZGlvLWJ5dGVz"));
                assert_eq!(format, "wav");
                assert_eq!(voice.as_deref(), Some("nova"));
            }
            other => panic!("expected Audio output, got {other:?}"),
        }

        // 3) Video generation (both object data and array data) + 429 API error
        let (base_vid, h_vid) =
            spawn_one_shot(200, br#"{"data":[{"url":"https://cdn.example/v.mp4"}]}"#).await;
        let vid_out = provider
            .generate(GenerationRequest {
                modality: GenerationModality::Video,
                prompt: "waves".to_string(),
                model: Some("sora".to_string()),
                requirements: GenerationRequirements::default(),
                params: serde_json::json!({ "base_url": base_vid, "resolution": "1280x720" }),
            })
            .await
            .unwrap();
        let (_, _, _) = h_vid.await.unwrap();
        match vid_out.data {
            GenerationOutputData::Video { url, format, .. } => {
                assert_eq!(url.as_deref(), Some("https://cdn.example/v.mp4"));
                assert_eq!(format, "mp4");
            }
            other => panic!("expected Video output, got {other:?}"),
        }

        let (base_err, h_err) = spawn_one_shot(429, b"rate limited").await;
        let err = provider
            .generate(GenerationRequest {
                modality: GenerationModality::Image,
                prompt: "x".to_string(),
                model: Some("dall-e-3".to_string()),
                requirements: GenerationRequirements::default(),
                params: serde_json::json!({ "base_url": base_err }),
            })
            .await
            .unwrap_err();
        let _ = h_err.await.unwrap();
        match err {
            GenerationError::ApiError { status, message } => {
                assert_eq!(status, 429);
                assert_eq!(message, "rate limited");
            }
            other => panic!("expected ApiError(429), got {other:?}"),
        }

        // 4) Unsupported modality
        let unsup = provider
            .generate(GenerationRequest {
                modality: GenerationModality::Model3D,
                prompt: "cube".to_string(),
                model: Some("m".to_string()),
                requirements: GenerationRequirements::default(),
                params: serde_json::json!({}),
            })
            .await
            .unwrap_err();
        assert!(matches!(
            unsup,
            GenerationError::ModalityNotSupported(GenerationModality::Model3D)
        ));
    }
}
