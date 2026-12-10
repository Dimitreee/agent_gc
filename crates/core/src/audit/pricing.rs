//! Bundled API list prices (USD per 1M tokens) for cost-equivalent and
//! cost-weighted bucket calculations. Offline-only.

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelPrice {
    pub input: f64,
    pub cache_write: f64,
    pub cache_read: f64,
    pub output: f64,
}

impl ModelPrice {
    pub fn turn_cost(
        &self,
        input: u64,
        cache_write: u64,
        cache_read: u64,
        output: u64,
    ) -> (f64, f64, f64, f64) {
        (
            input as f64 * self.input / 1_000_000.0,
            cache_write as f64 * self.cache_write / 1_000_000.0,
            cache_read as f64 * self.cache_read / 1_000_000.0,
            output as f64 * self.output / 1_000_000.0,
        )
    }
}

/// Prefix-matched list prices (USD per 1M tokens).
/// Anthropic cache write = 1.25x input, cache read = 0.1x input.
/// Gemini / OpenAI cached input = ~0.25x / 0.1x input.
pub fn lookup(model: &str) -> Option<ModelPrice> {
    let m = model.trim().to_ascii_lowercase();
    if m.is_empty() || m == "<synthetic>" {
        return None;
    }
    // Strip provider prefixes like "anthropic/" or "openai/" or "google/".
    let m = m.rsplit('/').next().unwrap_or(&m);

    if m.starts_with("claude-opus") || m.contains("opus") && m.starts_with("claude") {
        // Opus 4.5 / 4.6 / 5.x list price ($5 in / $25 out or $15/$75 for older 4/4.1).
        if m.starts_with("claude-opus-4-0")
            || m.starts_with("claude-opus-4-1")
            || m.starts_with("claude-3-opus")
        {
            return Some(ModelPrice {
                input: 15.0,
                cache_write: 18.75,
                cache_read: 1.5,
                output: 75.0,
            });
        }
        return Some(ModelPrice {
            input: 5.0,
            cache_write: 6.25,
            cache_read: 0.5,
            output: 25.0,
        });
    }
    if m.starts_with("claude-sonnet") || m.contains("sonnet") && m.starts_with("claude") {
        return Some(ModelPrice {
            input: 3.0,
            cache_write: 3.75,
            cache_read: 0.3,
            output: 15.0,
        });
    }
    if m.starts_with("claude-haiku") || m.contains("haiku") && m.starts_with("claude") {
        return Some(ModelPrice {
            input: 1.0,
            cache_write: 1.25,
            cache_read: 0.1,
            output: 5.0,
        });
    }
    if m.starts_with("gemini-") {
        if m.contains("flash-lite") {
            return Some(ModelPrice {
                input: 0.10,
                cache_write: 0.10,
                cache_read: 0.025,
                output: 0.40,
            });
        }
        if m.contains("flash") {
            return Some(ModelPrice {
                input: 0.30,
                cache_write: 0.30,
                cache_read: 0.075,
                output: 2.50,
            });
        }
        return Some(ModelPrice {
            input: 1.25,
            cache_write: 1.25,
            cache_read: 0.3125,
            output: 10.0,
        });
    }
    if m.starts_with("gpt-5")
        || m.starts_with("gpt-4")
        || m.starts_with("o3")
        || m.starts_with("o4")
    {
        if m.contains("mini") || m.contains("nano") {
            return Some(ModelPrice {
                input: 0.25,
                cache_write: 0.25,
                cache_read: 0.025,
                output: 2.0,
            });
        }
        return Some(ModelPrice {
            input: 2.0,
            cache_write: 2.0,
            cache_read: 0.5,
            output: 8.0,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_claude_gemini_openai_prefixes() {
        assert!(lookup("claude-opus-5-5-medium").is_some());
        assert!(lookup("claude-sonnet-4-6").is_some());
        assert!(lookup("claude-haiku-4-5").is_some());
        assert!(lookup("gemini-2.5-pro").is_some());
        assert!(lookup("gpt-5").is_some());
        assert!(lookup("custom-local-llm").is_none());
    }
}
