use async_trait::async_trait;
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::sleep;
use tracing::{debug, info, warn};

use crate::ai::classify::ClassifiedNote;
use crate::ai::summarize::UrlSummary;
use crate::ai::{AiProvider, ChatMessage};
use crate::error::AiError;
use crate::url::PageContent;

const GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const DEFAULT_GEMINI_TRANSCRIBE_MODEL: &str = "gemini-3.5-flash-lite";
const MAX_RETRIES: u32 = 3;
const REQUEST_TIMEOUT_SECS: u64 = 120;

// Type alias for yup-oauth2's default Authenticator to avoid typing long generic hyper structs
type YupAuthenticator = yup_oauth2::authenticator::Authenticator<
    yup_oauth2::hyper_rustls::HttpsConnector<yup_oauth2::hyper::client::HttpConnector>,
>;

/// Google Gemini AI provider implementation
pub struct GeminiClient {
    http: Client,
    api_key: Option<String>,
    oauth_authenticator: Option<YupAuthenticator>,
    max_tokens: u32,
    pdf_max_tokens: u32,
    transcribe_model: String,
    transcribe_language: Option<String>,
    thinking_level: Option<String>,
}

impl std::fmt::Debug for GeminiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiClient")
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field(
                "oauth_authenticator",
                &self.oauth_authenticator.as_ref().map(|_| "Some"),
            )
            .field("transcribe_model", &self.transcribe_model)
            .field("transcribe_language", &self.transcribe_language)
            .field("thinking_level", &self.thinking_level)
            .finish()
    }
}

impl GeminiClient {
    pub async fn new(
        api_key: Option<String>,
        service_account_path: Option<std::path::PathBuf>,
        max_tokens: u32,
        pdf_max_tokens: u32,
    ) -> Result<Self, AiError> {
        let http = Client::builder()
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
            .pool_max_idle_per_host(5)
            .build()?;

        let mut oauth_authenticator = None;

        if let Some(path) = service_account_path {
            info!(path = %path.display(), "Initializing Gemini with Service Account OAuth2");
            let secret = yup_oauth2::read_service_account_key(&path)
                .await
                .map_err(|e| {
                    AiError::UnsupportedCapability(format!(
                        "Failed to read Service Account key: {}",
                        e
                    ))
                })?;

            let auth = yup_oauth2::ServiceAccountAuthenticator::builder(secret)
                .build()
                .await
                .map_err(|e| {
                    AiError::UnsupportedCapability(format!(
                        "Failed to build Service Account Authenticator: {}",
                        e
                    ))
                })?;

            oauth_authenticator = Some(auth);
        } else if api_key.is_none() {
            // No API key or SA path provided: try to fall back to Application Default Credentials (ADC)
            info!("No Gemini API key or Service Account path provided. Trying Application Default Credentials (ADC) OAuth2...");
            let opts = yup_oauth2::ApplicationDefaultCredentialsFlowOpts::default();
            match yup_oauth2::ApplicationDefaultCredentialsAuthenticator::builder(opts).await {
                yup_oauth2::authenticator::ApplicationDefaultCredentialsTypes::ServiceAccount(
                    builder,
                ) => match builder.build().await {
                    Ok(auth) => {
                        info!("Successfully initialized Gemini with Service Account ADC OAuth2");
                        oauth_authenticator = Some(auth);
                    }
                    Err(e) => {
                        warn!(error = %e, "Could not build Service Account ADC authenticator");
                    }
                },
                yup_oauth2::authenticator::ApplicationDefaultCredentialsTypes::InstanceMetadata(
                    builder,
                ) => match builder.build().await {
                    Ok(auth) => {
                        info!("Successfully initialized Gemini with Instance Metadata ADC OAuth2");
                        oauth_authenticator = Some(auth);
                    }
                    Err(e) => {
                        warn!(error = %e, "Could not build Instance Metadata ADC authenticator");
                    }
                },
            }
        } else {
            info!("Initializing Gemini with standard API Key authentication");
        }

        if api_key.is_none() && oauth_authenticator.is_none() {
            return Err(AiError::UnsupportedCapability(
                "Neither Gemini API key nor Google OAuth credentials could be configured. Please set GEMINI_API_KEY or authenticate via gcloud.".to_string()
            ));
        }

        Ok(Self {
            http,
            api_key,
            oauth_authenticator,
            max_tokens,
            pdf_max_tokens,
            transcribe_model: DEFAULT_GEMINI_TRANSCRIBE_MODEL.to_string(),
            transcribe_language: None,
            thinking_level: None,
        })
    }

    /// Configure the model and optional language hint used for audio transcription.
    pub fn with_transcription(mut self, model: String, language: Option<String>) -> Self {
        if !model.trim().is_empty() {
            self.transcribe_model = model;
        }
        self.transcribe_language = language.filter(|l| !l.trim().is_empty());
        self
    }

    /// Configure the optional Gemini `thinkingConfig.thinkingLevel` setting.
    pub fn with_thinking_level(mut self, level: Option<String>) -> Self {
        self.thinking_level = level
            .map(|l| l.trim().to_uppercase())
            .filter(|l| !l.is_empty());
        self
    }

    fn apply_thinking_config(&self, generation_config: &mut Value) {
        if let Some(ref level) = self.thinking_level {
            generation_config["thinkingConfig"] = json!({
                "thinkingLevel": level
            });
        }
    }

    /// Obtain active authorization token if authenticating via OAuth 2.0
    async fn get_oauth_token(&self) -> Result<String, AiError> {
        if let Some(ref auth) = self.oauth_authenticator {
            let scopes = &[
                "https://www.googleapis.com/auth/generative-language",
                "https://www.googleapis.com/auth/cloud-platform",
            ];
            let token_res = auth
                .token(scopes)
                .await
                .map_err(|e| AiError::ProviderError {
                    status: 401,
                    message: format!("Failed to acquire Google OAuth 2.0 token: {}", e),
                })?;

            if let Some(tok) = token_res.token() {
                return Ok(tok.to_string());
            }
        }
        Err(AiError::UnsupportedCapability(
            "OAuth authenticator is not configured".to_string(),
        ))
    }

    /// Make a chat generation request to Gemini with automatic retry
    async fn generate_content(&self, model: &str, body: &Value) -> Result<Value, AiError> {
        let clean_model = model.strip_prefix("google/").unwrap_or(model);
        let mut backoff = Duration::from_secs(1);

        for attempt in 0..=MAX_RETRIES {
            let url = format!("{}/models/{}:generateContent", GEMINI_BASE_URL, clean_model);
            let mut req = self
                .http
                .post(&url)
                .header("Content-Type", "application/json");

            // Attach OAuth bearer token or API key
            if self.oauth_authenticator.is_some() {
                match self.get_oauth_token().await {
                    Ok(token) => {
                        req = req.header("Authorization", format!("Bearer {}", token));
                    }
                    Err(e) => {
                        if attempt < MAX_RETRIES {
                            warn!(attempt = attempt + 1, error = %e, "Failed to get OAuth token, retrying");
                            sleep(backoff).await;
                            backoff *= 2;
                            continue;
                        }
                        return Err(e);
                    }
                }
            } else if let Some(ref key) = self.api_key {
                req = req.header("x-goog-api-key", key);
            }

            let response = req.json(body).send().await?;

            match response.status() {
                StatusCode::OK => {
                    let json: Value = response.json().await?;
                    return Ok(json);
                }
                StatusCode::TOO_MANY_REQUESTS => {
                    if attempt < MAX_RETRIES {
                        let retry_after = response
                            .headers()
                            .get("retry-after")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|v| v.parse::<u64>().ok())
                            .unwrap_or(backoff.as_secs());

                        warn!(
                            attempt = attempt + 1,
                            retry_after_secs = retry_after,
                            "Rate limited by Gemini, retrying"
                        );
                        sleep(Duration::from_secs(retry_after)).await;
                        backoff *= 2;
                        continue;
                    }
                    return Err(AiError::RateLimited {
                        retry_after_secs: backoff.as_secs(),
                    });
                }
                status if status.is_server_error() => {
                    if attempt < MAX_RETRIES {
                        warn!(
                            attempt = attempt + 1,
                            status = %status,
                            backoff_secs = backoff.as_secs(),
                            "Gemini server error, retrying"
                        );
                        sleep(backoff).await;
                        backoff *= 2;
                        continue;
                    }
                    let error_text = response.text().await.unwrap_or_default();
                    return Err(AiError::ProviderError {
                        status: status.as_u16(),
                        message: error_text,
                    });
                }
                status => {
                    let error_text = response.text().await.unwrap_or_default();
                    return Err(AiError::ProviderError {
                        status: status.as_u16(),
                        message: error_text,
                    });
                }
            }
        }

        Err(AiError::MaxRetriesExceeded(MAX_RETRIES))
    }

    /// Extract the preferred text part from a candidate, skipping thought parts when possible.
    fn extract_part_text(candidate: &Value) -> Option<&str> {
        let parts = candidate["content"]["parts"].as_array()?;
        parts
            .iter()
            .find(|p| p["thought"].as_bool() != Some(true) && p["text"].is_string())
            .or_else(|| parts.first())
            .and_then(|p| p["text"].as_str())
    }

    /// Extract generated text response from Gemini generateContent JSON response
    fn extract_content(response: &Value) -> Result<String, AiError> {
        // Gemini response structure path: candidates[0].content.parts[i].text
        let candidate = response["candidates"].get(0).ok_or_else(|| {
            AiError::ParseError(format!(
                "No candidates in Gemini response. Raw response: {:?}",
                response
            ))
        })?;

        // Check finishReason — if MAX_TOKENS, the output was truncated
        if let Some(finish_reason) = candidate["finishReason"].as_str() {
            if finish_reason == "MAX_TOKENS" {
                let partial_text = Self::extract_part_text(candidate).unwrap_or("");
                return Err(AiError::ParseError(format!(
                    "Gemini response was truncated (finishReason=MAX_TOKENS). \
                     Increase max_tokens. Partial output: {}",
                    partial_text
                )));
            }
            if finish_reason != "STOP" {
                warn!(
                    finish_reason = finish_reason,
                    "Gemini response finished with non-STOP reason"
                );
            }
        }

        Self::extract_part_text(candidate)
            .map(|s| s.to_string())
            .ok_or_else(|| {
                AiError::ParseError(format!(
                    "No content found in Gemini response candidate parts. Raw response: {:?}",
                    response
                ))
            })
    }
}

/// Detect audio MIME type from magic bytes, defaulting to `audio/ogg` (Telegram voice format).
fn detect_audio_mime_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"OggS") {
        "audio/ogg"
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WAVE" {
        "audio/wav"
    } else if bytes.starts_with(b"fLaC") {
        "audio/flac"
    } else if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0)
    {
        "audio/mp3"
    } else if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        "audio/webm"
    } else if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        "audio/mp4"
    } else {
        "audio/ogg"
    }
}

/// Helper to parse data URI into MIME type and base64 data
fn parse_data_uri(data_uri: &str) -> (String, String) {
    if let Some(stripped) = data_uri.strip_prefix("data:") {
        if let Some(comma_idx) = stripped.find(',') {
            let header = &stripped[..comma_idx];
            let data = &stripped[comma_idx + 1..];
            let mime_type = header.split(';').next().unwrap_or("image/jpeg").to_string();
            return (mime_type, data.to_string());
        }
    }
    ("image/jpeg".to_string(), data_uri.to_string())
}

/// Convert a standard OpenAPI/JSON Schema to one compatible with Gemini REST API.
/// In particular, Gemini response schema does not support union types like `["object", "null"]`.
/// We map any type array to the first non-null type in the list.
fn convert_to_gemini_schema(mut schema: Value) -> Value {
    if let Some(obj) = schema.as_object_mut() {
        // Gemini REST API does not support additionalProperties in responseSchema
        obj.remove("additionalProperties");

        let mut is_nullable = false;
        if let Some(t) = obj.get_mut("type") {
            if let Some(arr) = t.as_array() {
                is_nullable = arr.iter().any(|v| v.as_str() == Some("null"));
                let non_null_type = arr
                    .iter()
                    .find(|v| v.as_str() != Some("null"))
                    .cloned()
                    .unwrap_or_else(|| json!("string"));
                *t = non_null_type;
            }
        }
        if is_nullable {
            obj.insert("nullable".to_string(), json!(true));
        }

        if let Some(properties) = obj.get_mut("properties") {
            if let Some(prop_obj) = properties.as_object_mut() {
                for (_, prop_val) in prop_obj.iter_mut() {
                    *prop_val = convert_to_gemini_schema(prop_val.take());
                }
            }
        }

        if let Some(items) = obj.get_mut("items") {
            *items = convert_to_gemini_schema(items.take());
        }
    }
    schema
}

/// Extract Gemini schema from OpenAI format response format JSON
fn extract_gemini_schema(response_format: &Value) -> Option<Value> {
    let raw_schema = response_format
        .get("json_schema")
        .and_then(|js| js.get("schema"))?;
    Some(convert_to_gemini_schema(raw_schema.clone()))
}

#[async_trait]
impl AiProvider for GeminiClient {
    async fn classify_text(
        &self,
        text: &str,
        model: &str,
        guide: Option<&str>,
    ) -> Result<ClassifiedNote, AiError> {
        info!(
            text_length = text.len(),
            model = model,
            "Classifying text via Gemini"
        );

        let system_prompt = crate::ai::guide::compose_system_prompt(
            &crate::ai::classify::get_classification_system_prompt(),
            guide,
        );

        let response_format = crate::ai::classify::classified_note_response_format();
        let gemini_schema = extract_gemini_schema(&response_format);

        let mut generation_config = json!({
            "response_mime_type": "application/json",
            "maxOutputTokens": self.max_tokens
        });
        if let Some(schema) = gemini_schema {
            generation_config["responseSchema"] = schema;
        }
        self.apply_thinking_config(&mut generation_config);

        let body = json!({
            "system_instruction": {
                "parts": [{ "text": system_prompt }]
            },
            "contents": [{
                "role": "user",
                "parts": [{ "text": text }]
            }],
            "generationConfig": generation_config
        });

        let response = self.generate_content(model, &body).await?;
        let content = Self::extract_content(&response)?;

        crate::ai::classify::parse_classification_with_fallback(&content)
    }

    async fn classify_image(
        &self,
        image_base64: &str,
        caption: Option<&str>,
        exif_context: &str,
        model: &str,
        guide: Option<&str>,
    ) -> Result<ClassifiedNote, AiError> {
        info!(model = model, "Classifying image via Gemini");

        let base_prompt = crate::ai::classify::build_image_system_prompt();
        let system_prompt = crate::ai::guide::compose_system_prompt(&base_prompt, guide);

        let text_content = if let Some(cap) = caption {
            if exif_context.is_empty() {
                cap.to_string()
            } else {
                format!("{}\n\n{}", cap, exif_context)
            }
        } else if exif_context.is_empty() {
            "Describe this image.".to_string()
        } else {
            format!("Describe this image.\n\n{}", exif_context)
        };

        let (mime_type, raw_data) = parse_data_uri(image_base64);

        let response_format = crate::ai::classify::classified_note_response_format();
        let gemini_schema = extract_gemini_schema(&response_format);

        let mut generation_config = json!({
            "response_mime_type": "application/json",
            "maxOutputTokens": self.max_tokens
        });
        if let Some(schema) = gemini_schema {
            generation_config["responseSchema"] = schema;
        }
        self.apply_thinking_config(&mut generation_config);

        let body = json!({
            "system_instruction": {
                "parts": [{ "text": system_prompt }]
            },
            "contents": [{
                "role": "user",
                "parts": [
                    {
                        "inline_data": {
                            "mime_type": mime_type,
                            "data": raw_data
                        }
                    },
                    {
                        "text": text_content
                    }
                ]
            }],
            "generationConfig": generation_config
        });

        let response = self.generate_content(model, &body).await?;
        let content = Self::extract_content(&response)?;

        crate::ai::classify::parse_classification_with_fallback(&content)
    }

    async fn summarize_url(
        &self,
        page_content: &PageContent,
        user_text: Option<&str>,
        model: &str,
        guide: Option<&str>,
    ) -> Result<UrlSummary, AiError> {
        info!(url = %page_content.url, model = model, "Summarizing URL via Gemini");

        let system_prompt = crate::ai::guide::compose_system_prompt(
            crate::ai::summarize::url_summary_system_prompt(),
            guide,
        );

        let mut text_content = format!(
            "URL: {}\nTitle: {}\nDescription: {}\nContent:\n{}",
            page_content.url,
            page_content.title.as_deref().unwrap_or("[No Title]"),
            page_content
                .description
                .as_deref()
                .unwrap_or("[No Description]"),
            page_content.body_text
        );

        if let Some(user_prompt) = user_text {
            text_content.push_str(&format!("\n\nUser instructions:\n{}", user_prompt));
        }

        let response_format = crate::ai::summarize::url_summary_response_format();
        let gemini_schema = extract_gemini_schema(&response_format);

        let mut generation_config = json!({
            "response_mime_type": "application/json",
            "maxOutputTokens": self.max_tokens
        });
        if let Some(schema) = gemini_schema {
            generation_config["responseSchema"] = schema;
        }
        self.apply_thinking_config(&mut generation_config);

        let body = json!({
            "system_instruction": {
                "parts": [{ "text": system_prompt }]
            },
            "contents": [{
                "role": "user",
                "parts": [{ "text": text_content }]
            }],
            "generationConfig": generation_config
        });

        let response = self.generate_content(model, &body).await?;
        let content = Self::extract_content(&response)?;

        serde_json::from_str(&content).map_err(|e| {
            AiError::SummarizationFailed(format!(
                "Failed to parse URL summary JSON: {}. Raw: {}",
                e, content
            ))
        })
    }

    async fn transcribe(&self, audio_bytes: &[u8]) -> Result<String, AiError> {
        if audio_bytes.is_empty() {
            return Err(AiError::TranscriptionFailed(
                "Empty audio payload provided for transcription".to_string(),
            ));
        }

        let mime_type = detect_audio_mime_type(audio_bytes);

        info!(
            audio_size_bytes = audio_bytes.len(),
            mime_type = mime_type,
            model = %self.transcribe_model,
            language = ?self.transcribe_language,
            "Sending audio to Gemini for transcription"
        );

        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        let base64_data = STANDARD.encode(audio_bytes);

        let system_prompt = "You are an accurate speech-to-text audio transcription system. \
Transcribe the spoken audio verbatim. Output ONLY the raw transcribed text, without any \
introductory remarks, markdown code blocks, timestamps, or commentary.";

        let user_prompt = match &self.transcribe_language {
            Some(lang) => format!(
                "Transcribe this audio accurately. Expected primary language (ISO-639-1): {}.",
                lang
            ),
            None => "Transcribe this audio accurately.".to_string(),
        };

        let mut generation_config = json!({
            "maxOutputTokens": self.max_tokens
        });
        self.apply_thinking_config(&mut generation_config);

        let body = json!({
            "system_instruction": {
                "parts": [{ "text": system_prompt }]
            },
            "contents": [{
                "role": "user",
                "parts": [
                    {
                        "inline_data": {
                            "mime_type": mime_type,
                            "data": base64_data
                        }
                    },
                    {
                        "text": user_prompt
                    }
                ]
            }],
            "generationConfig": generation_config
        });

        let response = self.generate_content(&self.transcribe_model, &body).await?;
        let content = Self::extract_content(&response).map_err(|e| {
            AiError::TranscriptionFailed(format!(
                "Failed to extract Gemini transcription response: {}",
                e
            ))
        })?;

        let transcript = content.trim().to_string();
        if transcript.is_empty() {
            return Err(AiError::TranscriptionFailed(
                "Empty transcription returned by Gemini".to_string(),
            ));
        }

        info!(
            transcript_length = transcript.len(),
            language = ?self.transcribe_language,
            "Gemini audio transcription complete"
        );
        debug!(transcript = %transcript, "Gemini transcription result");

        Ok(transcript)
    }

    async fn format_transcript(
        &self,
        raw_transcript: &str,
        video_title: &str,
        model: &str,
    ) -> Result<String, AiError> {
        debug!(
            video_title = video_title,
            model = model,
            "Formatting transcript via Gemini"
        );

        let guide_path = crate::ai::transcript_format::default_guide_path();
        let guide_content = crate::ai::guide::load_guide(&Some(guide_path))
            .await
            .unwrap_or_default();

        let system_prompt = format!(
            "You are a transcription formatting assistant. Your task is to transform raw transcripts into a structured, readable markdown summary. Follow this style guide: {}",
            guide_content
        );

        let text_content = format!(
            "Video Title: {}\nRaw Transcript:\n{}",
            video_title, raw_transcript
        );

        let mut generation_config = json!({
            "maxOutputTokens": std::cmp::max(self.max_tokens, 8192)
        });
        self.apply_thinking_config(&mut generation_config);

        let body = json!({
            "system_instruction": {
                "parts": [{ "text": system_prompt }]
            },
            "contents": [{
                "role": "user",
                "parts": [{ "text": text_content }]
            }],
            "generationConfig": generation_config
        });

        let response = self.generate_content(model, &body).await?;
        Self::extract_content(&response)
    }

    async fn chat_completion(
        &self,
        model: &str,
        messages: Vec<ChatMessage>,
        max_tokens: Option<u32>,
    ) -> Result<String, AiError> {
        let mut contents = Vec::new();
        let mut system_instruction = None;

        for m in messages {
            if m.role == "system" {
                system_instruction = Some(json!({
                    "parts": [{ "text": m.content }]
                }));
            } else {
                let role = if m.role == "assistant" {
                    "model"
                } else {
                    "user"
                };
                contents.push(json!({
                    "role": role,
                    "parts": [{ "text": m.content }]
                }));
            }
        }

        let mut body = json!({
            "contents": contents
        });

        if let Some(sys) = system_instruction {
            body["system_instruction"] = sys;
        }

        if max_tokens.is_some() || self.thinking_level.is_some() {
            let mut generation_config = json!({});
            if let Some(tokens) = max_tokens {
                generation_config["maxOutputTokens"] = json!(tokens);
            }
            self.apply_thinking_config(&mut generation_config);
            body["generationConfig"] = generation_config;
        }

        let response = self.generate_content(model, &body).await?;
        Self::extract_content(&response)
    }

    async fn transcribe_pdf(
        &self,
        pdf_bytes: &[u8],
        user_prompt: Option<&str>,
        model: &str,
    ) -> Result<ClassifiedNote, AiError> {
        info!(
            model = model,
            bytes_len = pdf_bytes.len(),
            "Transcribing PDF via Gemini Multimodal"
        );

        use base64::engine::general_purpose::STANDARD;
        use base64::Engine;
        let base64_data = STANDARD.encode(pdf_bytes);

        let system_prompt = "You are a highly precise document transcription and classification assistant. \
You are receiving a PDF document. Your tasks are:
1. **Transcribe** the entire document's text as accurately as possible. If there are tables, preserve their structure in markdown tables. If there are images, describe them inline.
2. **Summarize** the document in a concise, human-readable summary of 1-3 sentences.
3. **Classify** and tag the content.
4. **Output your result in JSON format ONLY**, matching this schema exactly:
{
  \"category\": \"note\",
  \"summary\": \"Concise 1-3 sentence summary of the document\",
  \"markdown\": \"The full and detailed transcription of the document in markdown format\",
  \"tags\": [\"tag1\", \"tag2\"],
  \"date\": null
}";

        let text_content = if let Some(p) = user_prompt {
            format!(
                "Transcribe the attached PDF document. User instruction/context: {}",
                p
            )
        } else {
            "Transcribe the attached PDF document.".to_string()
        };

        let response_format = crate::ai::classify::classified_note_response_format();
        let gemini_schema = extract_gemini_schema(&response_format);

        let mut generation_config = json!({
            "response_mime_type": "application/json",
            "maxOutputTokens": self.pdf_max_tokens
        });
        if let Some(schema) = gemini_schema {
            generation_config["responseSchema"] = schema;
        }
        self.apply_thinking_config(&mut generation_config);

        let body = json!({
            "system_instruction": {
                "parts": [{ "text": system_prompt }]
            },
            "contents": [{
                "role": "user",
                "parts": [
                    {
                        "inline_data": {
                            "mime_type": "application/pdf",
                            "data": base64_data
                        }
                    },
                    {
                        "text": text_content
                    }
                ]
            }],
            "generationConfig": generation_config
        });

        let response = self.generate_content(model, &body).await?;
        let content = Self::extract_content(&response)?;

        crate::ai::classify::parse_classification_with_fallback(&content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_audio_mime_type() {
        assert_eq!(detect_audio_mime_type(b"OggS\x00\x02"), "audio/ogg");
        assert_eq!(
            detect_audio_mime_type(b"RIFF\x24\x00\x00\x00WAVEfmt "),
            "audio/wav"
        );
        assert_eq!(detect_audio_mime_type(b"fLaC\x00\x00"), "audio/flac");
        assert_eq!(detect_audio_mime_type(b"ID3\x04\x00"), "audio/mp3");
        assert_eq!(detect_audio_mime_type(&[0xFF, 0xFB, 0x90]), "audio/mp3");
        assert_eq!(
            detect_audio_mime_type(&[0x1A, 0x45, 0xDF, 0xA3, 0x01]),
            "audio/webm"
        );
        assert_eq!(
            detect_audio_mime_type(b"\x00\x00\x00\x20ftypM4A "),
            "audio/mp4"
        );
        assert_eq!(detect_audio_mime_type(b"unknown"), "audio/ogg");
    }

    #[tokio::test]
    async fn test_gemini_with_transcription_config() {
        let client = GeminiClient::new(Some("test_key".to_string()), None, 4096, 8192)
            .await
            .unwrap()
            .with_transcription("gemini-3.5-flash-lite".to_string(), Some("nl".to_string()));

        assert_eq!(client.transcribe_model, "gemini-3.5-flash-lite");
        assert_eq!(client.transcribe_language.as_deref(), Some("nl"));
    }

    #[tokio::test]
    async fn test_gemini_transcribe_empty_audio_fails() {
        let client = GeminiClient::new(Some("test_key".to_string()), None, 4096, 8192)
            .await
            .unwrap();
        let res = client.transcribe(&[]).await;
        assert!(matches!(res, Err(AiError::TranscriptionFailed(_))));
    }

    #[test]
    fn test_parse_data_uri_jpeg() {
        let uri = "data:image/jpeg;base64,/9j/4AAQSkZJRg==";
        let (mime, data) = parse_data_uri(uri);
        assert_eq!(mime, "image/jpeg");
        assert_eq!(data, "/9j/4AAQSkZJRg==");
    }

    #[test]
    fn test_parse_data_uri_png() {
        let uri = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==";
        let (mime, data) = parse_data_uri(uri);
        assert_eq!(mime, "image/png");
        assert_eq!(data, "iVBORw0KGgoAAAANSUhEUg==");
    }

    #[test]
    fn test_parse_data_uri_plain() {
        let uri = "/9j/4AAQSkZJRg==";
        let (mime, data) = parse_data_uri(uri);
        assert_eq!(mime, "image/jpeg");
        assert_eq!(data, "/9j/4AAQSkZJRg==");
    }

    #[test]
    fn test_convert_to_gemini_schema_removes_null_union_and_additional_properties() {
        let input_schema = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "category": {
                    "type": "string"
                },
                "frontmatter": {
                    "type": ["object", "null"],
                    "additionalProperties": true
                },
                "date": {
                    "type": ["string", "null"]
                }
            }
        });

        let output = convert_to_gemini_schema(input_schema);

        assert_eq!(output["properties"]["frontmatter"]["type"], json!("object"));
        assert_eq!(output["properties"]["frontmatter"]["nullable"], json!(true));
        assert_eq!(output["properties"]["date"]["type"], json!("string"));
        assert_eq!(output["properties"]["date"]["nullable"], json!(true));
        assert!(output["properties"]["category"].get("nullable").is_none());
        assert!(output.get("additionalProperties").is_none());
        assert!(output["properties"]["frontmatter"]
            .get("additionalProperties")
            .is_none());
    }

    #[test]
    fn test_extract_gemini_schema_classified_note_nullability() {
        let response_format = crate::ai::classify::classified_note_response_format();
        let schema = extract_gemini_schema(&response_format).expect("should extract");

        assert_eq!(schema["properties"]["date"]["type"], json!("string"));
        assert_eq!(schema["properties"]["date"]["nullable"], json!(true));
        assert_eq!(schema["properties"]["frontmatter"]["type"], json!("object"));
        assert_eq!(schema["properties"]["frontmatter"]["nullable"], json!(true));
        assert!(schema["properties"]["category"].get("nullable").is_none());
    }

    #[test]
    fn test_extract_gemini_schema_success() {
        let response_format = json!({
            "type": "json_schema",
            "json_schema": {
                "name": "test_schema",
                "strict": true,
                "schema": {
                    "type": "object",
                    "properties": {
                        "tags": {
                            "type": "array",
                            "items": { "type": "string" }
                        }
                    }
                }
            }
        });

        let schema = extract_gemini_schema(&response_format).expect("should extract");
        assert_eq!(schema["type"], json!("object"));
        assert_eq!(schema["properties"]["tags"]["type"], json!("array"));
        assert_eq!(
            schema["properties"]["tags"]["items"]["type"],
            json!("string")
        );
    }

    #[test]
    fn test_extract_content_truncated_max_tokens() {
        let response = json!({
            "candidates": [{
                "content": {
                    "parts": [{ "text": "{\"type\":" }]
                },
                "finishReason": "MAX_TOKENS"
            }]
        });

        let result = GeminiClient::extract_content(&response);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("truncated"),
            "Error should mention truncation: {}",
            err
        );
        assert!(
            err.contains("MAX_TOKENS"),
            "Error should mention MAX_TOKENS: {}",
            err
        );
    }

    #[test]
    fn test_extract_content_normal_stop() {
        let response = json!({
            "candidates": [{
                "content": {
                    "parts": [{ "text": "{\"type\": \"transaction\"}" }]
                },
                "finishReason": "STOP"
            }]
        });

        let result = GeminiClient::extract_content(&response);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "{\"type\": \"transaction\"}");
    }

    #[test]
    fn test_extract_content_no_candidates() {
        let response = json!({
            "candidates": []
        });

        let result = GeminiClient::extract_content(&response);
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_gemini_with_thinking_level_builder() {
        let client = GeminiClient::new(Some("test_key".to_string()), None, 4096, 8192)
            .await
            .unwrap()
            .with_thinking_level(Some("  low  ".to_string()));
        assert_eq!(client.thinking_level.as_deref(), Some("LOW"));

        let empty = GeminiClient::new(Some("test_key".to_string()), None, 4096, 8192)
            .await
            .unwrap()
            .with_thinking_level(Some("   ".to_string()));
        assert_eq!(empty.thinking_level, None);

        let none = GeminiClient::new(Some("test_key".to_string()), None, 4096, 8192)
            .await
            .unwrap()
            .with_thinking_level(None);
        assert_eq!(none.thinking_level, None);
    }

    #[tokio::test]
    async fn test_gemini_apply_thinking_config() {
        let client_with = GeminiClient::new(Some("test_key".to_string()), None, 4096, 8192)
            .await
            .unwrap()
            .with_thinking_level(Some("LOW".to_string()));
        let mut cfg = json!({ "maxOutputTokens": 4096 });
        client_with.apply_thinking_config(&mut cfg);
        assert_eq!(cfg["thinkingConfig"], json!({ "thinkingLevel": "LOW" }));

        let client_without = GeminiClient::new(Some("test_key".to_string()), None, 4096, 8192)
            .await
            .unwrap();
        let mut cfg_without = json!({ "maxOutputTokens": 4096 });
        client_without.apply_thinking_config(&mut cfg_without);
        assert!(cfg_without.get("thinkingConfig").is_none());
    }

    #[test]
    fn test_extract_content_skips_thought_parts() {
        let response = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        { "thought": true, "text": "internal reasoning..." },
                        { "text": "{\"category\": \"note\"}" }
                    ]
                },
                "finishReason": "STOP"
            }]
        });

        let result = GeminiClient::extract_content(&response).unwrap();
        assert_eq!(result, "{\"category\": \"note\"}");
    }

    #[test]
    fn test_extract_content_falls_back_to_first_part_if_only_thought() {
        let response = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        { "thought": true, "text": "only thought text" }
                    ]
                },
                "finishReason": "STOP"
            }]
        });

        let result = GeminiClient::extract_content(&response).unwrap();
        assert_eq!(result, "only thought text");
    }
}
