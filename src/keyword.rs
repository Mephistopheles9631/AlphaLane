pub fn text_contains_keywords(text: &str, keywords: &[String]) -> bool {
    if keywords.is_empty() {
        return true;
    }

    let text_lc = text.to_ascii_lowercase();
    keywords
        .iter()
        .map(|k| k.to_ascii_lowercase())
        .any(|needle| text_lc.contains(&needle))
}

#[cfg(test)]
mod tests {
    use super::text_contains_keywords;

    #[test]
    fn matches_any_keyword() {
        let keywords = vec!["token".to_string(), "buy".to_string()];
        assert!(text_contains_keywords("new BUY signal", &keywords));
        assert!(!text_contains_keywords("nothing useful", &keywords));
    }
}
