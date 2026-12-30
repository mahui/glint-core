use std::sync::OnceLock;
use tiktoken_rs::{cl100k_base, CoreBPE};

fn bpe() -> Option<&'static CoreBPE> {
    static BPE: OnceLock<Option<CoreBPE>> = OnceLock::new();
    BPE.get_or_init(|| cl100k_base().ok()).as_ref()
}

/// Locally count tokens using `tiktoken-rs` (`cl100k_base`), with a deterministic fast fallback.
pub fn count_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    if let Some(encoder) = bpe() {
        encoder.encode_with_special_tokens(text).len() as u32
    } else {
        glint_protocol::fast_estimate_tokens(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tiktoken_counts_schema() {
        let schema = r#"{"name":"read_file","description":"Read a file from disk","input_schema":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}"#;
        let tokens = count_tokens(schema);
        assert!(tokens > 15 && tokens < 80, "unexpected token count {tokens}");
    }
}
