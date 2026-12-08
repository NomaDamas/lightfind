use unicode_normalization::UnicodeNormalization;

pub const BIGRAM_TAG: u64 = 1u64 << 63;

pub fn logical_name(raw: &str) -> &str {
    if raw.len() > 8 && raw.starts_with('.') && raw.ends_with(".icloud") {
        &raw[1..raw.len() - 7]
    } else {
        raw
    }
}

pub fn normalize_key(input: &str) -> String {
    if input.is_ascii() {
        return input.to_ascii_lowercase();
    }
    input.nfc().flat_map(char::to_lowercase).collect()
}

#[inline]
pub fn is_cjk_or_hangul(c: char) -> bool {
    let cp = c as u32;
    (0xAC00..=0xD7A3).contains(&cp)
        || (0x1100..=0x11FF).contains(&cp)
        || (0x3130..=0x318F).contains(&cp)
        || (0x4E00..=0x9FFF).contains(&cp)
        || (0x3400..=0x4DBF).contains(&cp)
        || (0x3040..=0x30FF).contains(&cp)
}

#[inline]
pub fn pack_trigram(a: char, b: char, c: char) -> u64 {
    ((a as u64) << 42) | ((b as u64) << 21) | (c as u64)
}

#[inline]
pub fn pack_bigram(a: char, b: char) -> u64 {
    BIGRAM_TAG | ((a as u64) << 21) | (b as u64)
}

pub fn extract_grams_into(normalized: &str, out: &mut Vec<u64>) {
    out.clear();
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() >= 3 {
        for window in chars.windows(3) {
            out.push(pack_trigram(window[0], window[1], window[2]));
        }
    }
    if chars.len() >= 2 {
        for window in chars.windows(2) {
            if is_cjk_or_hangul(window[0]) || is_cjk_or_hangul(window[1]) {
                out.push(pack_bigram(window[0], window[1]));
            }
        }
    }
    out.sort_unstable();
    out.dedup();
}

pub fn extract_query_grams(raw: &str) -> Vec<u64> {
    let norm = normalize_key(raw);
    let mut grams = Vec::new();
    extract_grams_into(&norm, &mut grams);
    grams
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_hangul_nfd_and_nfc_identically() {
        let nfc = "보안_Report.PDF";
        let nfd: String = nfc.nfd().collect();
        assert_ne!(nfc, nfd);
        assert_eq!(normalize_key(nfc), normalize_key(&nfd));
        assert_eq!(extract_query_grams(nfc), extract_query_grams(&nfd));
    }

    #[test]
    fn extracts_hangul_bigrams_for_two_char_words() {
        let grams = extract_query_grams("보안");
        assert_eq!(grams.len(), 1);
        assert_eq!(grams[0], pack_bigram('보', '안'));
    }

    #[test]
    fn extracts_ascii_trigrams_without_bigrams() {
        let grams = extract_query_grams("plan");
        assert_eq!(grams.len(), 2);
        assert!(grams.contains(&pack_trigram('p', 'l', 'a')));
        assert!(grams.contains(&pack_trigram('l', 'a', 'n')));
    }

    #[test]
    fn two_char_ascii_returns_no_grams() {
        assert!(extract_query_grams("ab").is_empty());
    }

    #[test]
    fn strips_icloud_stub_wrapper_for_logical_name() {
        assert_eq!(logical_name(".Quarterly Report.pdf.icloud"), "Quarterly Report.pdf");
        assert_eq!(logical_name(".보안문서.hwp.icloud"), "보안문서.hwp");
        assert_eq!(logical_name("normal.pdf"), "normal.pdf");
        assert_eq!(logical_name(".icloud"), ".icloud");
    }
}
