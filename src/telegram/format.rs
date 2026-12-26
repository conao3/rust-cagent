const TELEGRAM_LIMIT: usize = 4096;

/// `proofs/Cagent/Split.lean` models this function and proves that the chunks are non-empty, fit
/// into the limit, and add up to the text.
pub fn split_for_telegram(text: &str) -> Vec<&str> {
    if text.len() <= TELEGRAM_LIMIT || !text.is_ascii() {
        return split_with_limit(text, TELEGRAM_LIMIT);
    }

    // Each ASCII byte consumes exactly one UTF-16 unit.
    let mut remaining = text;
    let mut chunks = Vec::new();
    while remaining.len() > TELEGRAM_LIMIT {
        let end = remaining[..TELEGRAM_LIMIT]
            .rfind('\n')
            .map_or(TELEGRAM_LIMIT, |newline| newline + 1);
        chunks.push(&remaining[..end]);
        remaining = &remaining[end..];
    }
    chunks.push(remaining);
    chunks
}

/// The limit must be at least 2, the largest UTF-16 width of a character.
pub(crate) fn split_with_limit(text: &str, limit: usize) -> Vec<&str> {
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
                units > limit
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
    fn large_ascii_matches_the_utf16_splitter() {
        for text in [
            "x".repeat(TELEGRAM_LIMIT * 2),
            "x".repeat(TELEGRAM_LIMIT + 1),
            ("x".repeat(119) + "\n").repeat(100),
        ] {
            assert_eq!(
                split_for_telegram(&text),
                split_with_limit(&text, TELEGRAM_LIMIT)
            );
        }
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

    #[test]
    fn pbt_split_for_telegram_invariants() {
        let mut seed: u64 = 0x51a7_2026_1223_0001;
        let mut next_u64 = || {
            seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };

        const ATOMS: &[&str] = &[
            "a",
            " ",
            "\n",
            "\r\n",
            "漢字",
            "🚀",
            "🧪",
            "line-of-ascii-text-",
            "----------------------------------------------------------------",
        ];

        for case_idx in 0..300 {
            let target_len = match case_idx % 6 {
                0 => 0,
                1 => (next_u64() as usize) % 64,
                2 => 4090 + ((next_u64() as usize) % 20),
                3 => 8185 + ((next_u64() as usize) % 30),
                4 => (next_u64() as usize) % 10_000,
                _ => 4095,
            };
            let mut s = String::with_capacity(target_len + 64);
            while s.len() < target_len {
                let atom = ATOMS[(next_u64() as usize) % ATOMS.len()];
                s.push_str(atom);
            }

            let chunks = split_for_telegram(&s);
            if s.is_empty() {
                assert!(
                    chunks.is_empty(),
                    "case {case_idx}: empty string must yield 0 chunks"
                );
            } else {
                assert!(
                    chunks.iter().all(|chunk| !chunk.is_empty()),
                    "case {case_idx}: chunks must be non-empty"
                );
            }
            assert_eq!(
                chunks.concat(),
                s,
                "case {case_idx}: concatenation must reconstruct input losslessly"
            );
            assert!(
                chunks
                    .iter()
                    .all(|chunk| chunk.encode_utf16().count() <= TELEGRAM_LIMIT),
                "case {case_idx}: chunk exceeded UTF-16 budget"
            );
        }
    }
}
