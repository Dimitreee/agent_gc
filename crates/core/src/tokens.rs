/// Rough token count: one token per four characters, rounded up.
pub fn estimate_tokens(text: &str) -> u32 {
    text.chars().count().div_ceil(4) as u32
}

/// Tokens for text Claude Code put in context, from its character count.
/// Calibrated against A/B measurements of real sessions: about 2.05
/// characters per token, rounded up.
pub fn measured_tokens(chars: usize) -> u32 {
    (chars * 100).div_ceil(205) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_characters_not_bytes() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("привет"), 2);
    }

    #[test]
    fn measured_tokens_uses_calibrated_ratio() {
        assert_eq!(measured_tokens(0), 0);
        assert_eq!(measured_tokens(205), 100);
        assert_eq!(measured_tokens(206), 101);
    }
}
