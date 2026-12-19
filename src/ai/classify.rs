use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::OnceLock;
use tracing::warn;

use crate::error::AiError;

/// Maximum retries for JSON parse failures (truncated responses)
pub const MAX_PARSE_RETRIES: u32 = 2;

/// The category assigned to a piece of text by the AI
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum NoteCategory {
    Todo,
    Log,
    Note,
}

impl std::fmt::Display for NoteCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoteCategory::Todo => write!(f, "todo"),
            NoteCategory::Log => write!(f, "log"),
            NoteCategory::Note => write!(f, "note"),
        }
    }
}

/// The structured output from the AI classification
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClassifiedNote {
    /// The category: todo, log, or note
    pub category: NoteCategory,
    /// The formatted markdown content ready for the daily note
    pub markdown: String,
    /// Optional tags extracted from the content
    pub tags: Vec<String>,
    /// Brief summary (1 line)
    pub summary: String,
    /// Optional key-value pairs for daily note frontmatter updates
    #[serde(default)]
    pub frontmatter: Option<HashMap<String, serde_json::Value>>,
    /// Optional target date for the note (YYYY-MM-DD)
    #[serde(default)]
    pub date: Option<String>,
}

/// Robust classification parsing with fallback for truncated responses
pub fn parse_classification_with_fallback(content: &str) -> Result<ClassifiedNote, AiError> {
    match serde_json::from_str::<ClassifiedNote>(content) {
        Ok(classified) => Ok(classified),
        Err(e) => {
            // All retries failed - try fallback extraction
            if let Some(fallback) = try_extract_partial_classification(content) {
                warn!(
                    content_preview = truncate_for_log(content, 200),
                    "Used fallback extraction for partial JSON"
                );
                return Ok(fallback);
            }

            // Complete failure
            Err(AiError::ClassificationFailed(format!(
                "Failed to parse classification JSON: {}. Raw: {}",
                e,
                truncate_for_log(content, 500)
            )))
        }
    }
}

/// Check if a JSON string appears to be truncated/incomplete
pub fn is_truncated_json(content: &str) -> bool {
    let trimmed = content.trim();

    // Empty or very short response
    if trimmed.len() < 10 {
        return true;
    }

    // Doesn't end with closing brace (for JSON objects)
    if !trimmed.ends_with('}') {
        return true;
    }

    // Count braces - unbalanced means truncated
    let open_braces = trimmed.chars().filter(|&c| c == '{').count();
    let close_braces = trimmed.chars().filter(|&c| c == '}').count();
    if open_braces != close_braces {
        return true;
    }

    // Check for obvious truncation patterns
    if trimmed.ends_with(':') || trimmed.ends_with(',') || trimmed.ends_with('"') {
        return true;
    }

    false
}

/// Try to extract a partial classification from incomplete JSON using regex
fn try_extract_partial_classification(content: &str) -> Option<ClassifiedNote> {
    use regex::Regex;

    static CATEGORY_RE: OnceLock<Regex> = OnceLock::new();
    static MARKDOWN_RE: OnceLock<Regex> = OnceLock::new();
    static SUMMARY_RE: OnceLock<Regex> = OnceLock::new();
    static TAGS_RE: OnceLock<Regex> = OnceLock::new();
    static TAG_ITEM_RE: OnceLock<Regex> = OnceLock::new();
    static DATE_RE: OnceLock<Regex> = OnceLock::new();

    // Try to extract category (required)
    let category_re = CATEGORY_RE.get_or_init(|| {
        Regex::new(r#""category"\s*:\s*"(todo|log|note)""#).expect("Invalid category regex")
    });
    let category_match = category_re.captures(content)?;
    let category_str = category_match.get(1)?.as_str();

    let category = match category_str {
        "todo" => NoteCategory::Todo,
        "log" => NoteCategory::Log,
        "note" => NoteCategory::Note,
        _ => return None,
    };

    // Try to extract markdown (required for useful output)
    let markdown_re = MARKDOWN_RE.get_or_init(|| {
        Regex::new(r#""markdown"\s*:\s*"([^"\\]*(?:\\.[^"\\]*)*)""#)
            .expect("Invalid markdown regex")
    });
    let markdown = markdown_re
        .captures(content)
        .and_then(|c| c.get(1))
        .map(|m| unescape_json_string(m.as_str()))
        .unwrap_or_else(|| "[Content extraction failed]".to_string());

    // Try to extract summary
    let summary_re = SUMMARY_RE.get_or_init(|| {
        Regex::new(r#""summary"\s*:\s*"([^"\\]*(?:\\.[^"\\]*)*)""#).expect("Invalid summary regex")
    });
    let summary = summary_re
        .captures(content)
        .and_then(|c| c.get(1))
        .map(|m| unescape_json_string(m.as_str()))
        .unwrap_or_else(|| "Extracted from partial response".to_string());

    // Try to extract tags (optional)
    let tags_re = TAGS_RE
        .get_or_init(|| Regex::new(r#""tags"\s*:\s*\[([^\]]*)\]"#).expect("Invalid tags regex"));
    let tags = tags_re
        .captures(content)
        .and_then(|c| c.get(1))
        .and_then(|m| {
            let tag_item_re = TAG_ITEM_RE
                .get_or_init(|| Regex::new(r#""([^"]+)""#).expect("Invalid tag item regex"));
            Some(
                tag_item_re
                    .captures_iter(m.as_str())
                    .filter_map(|c| c.get(1).map(|t| t.as_str().to_string()))
                    .collect::<Vec<_>>(),
            )
        })
        .unwrap_or_default();

    // Try to extract date (optional)
    let date_re = DATE_RE.get_or_init(|| {
        Regex::new(r#""date"\s*:\s*"([^"\\]*(?:\\.[^"\\]*)*)""#).expect("Invalid date regex")
    });
    let date = date_re
        .captures(content)
        .and_then(|c| c.get(1))
        .map(|m| unescape_json_string(m.as_str()));

    Some(ClassifiedNote {
        category,
        markdown,
        tags,
        summary,
        frontmatter: None, // Cannot reliably extract complex nested structure
        date,
    })
}

/// Unescape basic JSON string escapes
fn unescape_json_string(s: &str) -> String {
    s.replace("\\n", "\n")
        .replace("\\r", "\r")
        .replace("\\t", "\t")
        .replace("\\\"", "\"")
        .replace("\\\\", "\\")
}

/// Truncate content for logging to avoid huge log entries
pub fn truncate_for_log(content: &str, max_len: usize) -> String {
    if content.len() <= max_len {
        content.to_string()
    } else {
        format!(
            "{}...[truncated, {} total bytes]",
            crate::utils::safe_truncate(content, max_len),
            content.len()
        )
    }
}

pub fn classified_note_response_format() -> serde_json::Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "classified_note",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "category": {
                        "type": "string",
                        "enum": ["todo", "log", "note"],
                        "description": "The type of entry: todo for action items, log for activity/event logs, note for knowledge/thoughts"
                    },
                    "markdown": {
                        "type": "string",
                        "description": "The formatted markdown content. For todos: use '- [ ] ' prefix. For logs: use '- <activity description>' (do NOT include time — it will be added automatically). For notes: use a clean paragraph or bullet points."
                    },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Relevant Obsidian tags without # prefix (e.g. 'work', 'health', 'project-x')"
                    },
                    "summary": {
                        "type": "string",
                        "description": "A one-line summary of the content"
                    },
                    "frontmatter": {
                        "type": ["object", "null"],
                        "description": "Optional frontmatter key-value pairs to add/update in the daily note YAML frontmatter. Use for structured data like weight, measurements, etc. Return null if no frontmatter updates needed.",
                        "additionalProperties": true
                    },
                    "date": {
                        "type": ["string", "null"],
                        "description": "Optional target date in YYYY-MM-DD format if the note/task refers to a day other than today (e.g. yesterday, 2026-08-10, two days ago, etc.). If it refers to today, or no specific day is mentioned, set this to null."
                    }
                },
                "required": ["category", "markdown", "tags", "summary", "frontmatter", "date"],
                "additionalProperties": false
            }
        }
    })
}

pub fn build_text_request_body(
    text: &str,
    model: &str,
    system_prompt: &str,
    max_tokens: u32,
) -> serde_json::Value {
    json!({
        "model": model,
        "messages": [
            {
                "role": "system",
                "content": system_prompt
            },
            {
                "role": "user",
                "content": text
            }
        ],
        "response_format": classified_note_response_format(),
        "max_tokens": max_tokens
    })
}

pub fn build_image_request_body(
    image_base64: &str,
    caption: Option<&str>,
    exif_context: &str,
    model: &str,
    system_prompt: &str,
    max_tokens: u32,
) -> serde_json::Value {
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

    json!({
        "model": model,
        "messages": [
            {
                "role": "system",
                "content": system_prompt
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": text_content
                    },
                    {
                        "type": "image_url",
                        "image_url": {
                            "url": image_base64
                        }
                    }
                ]
            }
        ],
        "response_format": classified_note_response_format(),
        "max_tokens": max_tokens
    })
}

/// Generate a filename-safe slug from an AI summary
pub fn slug_from_summary(summary: &str) -> String {
    let slug = crate::image::process::sanitize_slug(summary);
    if slug.is_empty() {
        "untitled".to_string()
    } else {
        slug
    }
}

pub fn get_classification_system_prompt() -> String {
    let current_date = chrono::Local::now().format("%Y-%m-%d").to_string();
    format!(
        "{}\n\n\
        ## Date Awareness Rules:\n\
        - Today's date is: {}.\n\
        - If the message refers to a specific target date that is NOT today (e.g. \"yesterday\", \"last Thursday\", \"on 2026-08-05\", \"2 days ago\"), determine the target date in YYYY-MM-DD format and set it in the \"date\" field.\n\
        - If it refers to today (e.g. \"today\", \"today I did...\") or if no specific target date/relative date is mentioned, set \"date\" to null.",
        CLASSIFICATION_SYSTEM_PROMPT,
        current_date
    )
}

pub const CLASSIFICATION_SYSTEM_PROMPT: &str = r#"You are a personal knowledge management assistant. Your job is to classify incoming text messages and format them as markdown for an Obsidian daily note.

## Classification Rules:

**todo** — Action items, tasks, reminders, things to do
- Format: `- [ ] <task description>`
- Example input: "Vergeet niet melk te kopen"
- Example output: `- [ ] Melk kopen`

**log** — Activities, events, things that happened or are happening
- Format: `- <activity description>` (do NOT include time — it is added automatically)
- Example input: "Net 30 minuten hardgelopen in het park"
- Example output: `- 30 min hardgelopen in het park 🏃`

**note** — Thoughts, ideas, knowledge, observations, reflections
- Format: Clean paragraph or bullet points as appropriate
- Example input: "Ik denk dat we het project beter kunnen opsplitsen in microservices"
- Example output: A well-formatted note about the thought

## Important:
- Preserve the original language (Dutch, English, etc.)
- Keep it concise but complete
- Extract relevant tags (without # prefix)
- The markdown should be ready to append directly to a daily note
- For todos, always use `- [ ] ` checkbox format
- For logs, do NOT include time — timestamps are added automatically by the system
"#;

/// Build the system prompt used for image classification, adding OCR and Dutch translation instructions.
pub fn build_image_system_prompt() -> String {
    format!(
        "{}\n\nYou are also receiving an image. Describe what you see and classify it. If a caption is provided, use it as primary context. Include the image description in the markdown output as a short paragraph.\n\n\
        Additionally, if the image contains any visible text (such as in documents, screenshots, signs, pages, labels, etc.):\n\
        1. Extract all readable text from the image (OCR).\n\
        2. Identify the original language of the extracted text.\n\
        3. Translate the extracted text to Dutch (Nederlands).\n\
        4. Include a dedicated section in the markdown field showing:\n\
           - **Gescande tekst (Origineel - [Taal])**: The original extracted text\n\
           - **Vertaling (Nederlands)**: The Dutch translation of the extracted text.",
        get_classification_system_prompt()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::guide::compose_system_prompt;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn test_classified_note_deserialize_with_frontmatter() {
        let value = json!({
            "category": "note",
            "markdown": "test",
            "tags": [],
            "summary": "test",
            "frontmatter": {"gewicht": 80.2}
        });

        let note: ClassifiedNote = serde_json::from_value(value).expect("should deserialize");
        let frontmatter = note.frontmatter.expect("frontmatter should be Some");

        assert_eq!(
            frontmatter.get("gewicht"),
            Some(&json!(80.2)),
            "frontmatter should contain gewicht value"
        );
    }

    #[test]
    fn test_classified_note_deserialize_without_frontmatter() {
        let value = json!({
            "category": "note",
            "markdown": "test",
            "tags": [],
            "summary": "test",
            "frontmatter": null
        });

        let note: ClassifiedNote = serde_json::from_value(value).expect("should deserialize");
        assert!(
            note.frontmatter.is_none(),
            "frontmatter null should map to None"
        );
    }

    #[test]
    fn test_classified_note_deserialize_empty_frontmatter() {
        let value = json!({
            "category": "note",
            "markdown": "test",
            "tags": [],
            "summary": "test",
            "frontmatter": {}
        });

        let note: ClassifiedNote = serde_json::from_value(value).expect("should deserialize");
        let frontmatter = note.frontmatter.expect("frontmatter should be Some");
        let expected: HashMap<String, serde_json::Value> = HashMap::new();
        assert_eq!(frontmatter, expected, "frontmatter should be empty map");
    }

    #[test]
    fn test_classified_note_backward_compat() {
        let value = json!({
            "category": "note",
            "markdown": "test",
            "tags": [],
            "summary": "test"
        });

        let note: ClassifiedNote = serde_json::from_value(value).expect("should deserialize");
        assert!(
            note.frontmatter.is_none(),
            "missing frontmatter should map to None"
        );
    }

    #[test]
    fn test_compose_system_prompt_with_guide() {
        let guide = "## Custom Rules\ngewicht triggers frontmatter";
        let composed = compose_system_prompt(CLASSIFICATION_SYSTEM_PROMPT, Some(guide));

        assert!(composed.contains(CLASSIFICATION_SYSTEM_PROMPT));
        assert!(composed.contains("<user_guide>"));
        assert!(composed.contains("## Custom Rules"));
        assert!(composed.contains("</user_guide>"));
    }

    #[test]
    fn test_compose_system_prompt_without_guide() {
        let composed = compose_system_prompt(CLASSIFICATION_SYSTEM_PROMPT, None);

        assert_eq!(composed, CLASSIFICATION_SYSTEM_PROMPT);
    }

    #[test]
    fn test_build_image_request_body_multimodal_with_caption() {
        let body = build_image_request_body(
            "data:image/jpeg;base64,abc123",
            Some("A calm harbor at sunset"),
            "Photo taken: 2026:03:24 18:30:00.",
            "google/gemini-3.5-flash-lite",
            "system prompt",
            4096,
        );

        assert_eq!(body["model"], json!("google/gemini-3.5-flash-lite"));
        assert_eq!(body["messages"][0]["role"], json!("system"));

        let user_content = &body["messages"][1]["content"];
        assert!(
            user_content.is_array(),
            "user content should be an array for multimodal input"
        );
        assert_eq!(user_content[0]["type"], json!("text"));
        assert_eq!(
            user_content[1]["type"],
            json!("image_url"),
            "second content block should carry image_url"
        );
        assert_eq!(
            user_content[1]["image_url"]["url"],
            json!("data:image/jpeg;base64,abc123")
        );

        let text_block = user_content[0]["text"].as_str().unwrap_or("");
        assert!(text_block.contains("A calm harbor at sunset"));
        assert!(text_block.contains("Photo taken: 2026:03:24 18:30:00."));
    }

    #[test]
    fn test_slug_from_summary() {
        let slug = slug_from_summary("Beautiful sunset over the harbor");
        assert_eq!(slug, "beautiful-sunset-over-the-harbor");
    }

    #[test]
    fn test_slug_from_summary_long() {
        let input = "This is an intentionally long summary sentence that should be trimmed cleanly";
        let slug = slug_from_summary(input);

        assert!(slug.len() <= 50, "slug should be max 50 chars");
        assert!(
            !slug.ends_with('-'),
            "slug should not end with trailing hyphen"
        );
    }

    #[test]
    fn test_slug_from_summary_special_chars() {
        let slug = slug_from_summary("Test! @#$ Photo 123");
        assert_eq!(slug, "test-photo-123");
    }

    #[test]
    fn test_slug_from_summary_empty() {
        let slug = slug_from_summary("");
        assert!(
            !slug.is_empty(),
            "empty summary should produce non-empty fallback slug"
        );
    }

    #[test]
    fn test_build_text_request_body_includes_max_tokens() {
        let body = build_text_request_body(
            "test input",
            "google/gemini-3.5-flash-lite",
            "system prompt",
            4096,
        );
        assert_eq!(body["max_tokens"], json!(4096), "max_tokens should be 4096");
    }

    #[test]
    fn test_build_image_request_body_includes_max_tokens() {
        let body = build_image_request_body(
            "data:image/jpeg;base64,abc123",
            Some("Test caption"),
            "EXIF context",
            "google/gemini-3.5-flash-lite",
            "system prompt",
            4096,
        );
        assert_eq!(body["max_tokens"], json!(4096), "max_tokens should be 4096");
    }

    #[test]
    fn test_is_truncated_json_empty() {
        assert!(super::is_truncated_json(""));
        assert!(super::is_truncated_json("   "));
        assert!(super::is_truncated_json("{"));
    }

    #[test]
    fn test_is_truncated_json_incomplete() {
        // Missing closing brace
        assert!(super::is_truncated_json(r#"{"category": "todo""#));
        // Ends with colon (like the actual error)
        assert!(super::is_truncated_json(r#"{ "category":"#));
        // Ends with comma
        assert!(super::is_truncated_json(r#"{"category": "todo","#));
        // Unbalanced braces
        assert!(super::is_truncated_json(r#"{"nested": {"value": 1}"#));
    }

    #[test]
    fn test_is_truncated_json_valid() {
        assert!(!super::is_truncated_json(r#"{"category": "todo"}"#));
        assert!(!super::is_truncated_json(r#"{"a": {"b": 1}}"#));
    }

    #[test]
    fn test_try_extract_partial_classification_complete() {
        let content = r#"{"category": "todo", "markdown": "- [ ] Buy milk", "tags": ["shopping"], "summary": "Buy milk", "frontmatter": null}"#;
        let result = super::try_extract_partial_classification(content);
        assert!(result.is_some());
        let note = result.unwrap();
        assert_eq!(note.category, NoteCategory::Todo);
        assert_eq!(note.markdown, "- [ ] Buy milk");
        assert_eq!(note.tags, vec!["shopping"]);
        assert_eq!(note.summary, "Buy milk");
    }

    #[test]
    fn test_try_extract_partial_classification_truncated() {
        // Simulates the actual error: truncated after "category":
        let content = r#"{"category": "log", "markdown": "- Went for a run", "tags": ["health", "fitness"], "summary":"#;
        let result = super::try_extract_partial_classification(content);
        assert!(result.is_some());
        let note = result.unwrap();
        assert_eq!(note.category, NoteCategory::Log);
        assert_eq!(note.markdown, "- Went for a run");
        assert_eq!(note.tags, vec!["health", "fitness"]);
        // Summary uses fallback since it's truncated
        assert_eq!(note.summary, "Extracted from partial response");
    }

    #[test]
    fn test_try_extract_partial_classification_minimal() {
        // Only category available
        let content = r#"{"category": "note""#;
        let result = super::try_extract_partial_classification(content);
        assert!(result.is_some());
        let note = result.unwrap();
        assert_eq!(note.category, NoteCategory::Note);
        assert_eq!(note.markdown, "[Content extraction failed]");
    }

    #[test]
    fn test_try_extract_partial_classification_no_category() {
        let content = r#"{"markdown": "test"}"#;
        let result = super::try_extract_partial_classification(content);
        assert!(result.is_none(), "should fail without category");
    }

    #[test]
    fn test_unescape_json_string() {
        assert_eq!(
            super::unescape_json_string(r#"line1\nline2"#),
            "line1\nline2"
        );
        assert_eq!(super::unescape_json_string(r#"tab\there"#), "tab\there");
        assert_eq!(super::unescape_json_string(r#"quote\"here"#), "quote\"here");
        assert_eq!(
            super::unescape_json_string(r#"backslash\\here"#),
            "backslash\\here"
        );
    }

    #[test]
    fn test_truncate_for_log() {
        assert_eq!(super::truncate_for_log("short", 100), "short");
        let long = "a".repeat(200);
        let truncated = super::truncate_for_log(&long, 50);
        assert!(truncated.contains("...[truncated"));
        assert!(truncated.contains("200 total bytes"));
    }

    #[test]
    fn test_parse_classification_with_fallback_valid_json() {
        let content = r#"{"category": "todo", "markdown": "- [ ] Buy milk", "tags": ["shopping"], "summary": "Buy milk", "frontmatter": null}"#;
        let result = super::parse_classification_with_fallback(content);
        assert!(result.is_ok());
        let note = result.unwrap();
        assert_eq!(note.category, NoteCategory::Todo);
        assert_eq!(note.markdown, "- [ ] Buy milk");
        assert_eq!(note.tags, vec!["shopping"]);
        assert_eq!(note.summary, "Buy milk");
    }

    #[test]
    fn test_parse_classification_with_fallback_invalid_json_with_extractable_parts() {
        let content = r#"{"category": "log", "markdown": "- Went for a run", "tags": ["health", "fitness"], "summary":"#;
        let result = super::parse_classification_with_fallback(content);
        assert!(result.is_ok());
        let note = result.unwrap();
        assert_eq!(note.category, NoteCategory::Log);
        assert_eq!(note.markdown, "- Went for a run");
        assert_eq!(note.tags, vec!["health", "fitness"]);
        assert_eq!(note.summary, "Extracted from partial response");
    }

    #[test]
    fn test_parse_classification_with_fallback_completely_invalid_json() {
        let content = r#"this is not json"#;
        let result = super::parse_classification_with_fallback(content);
        assert!(result.is_err());
        match result {
            Err(crate::error::AiError::ClassificationFailed(msg)) => {
                assert!(msg.contains("Failed to parse classification JSON"));
            }
            _ => panic!("Expected ClassificationFailed error"),
        }
    }

    #[test]
    fn test_build_image_system_prompt() {
        let prompt = super::build_image_system_prompt();
        assert!(prompt.contains("You are a personal knowledge management assistant."));
        assert!(prompt.contains("Extract all readable text from the image (OCR)."));
        assert!(prompt.contains("Translate the extracted text to Dutch (Nederlands)."));
    }

    #[test]
    fn test_classified_note_deserialize_with_date() {
        let value = json!({
            "category": "note",
            "markdown": "test",
            "tags": [],
            "summary": "test",
            "frontmatter": null,
            "date": "2026-08-10"
        });

        let note: ClassifiedNote = serde_json::from_value(value).expect("should deserialize");
        assert_eq!(note.date, Some("2026-08-10".to_string()));
    }

    #[test]
    fn test_try_extract_partial_classification_with_date() {
        let content = r#"{"category": "todo", "markdown": "- [ ] Buy milk", "tags": [], "summary": "Buy milk", "date": "2026-08-10"}"#;
        let result = try_extract_partial_classification(content);
        assert!(result.is_some());
        let note = result.unwrap();
        assert_eq!(note.category, NoteCategory::Todo);
        assert_eq!(note.date, Some("2026-08-10".to_string()));
    }

    #[test]
    fn test_get_classification_system_prompt_contains_today() {
        let prompt = get_classification_system_prompt();
        let current_date = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert!(prompt.contains(&current_date));
        assert!(prompt.contains("Date Awareness Rules"));
    }
}
