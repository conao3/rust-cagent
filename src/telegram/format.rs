const TELEGRAM_LIMIT: usize = 4096;

pub fn split_for_telegram(text: &str) -> Vec<&str> {
    let mut remaining = text;
    let mut chunks = Vec::new();
    while !remaining.is_empty() {
        // Use a UTF-16 budget, conservatively keeping each chunk within either Telegram
        // character-count convention without splitting a UTF-8 code point.
        let mut units = 0;
        let boundary = remaining
            .char_indices()
            .find(|(_, ch)| {
                units += ch.len_utf16();
                units > TELEGRAM_LIMIT
            })
            .map(|(byte, _)| byte);
        let end = match boundary {
            Some(boundary) => remaining[..boundary]
                .rfind('\n')
                .map_or(boundary, |newline| newline + 1),
            None => remaining.len(),
        };
        let (chunk, rest) = remaining.split_at(end);
        chunks.push(chunk);
        remaining = rest;
    }
    chunks
}

pub fn non_blank_chunks(text: &str) -> Vec<&str> {
    split_for_telegram(text)
        .into_iter()
        .filter(|chunk| !chunk.trim().is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunking_preserves_unicode_and_respects_the_limit() {
        let text = format!("{}🚀\n{}", "x".repeat(4095), "字".repeat(4100));
        let chunks = split_for_telegram(&text);
        assert!(chunks.len() > 1);
        assert_eq!(chunks.concat(), text);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.encode_utf16().count() <= TELEGRAM_LIMIT)
        );
    }

    #[test]
    fn chunking_prefers_newlines_and_avoids_empty_messages() {
        let text = format!("header\n{}", "x".repeat(4096));
        assert_eq!(split_for_telegram(&text), ["header\n", &text[7..]]);
        assert!(split_for_telegram("").is_empty());
    }

    #[test]
    fn non_blank_chunks_skips_whitespace_only_and_newline_flood_chunks() {
        assert!(non_blank_chunks("   \t  ").is_empty());
        assert!(non_blank_chunks(&"\n".repeat(5000)).is_empty());

        let trailing_ws = format!("{}\n   \n\t ", "x".repeat(4095));
        let filtered = non_blank_chunks(&trailing_ws);
        assert_eq!(filtered.len(), 1);
        assert!(!filtered[0].trim().is_empty());
    }
}
