use crate::types::{Provider, UnifiedUsage};
use serde::{Deserialize, Serialize};

/// Per-million-token USD pricing for a model.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_per_mtok: f64,
    pub cached_input_per_mtok: f64,
    pub cache_write_per_mtok: f64,
    pub output_per_mtok: f64,
    pub context_window: u32,
}

impl ModelPricing {
    pub const FREE_LOCAL: Self = Self {
        input_per_mtok: 0.0,
        cached_input_per_mtok: 0.0,
        cache_write_per_mtok: 0.0,
        output_per_mtok: 0.0,
        context_window: 128_000,
    };
}

/// Look up USD pricing & context window for a given provider + model name.
pub fn lookup_model_pricing(provider: Provider, model: &str) -> ModelPricing {
    if provider == Provider::Ollama {
        return ModelPricing::FREE_LOCAL;
    }

    let m = model.to_ascii_lowercase();

    // Anthropic Claude family
    if m.contains("claude-opus-4") || m.contains("claude-4-opus") || m.contains("claude-3-opus") {
        return ModelPricing {
            input_per_mtok: 15.0,
            cached_input_per_mtok: 1.5,
            cache_write_per_mtok: 18.75,
            output_per_mtok: 75.0,
            context_window: 200_000,
        };
    }
    if m.contains("claude-sonnet-4")
        || m.contains("claude-4-sonnet")
        || m.contains("claude-3-7-sonnet")
        || m.contains("claude-3.7-sonnet")
        || m.contains("claude-3-5-sonnet")
        || m.contains("claude-3.5-sonnet")
        || m.contains("claude-sonnet")
    {
        return ModelPricing {
            input_per_mtok: 3.0,
            cached_input_per_mtok: 0.30,
            cache_write_per_mtok: 3.75,
            output_per_mtok: 15.0,
            context_window: 200_000,
        };
    }
    if m.contains("claude-3-5-haiku") || m.contains("claude-haiku-4") || m.contains("claude-haiku")
    {
        return ModelPricing {
            input_per_mtok: 0.80,
            cached_input_per_mtok: 0.08,
            cache_write_per_mtok: 1.00,
            output_per_mtok: 4.0,
            context_window: 200_000,
        };
    }

    // OpenAI GPT / o-series family
    if m.contains("gpt-4.1-nano") {
        return ModelPricing {
            input_per_mtok: 0.10,
            cached_input_per_mtok: 0.025,
            cache_write_per_mtok: 0.10,
            output_per_mtok: 0.40,
            context_window: 1_047_576,
        };
    }
    if m.contains("gpt-4.1-mini") {
        return ModelPricing {
            input_per_mtok: 0.40,
            cached_input_per_mtok: 0.10,
            cache_write_per_mtok: 0.40,
            output_per_mtok: 1.60,
            context_window: 1_047_576,
        };
    }
    if m.contains("gpt-4.1") {
        return ModelPricing {
            input_per_mtok: 2.0,
            cached_input_per_mtok: 0.50,
            cache_write_per_mtok: 2.0,
            output_per_mtok: 8.0,
            context_window: 1_047_576,
        };
    }
    if m.contains("gpt-4o-mini") {
        return ModelPricing {
            input_per_mtok: 0.15,
            cached_input_per_mtok: 0.075,
            cache_write_per_mtok: 0.15,
            output_per_mtok: 0.60,
            context_window: 128_000,
        };
    }
    if m.contains("gpt-4o") || m.contains("gpt-5") {
        return ModelPricing {
            input_per_mtok: 2.50,
            cached_input_per_mtok: 1.25,
            cache_write_per_mtok: 2.50,
            output_per_mtok: 10.0,
            context_window: 128_000,
        };
    }
    if m.starts_with("o3-mini") || m.starts_with("o4-mini") || m.starts_with("o1-mini") {
        return ModelPricing {
            input_per_mtok: 1.10,
            cached_input_per_mtok: 0.275,
            cache_write_per_mtok: 1.10,
            output_per_mtok: 4.40,
            context_window: 200_000,
        };
    }
    if m.starts_with("o1") || m.starts_with("o3") {
        return ModelPricing {
            input_per_mtok: 10.0,
            cached_input_per_mtok: 2.50,
            cache_write_per_mtok: 10.0,
            output_per_mtok: 40.0,
            context_window: 200_000,
        };
    }

    // DeepSeek (OpenAI-compatible)
    if m.contains("deepseek-reasoner") || m.contains("deepseek-r1") {
        return ModelPricing {
            input_per_mtok: 0.55,
            cached_input_per_mtok: 0.14,
            cache_write_per_mtok: 0.55,
            output_per_mtok: 2.19,
            context_window: 128_000,
        };
    }
    if m.contains("deepseek") {
        return ModelPricing {
            input_per_mtok: 0.27,
            cached_input_per_mtok: 0.07,
            cache_write_per_mtok: 0.27,
            output_per_mtok: 1.10,
            context_window: 128_000,
        };
    }

    // Google Gemini family
    if m.contains("gemini-2.5-pro") || m.contains("gemini-2.0-pro") || m.contains("gemini-1.5-pro")
    {
        return ModelPricing {
            input_per_mtok: 1.25,
            cached_input_per_mtok: 0.3125,
            cache_write_per_mtok: 1.25,
            output_per_mtok: 10.0,
            context_window: 1_048_576,
        };
    }
    if m.contains("gemini-2.5-flash")
        || m.contains("gemini-2.0-flash")
        || m.contains("gemini-1.5-flash")
        || m.contains("gemini")
    {
        return ModelPricing {
            input_per_mtok: 0.15,
            cached_input_per_mtok: 0.0375,
            cache_write_per_mtok: 0.15,
            output_per_mtok: 0.60,
            context_window: 1_048_576,
        };
    }

    // Sensible provider-level fallback
    match provider {
        Provider::Anthropic => ModelPricing {
            input_per_mtok: 3.0,
            cached_input_per_mtok: 0.30,
            cache_write_per_mtok: 3.75,
            output_per_mtok: 15.0,
            context_window: 200_000,
        },
        Provider::OpenAI => ModelPricing {
            input_per_mtok: 2.5,
            cached_input_per_mtok: 1.25,
            cache_write_per_mtok: 2.5,
            output_per_mtok: 10.0,
            context_window: 128_000,
        },
        Provider::Gemini => ModelPricing {
            input_per_mtok: 0.15,
            cached_input_per_mtok: 0.0375,
            cache_write_per_mtok: 0.15,
            output_per_mtok: 0.60,
            context_window: 1_048_576,
        },
        Provider::Ollama => ModelPricing::FREE_LOCAL,
    }
}

/// Compute USD cost for a turn given its normalized `UnifiedUsage`.
pub fn calculate_cost_usd(provider: Provider, model: &str, usage: &UnifiedUsage) -> f64 {
    if provider == Provider::Ollama {
        return 0.0;
    }
    let p = lookup_model_pricing(provider, model);
    let uncached = usage.uncached_input_tokens() as f64;
    let cached = usage.cached_input_tokens as f64;
    let cache_write = usage.cache_write_tokens as f64;
    let output = usage.output_tokens as f64;

    let cost = (uncached * p.input_per_mtok
        + cached * p.cached_input_per_mtok
        + cache_write * p.cache_write_per_mtok
        + output * p.output_per_mtok)
        / 1_000_000.0;

    // Round to 6 decimal places to avoid floating noise
    (cost * 1_000_000.0).round() / 1_000_000.0
}

/// Return the context window limit for a model (used by the ECharts red dashed threshold line).
pub fn model_context_window(provider: Provider, model: &str) -> u32 {
    lookup_model_pricing(provider, model).context_window
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_anthropic_cost_with_cache() {
        let usage = UnifiedUsage {
            // total input = 1000 uncached + 8000 cached + 1000 cache_write = 10000
            input_tokens: 10_000,
            cached_input_tokens: 8_000,
            cache_write_tokens: 1_000,
            output_tokens: 2_000,
            reasoning_tokens: 0,
        };
        let cost = calculate_cost_usd(Provider::Anthropic, "claude-3-7-sonnet-20250219", &usage);
        // uncached: 1000 * 3 / 1e6 = 0.003
        // cached: 8000 * 0.3 / 1e6 = 0.0024
        // write: 1000 * 3.75 / 1e6 = 0.00375
        // output: 2000 * 15 / 1e6 = 0.03
        // total = 0.03915
        assert!((cost - 0.03915).abs() < 1e-6, "got {cost}");
    }

    #[test]
    fn test_ollama_always_zero() {
        let usage = UnifiedUsage {
            input_tokens: 50_000,
            output_tokens: 4_000,
            ..Default::default()
        };
        assert_eq!(calculate_cost_usd(Provider::Ollama, "llama3.3", &usage), 0.0);
    }
}
