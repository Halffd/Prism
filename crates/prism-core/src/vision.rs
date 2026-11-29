//! Reading an image: OCR and image description.
//!
//! Two jobs turn pixels into text — pull the text out of a screenshot
//! (OCR), or say what the image shows (description). Both are the same
//! request to a vision-capable model with a different instruction, so
//! the difference is a prompt and nothing else: the wire shape, the
//! image encoding and the response parsing are shared and live here, so
//! every surface sends the same bytes and reads the same answer.
//!
//! The core owns the prompt (a surface must not invent its own) and the
//! message shape; hosts supply the image and drive the transport.

use crate::client::ChatMessage;

/// The instruction that turns a vision model into an OCR pass.
pub const OCR_PROMPT: &str = "Extract every piece of text visible in this image. \
Return only the text, in reading order, with no commentary.";

/// The instruction that turns a vision model into a description pass.
pub const DESCRIBE_PROMPT: &str = "Describe this image in detail: what it shows, \
the layout, and any text it carries.";

/// Which read an image request performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadTask {
    /// Pull the text out.
    Ocr,
    /// Say what the image shows.
    Describe,
}

impl ReadTask {
    /// The task's label, for a selector.
    pub fn label(&self) -> &'static str {
        match self {
            ReadTask::Ocr => "OCR",
            ReadTask::Describe => "Describe",
        }
    }

    /// The instruction the model is given.
    pub fn prompt(&self) -> &'static str {
        match self {
            ReadTask::Ocr => OCR_PROMPT,
            ReadTask::Describe => DESCRIBE_PROMPT,
        }
    }

    /// Every task, in selector order.
    pub fn all() -> &'static [ReadTask] {
        &[ReadTask::Ocr, ReadTask::Describe]
    }
}

/// The messages for one read request.
///
/// The image rides the core's vision shape — a text part followed by an
/// image part — so a host never hand-builds the multipart body. A
/// language hint is appended to the OCR prompt when given, because that
/// is the only task that has a use for one.
pub fn read_image_messages(
    task: ReadTask,
    image: &str,
    language: Option<&str>,
) -> Vec<ChatMessage> {
    let mut prompt = task.prompt().to_string();
    // Only OCR has a use for a language hint: a description is written
    // in the answer's own language anyway.
    if matches!(task, ReadTask::Ocr) {
        if let Some(language) = language.map(str::trim).filter(|l| !l.is_empty()) {
            prompt.push_str(&format!(" The text is in {language}."));
        }
    }
    vec![ChatMessage::with_images(
        "user",
        &prompt,
        vec![image.to_string()],
    )]
}

/// The completed text out of a chat-completion body.
///
/// Both tasks read the same shape: `choices[0].message.content`. A
/// provider that answers with an error object, an empty choice or a
/// non-text part is reported rather than returned as an empty string,
/// because an empty transcript is indistinguishable from a failed one.
pub fn completion_text(body: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("invalid JSON: {e}"))?;
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error");
        return Err(format!("provider error: {message}"));
    }
    let content = value
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"));
    let text = match content {
        Some(serde_json::Value::String(text)) => text.trim().to_string(),
        // Some providers answer with a parts array.
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("")
            .trim()
            .to_string(),
        _ => String::new(),
    };
    if text.is_empty() {
        return Err("the model returned no text".into());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_task_has_its_own_instruction() {
        assert_ne!(ReadTask::Ocr.prompt(), ReadTask::Describe.prompt());
        assert_eq!(ReadTask::Ocr.label(), "OCR");
        assert_eq!(ReadTask::Describe.label(), "Describe");
        assert_eq!(ReadTask::all().len(), 2);
        // OCR asks for text and nothing else.
        assert!(OCR_PROMPT.contains("text"));
        assert!(!OCR_PROMPT.contains("describe"));
    }

    #[test]
    fn the_image_rides_the_vision_message_shape() {
        let messages = read_image_messages(ReadTask::Ocr, "data:image/png;base64,QUJD", None);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].images, vec!["data:image/png;base64,QUJD"]);
        // The prompt is the instruction, not a hand-built body.
        assert!(messages[0].content.contains("Extract"));
        // The core's OpenAI-compat body carries the image part.
        let body = crate::client::stream_request_body(&crate::client::StreamRequest {
            base_url: String::new(),
            api_key: String::new(),
            model: "gpt-4o".into(),
            temperature: 0.0,
            messages,
            max_tokens: None,
            top_p: None,
            frequency_penalty: None,
            presence_penalty: None,
        });
        let parts = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,QUJD");
    }

    #[test]
    fn a_language_hint_rides_the_ocr_prompt() {
        let messages =
            read_image_messages(ReadTask::Ocr, "data:image/png;base64,QUJD", Some(" de "));
        assert!(
            messages[0].content.contains("The text is in de."),
            "{}",
            messages[0].content
        );
        // Description has no use for one, so it is not asked.
        let described =
            read_image_messages(ReadTask::Describe, "data:image/png;base64,QUJD", Some("de"));
        assert!(!described[0].content.contains("The text is in"));
    }

    #[test]
    fn a_completion_body_yields_its_text() {
        let body =
            r#"{"choices":[{"message":{"role":"assistant","content":"  Hello invoice  "}}]}"#;
        assert_eq!(completion_text(body).unwrap(), "Hello invoice");
    }

    #[test]
    fn a_parts_array_yields_its_text() {
        let body = r#"{"choices":[{"message":{"content":[{"type":"text","text":"line one"},{"type":"text","text":" line two"}]}}]}"#;
        assert_eq!(completion_text(body).unwrap(), "line one line two");
    }

    #[test]
    fn an_error_body_is_reported_not_returned_empty() {
        let body = r#"{"error":{"message":"model is not a vision model"}}"#;
        let err = completion_text(body).unwrap_err();
        assert!(err.contains("not a vision model"), "{err}");
    }

    #[test]
    fn an_empty_completion_is_an_error() {
        assert!(completion_text(r#"{"choices":[]}"#).is_err());
        assert!(completion_text(r#"{"choices":[{"message":{"content":""}}]}"#).is_err());
        assert!(completion_text("not json").is_err());
    }
}
