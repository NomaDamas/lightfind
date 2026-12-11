use unicode_normalization::UnicodeNormalization;

pub const BIGRAM_TAG: u64 = 1u64 << 63;

const CHOSEONG_TABLE: [char; 19] = [
    'ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ', 'ㅋ',
    'ㅌ', 'ㅍ', 'ㅎ',
];

pub fn logical_name(raw: &str) -> &str {
    if raw.len() > 8 && raw.starts_with('.') && raw.ends_with(".icloud") {
        &raw[1..raw.len() - 7]
    } else {
        raw
    }
}

#[inline]
fn fold_multilingual_char(c: char) -> char {
    let cp = c as u32;
    if cp == 0x3000 {
        return ' ';
    }
    if (0xFF01..=0xFF5E).contains(&cp) {
        let ascii = ((cp - 0xFEE0) as u8) as char;
        return ascii.to_ascii_lowercase();
    }
    if (0x30A1..=0x30F6).contains(&cp) {
        return char::from_u32(cp - 0x60).unwrap_or(c);
    }
    c
}

#[inline]
pub fn hiragana_to_katakana(s: &str) -> Option<String> {
    let mut changed = false;
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let cp = c as u32;
        if (0x3041..=0x3096).contains(&cp) {
            out.push(char::from_u32(cp + 0x60).unwrap_or(c));
            changed = true;
        } else {
            out.push(c);
        }
    }
    if changed {
        Some(out)
    } else {
        None
    }
}

pub fn normalize_key(input: &str) -> String {
    if input.is_ascii() {
        return input.to_ascii_lowercase();
    }
    input
        .nfc()
        .map(fold_multilingual_char)
        .flat_map(char::to_lowercase)
        .collect()
}

#[inline]
pub fn is_compact_separator(c: char) -> bool {
    matches!(c, ' ' | '-' | '_' | '.' | '\u{3000}')
}

pub fn compact_key(normalized: &str) -> String {
    let mut out = String::with_capacity(normalized.len());
    for c in normalized.chars() {
        if !is_compact_separator(c) {
            out.push(c);
        }
    }
    out
}

#[inline]
pub fn syllable_to_choseong(c: char) -> Option<char> {
    let cp = c as u32;
    if (0xAC00..=0xD7A3).contains(&cp) {
        Some(CHOSEONG_TABLE[((cp - 0xAC00) / 588) as usize])
    } else if (0x1100..=0x1112).contains(&cp) {
        Some(CHOSEONG_TABLE[(cp - 0x1100) as usize])
    } else {
        None
    }
}

#[inline]
pub fn is_compat_choseong(c: char) -> bool {
    CHOSEONG_TABLE.contains(&c)
}

#[inline]
pub fn contains_choseong_jamo(s: &str) -> bool {
    s.chars().any(is_compat_choseong)
}

pub fn choseong_projection(nfc: &str) -> Option<String> {
    let mut has_syllable = false;
    for c in nfc.chars() {
        if syllable_to_choseong(c).is_some() {
            has_syllable = true;
            break;
        }
    }
    if !has_syllable {
        return None;
    }
    Some(
        nfc.chars()
            .map(|c| syllable_to_choseong(c).unwrap_or(c))
            .collect(),
    )
}

pub fn choseong_contains(pattern_nfc: &str, target_nfc: &str) -> bool {
    let p: Vec<char> = pattern_nfc.chars().collect();
    if p.is_empty() {
        return true;
    }
    let t: Vec<char> = target_nfc.chars().collect();
    if p.len() > t.len() {
        return false;
    }
    for start in 0..=(t.len() - p.len()) {
        let mut matched = true;
        for i in 0..p.len() {
            let pc = p[i];
            let tc = t[start + i];
            if pc != tc && !(is_compat_choseong(pc) && syllable_to_choseong(tc) == Some(pc)) {
                matched = false;
                break;
            }
        }
        if matched {
            return true;
        }
    }
    false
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

fn push_grams_for_str(s: &str, out: &mut Vec<u64>) {
    let chars: Vec<char> = s.chars().collect();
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
}

pub fn extract_grams_into(normalized: &str, out: &mut Vec<u64>) {
    out.clear();
    push_grams_for_str(normalized, out);
    if let Some(proj) = choseong_projection(normalized) {
        push_grams_for_str(&proj, out);
    }
    if normalized.chars().any(is_compact_separator) {
        let compact = compact_key(normalized);
        if compact.len() != normalized.len() {
            push_grams_for_str(&compact, out);
            if let Some(proj) = choseong_projection(&compact) {
                push_grams_for_str(&proj, out);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
}

pub fn extract_query_grams(raw: &str) -> Vec<u64> {
    let norm = normalize_key(raw);
    let mut grams = Vec::new();
    if contains_choseong_jamo(&norm) {
        let proj = choseong_projection(&norm).unwrap_or(norm);
        push_grams_for_str(&proj, &mut grams);
    } else {
        push_grams_for_str(&norm, &mut grams);
    }
    grams.sort_unstable();
    grams.dedup();
    grams
}

pub fn extract_legacy_kana_query_grams(norm: &str) -> Vec<u64> {
    let Some(kata) = hiragana_to_katakana(norm) else {
        return Vec::new();
    };
    let mut grams = Vec::new();
    push_grams_for_str(&kata, &mut grams);
    grams.sort_unstable();
    grams.dedup();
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
    fn normalizes_fullwidth_and_katakana_to_hiragana() {
        assert_eq!(normalize_key("ＡＰＰ　２０２６"), "app 2026");
        assert_eq!(normalize_key("ラーメン"), normalize_key("らーめん"));
        assert_eq!(normalize_key("東京　レポート"), "東京 れぽーと");
    }

    #[test]
    fn extracts_compact_grams_across_separators() {
        let mut entry_grams = Vec::new();
        extract_grams_into(&normalize_key("탕수육 짜장면.pdf"), &mut entry_grams);
        let joined_query = extract_query_grams("탕수육짜장면");
        assert!(!joined_query.is_empty());
        assert!(joined_query.iter().all(|g| entry_grams.contains(g)));

        let mut en_grams = Vec::new();
        extract_grams_into(&normalize_key("quarterly-report.docx"), &mut en_grams);
        let en_query = extract_query_grams("quarterlyreport");
        assert!(en_query.iter().all(|g| en_grams.contains(g)));
    }

    #[test]
    fn extracts_hangul_bigrams_for_two_char_words() {
        let grams = extract_query_grams("보안");
        assert_eq!(grams.len(), 1);
        assert_eq!(grams[0], pack_bigram('보', '안'));
    }

    #[test]
    fn extracts_choseong_bigrams_for_hangul_entries_and_queries() {
        let mut entry_grams = Vec::new();
        let nfd_entry: String = "보안계획서.pdf".nfd().collect();
        extract_grams_into(&normalize_key(&nfd_entry), &mut entry_grams);
        assert!(entry_grams.contains(&pack_bigram('ㅂ', 'ㅇ')));
        assert!(entry_grams.contains(&pack_trigram('ㅂ', 'ㅇ', 'ㄱ')));

        let pure_q = extract_query_grams("ㅂㅇㄱㅎ");
        assert!(pure_q.iter().all(|g| entry_grams.contains(g)));

        let mixed_q = extract_query_grams("보ㅇ");
        assert_eq!(mixed_q, vec![pack_bigram('ㅂ', 'ㅇ')]);
        assert!(entry_grams.contains(&mixed_q[0]));
    }

    #[test]
    fn choseong_contains_matches_pure_mixed_and_nfd() {
        let nfd: String = "보안계획서_2026.pdf".nfd().collect();
        let norm = normalize_key(&nfd);
        assert!(choseong_contains("ㅂㅇ", &norm));
        assert!(choseong_contains("ㅂㅇㄱㅎㅅ", &norm));
        assert!(choseong_contains("보ㅇㄱㅎ", &norm));
        assert!(choseong_contains("ㄱㅎㅅ_2026", &norm));
        assert!(!choseong_contains("ㄱㄱ", &norm));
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
