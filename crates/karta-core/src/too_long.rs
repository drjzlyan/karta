//! Telling from a provider's error that the conversation is too long for the
//! model. There is no common code for it.

/// OpenAI's code; what servers for open models say; and Claude's words.
const WAYS: [&str; 7] = [
    "context_length_exceeded",
    "context length",
    "context window",
    "context limit",
    "context size",
    "prompt is too long",
    "too many tokens",
];

pub fn too_long(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}").to_lowercase();
    // A limit per minute also counts tokens.
    !text.contains("returned 429") && (text.contains("returned 413") || WAYS.iter().any(|w| text.contains(w)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_ways_to_say_it() {
        let says = |text: &str| too_long(&anyhow::anyhow!("{text}"));
        for yes in [
            "x returned 413 Payload Too Large: ",
            r#"x returned 400 Bad Request: {"error": {"code": "context_length_exceeded"}}"#,
            "x returned 400 Bad Request: This model's maximum context length is 131072 tokens",
            "x returned 400 Bad Request: the request exceeds the available context size",
            "x returned 400 Bad Request: input length and `max_tokens` exceed context limit: 9 + 9 > 10",
            "OpenAI failed: Your input exceeds the context window of this model",
            "x returned 400 Bad Request: prompt is too long: 210000 tokens > 200000 maximum",
        ] {
            assert!(says(yes), "{yes}");
        }
        for no in [
            "x returned 429 Too Many Requests: too many tokens per minute",
            "x returned 400 Bad Request: bad tool",
            "the answer got too long and was cut off; ask for it in smaller parts",
            "x returned 503 Service Unavailable: ",
        ] {
            assert!(!says(no), "{no}");
        }
    }
}
