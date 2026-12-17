use crate::delta::DeltaLayer;
use crate::format::{FLAG_IS_DIR, MmapDatabase};
use crate::grams::{
    choseong_contains, compact_key, contains_choseong_jamo, is_cjk_or_hangul, logical_name,
    normalize_key,
};
use crate::query::lookup_term_bitmap;
use crate::rank::is_noise_path_with_roots;
use crate::scanner::clean_path_string;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

pub const DEFAULT_IDF_LIMIT: usize = 15;
pub const DEFAULT_MAX_DF_RATIO: f64 = 0.5;
const MIN_CORPUS_FOR_DF_CAP: usize = 20;
const WEIGHT_BASENAME_BOUNDARY: f64 = 1.5;
const WEIGHT_BASENAME_SUBSTRING: f64 = 1.0;
const WEIGHT_PATH_ONLY: f64 = 0.6;
const NOISE_PATH_MULTIPLIER: f64 = 0.35;

fn default_idf_limit() -> usize {
    DEFAULT_IDF_LIMIT
}

fn default_max_df_ratio() -> f64 {
    DEFAULT_MAX_DF_RATIO
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdfSearchRequest {
    pub terms: Vec<String>,
    #[serde(default)]
    pub files_only: bool,
    #[serde(default)]
    pub folders_only: bool,
    #[serde(default)]
    pub match_path: bool,
    #[serde(default = "default_idf_limit")]
    pub limit: usize,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default = "default_max_df_ratio")]
    pub max_df_ratio: f64,
}

impl Default for IdfSearchRequest {
    fn default() -> Self {
        Self {
            terms: Vec::new(),
            files_only: false,
            folders_only: false,
            match_path: false,
            limit: DEFAULT_IDF_LIMIT,
            scope: None,
            max_df_ratio: DEFAULT_MAX_DF_RATIO,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IdfSearchHit {
    pub path: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub size: u64,
    pub mtime: i64,
    pub score: f64,
    pub matched: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdfSearchResponse {
    pub hits: Vec<IdfSearchHit>,
    pub total: usize,
    pub corpus_files: usize,
    pub term_df: BTreeMap<String, usize>,
}

struct NormalizedTerm {
    raw: String,
    norm: String,
    compact: String,
    has_choseong: bool,
}

struct CandidateMatch {
    path: String,
    name: String,
    is_dir: bool,
    size: u64,
    mtime: i64,
    weight: f64,
}

struct AccumulatedHit {
    path: String,
    name: String,
    is_dir: bool,
    size: u64,
    mtime: i64,
    score: f64,
    matched: Vec<String>,
}

fn is_token_boundary(ch: char) -> bool {
    !ch.is_alphanumeric()
}

fn has_boundary_match(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let end = idx + needle.len();
        let before_ok = idx == 0
            || haystack[..idx]
                .chars()
                .next_back()
                .is_none_or(is_token_boundary);
        let after_ok = end == haystack.len()
            || haystack[end..]
                .chars()
                .next()
                .is_none_or(is_token_boundary);
        if before_ok && after_ok {
            return true;
        }
        start = idx + needle.chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn name_match_weight(term: &NormalizedTerm, name_norm: &str) -> Option<f64> {
    if term.has_choseong {
        if name_norm.contains(&term.norm) || choseong_contains(&term.norm, name_norm) {
            return Some(WEIGHT_BASENAME_SUBSTRING);
        }
        let cn = compact_key(name_norm);
        if cn.contains(&term.compact) || choseong_contains(&term.compact, &cn) {
            return Some(WEIGHT_BASENAME_SUBSTRING);
        }
        return None;
    }
    if name_norm.contains(&term.norm) {
        if has_boundary_match(name_norm, &term.norm) {
            return Some(WEIGHT_BASENAME_BOUNDARY);
        }
        return Some(WEIGHT_BASENAME_SUBSTRING);
    }
    if term.compact.chars().count() >= 3 || term.compact.chars().any(is_cjk_or_hangul) {
        let cn = compact_key(name_norm);
        if cn.contains(&term.compact) {
            return Some(WEIGHT_BASENAME_SUBSTRING);
        }
    }
    None
}

fn path_match_weight(term: &NormalizedTerm, path_norm: &str) -> Option<f64> {
    if term.has_choseong {
        if path_norm.contains(&term.norm) || choseong_contains(&term.norm, path_norm) {
            return Some(WEIGHT_PATH_ONLY);
        }
        return None;
    }
    if path_norm.contains(&term.norm) {
        return Some(WEIGHT_PATH_ONLY);
    }
    None
}

fn prepare_scope_prefixes(scope: Option<&str>) -> Vec<String> {
    let Some(raw) = scope else {
        return Vec::new();
    };
    let mut raw_variants = vec![clean_path_string(Path::new(raw))];
    if let Ok(canon) = std::fs::canonicalize(raw) {
        let s = clean_path_string(&canon);
        if !raw_variants.contains(&s) {
            raw_variants.push(s);
        }
    }
    let mut out = Vec::new();
    for v in raw_variants {
        let norm = normalize_key(v.trim_end_matches(['/', '\\']));
        if !norm.is_empty() && !out.contains(&norm) {
            out.push(norm);
        }
    }
    out
}

fn in_scope(path: &str, scope_prefixes: &[String]) -> bool {
    if scope_prefixes.is_empty() {
        return true;
    }
    let path_norm = normalize_key(path);
    for prefix in scope_prefixes {
        #[cfg(windows)]
        let matched = path_norm == *prefix
            || path_norm.starts_with(&format!("{prefix}\\"))
            || path_norm.starts_with(&format!("{prefix}/"));
        #[cfg(not(windows))]
        let matched = path_norm == *prefix || path_norm.starts_with(&format!("{prefix}/"));
        if matched {
            return true;
        }
    }
    false
}

fn normalize_terms(raw_terms: &[String]) -> Vec<NormalizedTerm> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in raw_terms {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let norm = normalize_key(trimmed);
        if norm.is_empty() || !seen.insert(norm.clone()) {
            continue;
        }
        let compact = compact_key(&norm);
        let has_choseong = contains_choseong_jamo(&norm);
        out.push(NormalizedTerm {
            raw: trimmed.to_string(),
            norm,
            compact,
            has_choseong,
        });
    }
    out
}

fn collect_term_matches(
    db: &MmapDatabase,
    delta: Option<&DeltaLayer>,
    req: &IdfSearchRequest,
    scope_prefixes: &[String],
    term: &NormalizedTerm,
) -> Vec<CandidateMatch> {
    let mut matches = Vec::new();
    let mut seen_paths = HashSet::new();

    let evaluate_node = |id: u32, matches: &mut Vec<CandidateMatch>, seen: &mut HashSet<String>| {
        let node = db.hot_node(id);
        let is_dir = (node.flags & FLAG_IS_DIR) != 0;
        if req.files_only && is_dir {
            return;
        }
        if req.folders_only && !is_dir {
            return;
        }
        let raw_name = db.name_str(node);
        let display_name = logical_name(raw_name);
        let name_norm = normalize_key(display_name);
        let mut weight = name_match_weight(term, &name_norm);
        if weight.is_none() && !req.match_path {
            return;
        }
        let path = db.full_path(id);
        if let Some(d) = delta
            && (d.is_tombstoned(&path) || d.is_upserted(&path))
        {
            return;
        }
        if !in_scope(&path, scope_prefixes) {
            return;
        }
        if weight.is_none() && req.match_path {
            let path_norm = normalize_key(&path);
            weight = path_match_weight(term, &path_norm);
        }
        let Some(w) = weight else {
            return;
        };
        if !seen.insert(path.clone()) {
            return;
        }
        let cold = db.cold_meta(id);
        matches.push(CandidateMatch {
            path,
            name: display_name.to_string(),
            is_dir,
            size: cold.size,
            mtime: cold.mtime_secs,
            weight: w,
        });
    };

    if !req.match_path
        && let Some(bitmap) = lookup_term_bitmap(db, &term.norm)
    {
        for id in bitmap.iter() {
            evaluate_node(id, &mut matches, &mut seen_paths);
        }
    } else {
        for id in 0..db.node_count() {
            evaluate_node(id, &mut matches, &mut seen_paths);
        }
    }

    if let Some(d) = delta {
        for hit in d.upserted_hits() {
            let is_dir = hit.kind == "folder";
            if req.files_only && is_dir {
                continue;
            }
            if req.folders_only && !is_dir {
                continue;
            }
            if !in_scope(&hit.path, scope_prefixes) {
                continue;
            }
            let display_name = logical_name(&hit.name);
            let name_norm = normalize_key(display_name);
            let mut weight = name_match_weight(term, &name_norm);
            if weight.is_none() && req.match_path {
                let path_norm = normalize_key(&hit.path);
                weight = path_match_weight(term, &path_norm);
            }
            let Some(w) = weight else {
                continue;
            };
            if !seen_paths.insert(hit.path.clone()) {
                continue;
            }
            matches.push(CandidateMatch {
                path: hit.path.clone(),
                name: display_name.to_string(),
                is_dir,
                size: hit.size,
                mtime: hit.mtime,
                weight: w,
            });
        }
    }

    matches
}

pub fn idf_search_database(db: &MmapDatabase, req: &IdfSearchRequest) -> IdfSearchResponse {
    idf_search_with_delta(db, None, req)
}

pub fn idf_search_with_delta(
    db: &MmapDatabase,
    delta: Option<&DeltaLayer>,
    req: &IdfSearchRequest,
) -> IdfSearchResponse {
    let header = db.header();
    let base_population = if req.files_only {
        header.file_count as usize
    } else if req.folders_only {
        header.folder_count as usize
    } else {
        (header.file_count + header.folder_count) as usize
    };
    let delta_added = delta.map_or(0, |d| {
        d.upserted_hits()
            .filter(|h| {
                let is_dir = h.kind == "folder";
                !(req.files_only && is_dir) && !(req.folders_only && !is_dir)
            })
            .count()
    });
    let corpus_files = base_population.saturating_add(delta_added);
    let terms = normalize_terms(&req.terms);
    let mut term_df = BTreeMap::new();
    if terms.is_empty() || corpus_files == 0 {
        return IdfSearchResponse {
            hits: Vec::new(),
            total: 0,
            corpus_files,
            term_df,
        };
    }

    let n = corpus_files as f64;
    let max_ratio = if req.max_df_ratio.is_finite() && req.max_df_ratio > 0.0 {
        req.max_df_ratio.min(1.0)
    } else {
        DEFAULT_MAX_DF_RATIO
    };
    let scope_prefixes = prepare_scope_prefixes(req.scope.as_deref());
    let mut accumulated: HashMap<String, AccumulatedHit> = HashMap::new();

    for term in &terms {
        let candidates = collect_term_matches(db, delta, req, &scope_prefixes, term);
        let df = candidates.len();
        term_df.insert(term.raw.clone(), df);
        if df == 0 {
            continue;
        }
        if corpus_files >= MIN_CORPUS_FOR_DF_CAP && (df as f64) / n > max_ratio {
            continue;
        }
        let idf = (1.0 + n / (df as f64 + 1.0)).ln();
        for cand in candidates {
            let contribution = idf * cand.weight;
            match accumulated.get_mut(&cand.path) {
                Some(existing) => {
                    existing.score += contribution;
                    existing.matched.push(term.raw.clone());
                }
                None => {
                    accumulated.insert(
                        cand.path.clone(),
                        AccumulatedHit {
                            path: cand.path,
                            name: cand.name,
                            is_dir: cand.is_dir,
                            size: cand.size,
                            mtime: cand.mtime,
                            score: contribution,
                            matched: vec![term.raw.clone()],
                        },
                    );
                }
            }
        }
    }

    let roots = db.roots();
    let mut hits: Vec<IdfSearchHit> = accumulated
        .into_values()
        .map(|entry| {
            let noise_mult = if is_noise_path_with_roots(&entry.path, entry.is_dir, roots) {
                NOISE_PATH_MULTIPLIER
            } else {
                1.0
            };
            let score = ((entry.score * noise_mult) * 10_000.0).round() / 10_000.0;
            IdfSearchHit {
                path: entry.path,
                name: entry.name,
                kind: if entry.is_dir {
                    "folder".to_string()
                } else {
                    "file".to_string()
                },
                size: entry.size,
                mtime: entry.mtime,
                score,
                matched: entry.matched,
            }
        })
        .collect();

    let total = hits.len();
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.matched.len().cmp(&a.matched.len()))
            .then_with(|| b.mtime.cmp(&a.mtime))
            .then_with(|| a.path.cmp(&b.path))
    });
    if req.limit > 0 && hits.len() > req.limit {
        hits.truncate(req.limit);
    }

    IdfSearchResponse {
        hits,
        total,
        corpus_files,
        term_df,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exclude::ExcludeRules;
    use crate::format::write_database;
    use crate::scanner::scan_roots;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn rare_term_beats_high_df_noise_term_and_multi_term_stacks() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("docs");
        fs::create_dir_all(&root).unwrap();
        for i in 0..25 {
            fs::write(root.join(format!("meeting-2026-{i:02}.txt")), "x").unwrap();
        }
        fs::write(root.join("escrow-addendum.pdf"), "x").unwrap();
        fs::write(root.join("escrow-addendum-2026.pdf"), "x").unwrap();

        let scanned = scan_roots(std::slice::from_ref(&root), &ExcludeRules::default());
        let db_path = dir.path().join("idx.lfdb");
        write_database(&db_path, &scanned.roots, &scanned.entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let resp = idf_search_database(
            &db,
            &IdfSearchRequest {
                terms: vec![
                    "2026".to_string(),
                    "meeting".to_string(),
                    "escrow".to_string(),
                    "addendum".to_string(),
                ],
                files_only: true,
                limit: 5,
                ..Default::default()
            },
        );
        assert_eq!(resp.hits.len(), 2);
        assert_eq!(resp.term_df["2026"], 26);
        assert_eq!(resp.term_df["meeting"], 25);
        assert_eq!(resp.term_df["escrow"], 2);
        assert_eq!(resp.term_df["addendum"], 2);
        assert!(resp.hits.iter().all(|h| h.name.contains("escrow")));
    }

    #[test]
    fn small_corpus_keeps_high_ratio_terms_instead_of_dropping_everything() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("small");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("refund-policy.txt"), "x").unwrap();
        fs::write(root.join("refund-guide.txt"), "x").unwrap();

        let scanned = scan_roots(std::slice::from_ref(&root), &ExcludeRules::default());
        let db_path = dir.path().join("small.lfdb");
        write_database(&db_path, &scanned.roots, &scanned.entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let resp = idf_search_database(
            &db,
            &IdfSearchRequest {
                terms: vec!["refund".to_string()],
                files_only: true,
                limit: 5,
                ..Default::default()
            },
        );
        assert_eq!(resp.hits.len(), 2);
    }

    #[test]
    fn scope_prefix_strips_windows_verbatim_prefix() {
        let prefixes = prepare_scope_prefixes(Some(r"\\?\C:\Users\Finance\"));
        assert_eq!(prefixes, vec![r"c:\users\finance".to_string()]);
    }
}
