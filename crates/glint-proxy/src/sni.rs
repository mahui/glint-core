use std::collections::HashSet;
use std::sync::RwLock;

/// Built-in LLM API & Open Responses v2 gateway domains decrypted by Glint MITM (spec §3.1 Smart Pass-Through).
pub const BUILTIN_LLM_DOMAINS: &[&str] = &[
    "api.openai.com",
    "api.anthropic.com",
    "generativelanguage.googleapis.com",
    "api.deepseek.com",
    "openrouter.ai",
    "api.groq.com",
    "api.together.xyz",
    "api.mistral.ai",
    "api.x.ai",
    "api.moonshot.cn",
    "dashscope.aliyuncs.com",
    "ark.cn-beijing.volces.com",
    "api.fireworks.ai",
    "api.perplexity.ai",
    "api.cohere.com",
    "router.huggingface.co",
    "ai-gateway.vercel.sh",
    "bedrock-runtime.us-east-1.amazonaws.com",
    "bedrock-runtime.us-west-2.amazonaws.com",
    "bedrock-runtime.eu-west-1.amazonaws.com",
    "cloud.databricks.com",
    "azuredatabricks.net",
];

/// Built-in local LLM server ports decrypted/intercepted (Ollama, vLLM, LM Studio, llama.cpp).
pub const BUILTIN_LOCAL_LLM_PORTS: &[u16] = &[11434, 8000, 1234, 8080, 30000];

/// Dynamic SNI & host allowlist enforcing Smart Pass-Through (spec §3.1 & §7).
pub struct SniAllowlist {
    custom_domains: RwLock<HashSet<String>>,
    custom_local_ports: RwLock<HashSet<u16>>,
}

impl Default for SniAllowlist {
    fn default() -> Self {
        Self::new()
    }
}

impl SniAllowlist {
    pub fn new() -> Self {
        Self {
            custom_domains: RwLock::new(HashSet::new()),
            custom_local_ports: RwLock::new(HashSet::new()),
        }
    }

    pub fn add_domain(&self, domain_or_url: &str) {
        let host = extract_host(domain_or_url);
        if !host.is_empty() {
            self.custom_domains.write().unwrap().insert(host);
        }
    }

    pub fn set_custom_domains(&self, domains: Vec<String>) {
        let mut set = self.custom_domains.write().unwrap();
        set.clear();
        for d in domains {
            let h = extract_host(&d);
            if !h.is_empty() {
                set.insert(h);
            }
        }
    }

    pub fn list_custom_domains(&self) -> Vec<String> {
        let mut v: Vec<String> = self.custom_domains.read().unwrap().iter().cloned().collect();
        v.sort();
        v
    }

    pub fn add_local_port(&self, port: u16) {
        self.custom_local_ports.write().unwrap().insert(port);
    }

    /// Returns `true` ONLY if `host:port` is an allowlisted LLM endpoint; all other traffic is
    /// passed through untouched via raw TCP tunneling so SSL Pinning and system services never break.
    pub fn should_intercept(&self, host: &str, port: u16) -> bool {
        let h = host.trim().to_ascii_lowercase();
        if BUILTIN_LLM_DOMAINS
            .iter()
            .any(|d| h == *d || h.ends_with(&format!(".{d}")))
        {
            return true;
        }
        if (h == "127.0.0.1" || h == "localhost" || h == "::1")
            && (BUILTIN_LOCAL_LLM_PORTS.contains(&port)
                || self.custom_local_ports.read().unwrap().contains(&port))
        {
            return true;
        }
        let custom = self.custom_domains.read().unwrap();
        custom
            .iter()
            .any(|d| h == *d || h.ends_with(&format!(".{d}")))
    }
}

fn extract_host(input: &str) -> String {
    let trimmed = input.trim();
    if let Ok(url) = url::Url::parse(trimmed) {
        if let Some(h) = url.host_str() {
            return h.to_ascii_lowercase();
        }
    }
    trimmed
        .split('/')
        .next()
        .unwrap_or(trimmed)
        .split(':')
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase()
}

/// Extract SNI hostname directly from a raw TLS ClientHello record (if present).
pub fn parse_client_hello_sni(buf: &[u8]) -> Option<String> {
    // TLS record header: type(1)=0x16 Handshake, version(2), length(2)
    if buf.len() < 5 || buf[0] != 0x16 {
        return None;
    }
    let mut pos = 5usize;
    // Handshake header: type(1)=0x01 ClientHello, length(3)
    if buf.len() < pos + 4 || buf[pos] != 0x01 {
        return None;
    }
    pos += 4;
    // Version(2) + Random(32)
    if buf.len() < pos + 34 {
        return None;
    }
    pos += 34;
    // Session ID
    if buf.len() < pos + 1 {
        return None;
    }
    let sid_len = buf[pos] as usize;
    pos += 1 + sid_len;
    // Cipher suites
    if buf.len() < pos + 2 {
        return None;
    }
    let cs_len = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
    pos += 2 + cs_len;
    // Compression methods
    if buf.len() < pos + 1 {
        return None;
    }
    let comp_len = buf[pos] as usize;
    pos += 1 + comp_len;
    // Extensions length
    if buf.len() < pos + 2 {
        return None;
    }
    let ext_total = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
    pos += 2;
    let ext_end = (pos + ext_total).min(buf.len());

    while pos + 4 <= ext_end {
        let ext_type = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let ext_len = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
        pos += 4;
        if pos + ext_len > ext_end {
            break;
        }
        // 0x0000 = server_name (SNI)
        if ext_type == 0x0000 && ext_len >= 5 {
            let mut sni_pos = pos + 2; // skip server_name_list_length
            while sni_pos + 3 <= pos + ext_len {
                let name_type = buf[sni_pos];
                let name_len = u16::from_be_bytes([buf[sni_pos + 1], buf[sni_pos + 2]]) as usize;
                sni_pos += 3;
                if name_type == 0x00 && sni_pos + name_len <= pos + ext_len {
                    return std::str::from_utf8(&buf[sni_pos..sni_pos + name_len])
                        .ok()
                        .map(|s| s.to_string());
                }
                sni_pos += name_len;
            }
        }
        pos += ext_len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sni_allowlist_smart_passthrough() {
        let list = SniAllowlist::new();
        assert!(list.should_intercept("api.anthropic.com", 443));
        assert!(list.should_intercept("api.openai.com", 443));
        assert!(list.should_intercept("generativelanguage.googleapis.com", 443));
        assert!(list.should_intercept("127.0.0.1", 11434));
        // Non-LLM domains MUST pass through untouched
        assert!(!list.should_intercept("github.com", 443));
        assert!(!list.should_intercept("apple.com", 443));
        assert!(!list.should_intercept("127.0.0.1", 5432));

        // User custom base URL support
        list.add_domain("https://relay.mycompany.dev/v1");
        assert!(list.should_intercept("relay.mycompany.dev", 443));
    }
}
