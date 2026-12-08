use crate::exclude::wildcard_match;
use crate::format::{FLAG_IS_DIR, MmapDatabase};
use crate::grams::{
    choseong_contains, contains_choseong_jamo, extract_query_grams, logical_name, normalize_key,
};
use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortKey {
    Name,
    Path,
    Size,
    Mtime,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    pub regex: bool,
    pub match_case: bool,
    pub match_path: bool,
    pub files_only: bool,
    pub folders_only: bool,
    pub limit: usize,
    pub sort: Option<SortKey>,
    pub descending: bool,
    pub scope: Option<String>,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: String::new(),
            regex: false,
            match_case: false,
            match_path: false,
            files_only: false,
            folders_only: false,
            limit: 100,
            sort: None,
            descending: false,
            scope: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchHit {
    pub path: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub size: u64,
    pub mtime: i64,
}

#[derive(Debug, Clone)]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    pub total: usize,
}

#[derive(Debug, Clone)]
enum Term {
    Text {
        raw: String,
        norm: String,
        wildcard: bool,
        in_path: bool,
        match_case: bool,
    },
    Ext(Vec<String>),
    SizeMin(u64),
    SizeMax(u64),
    Regex(Regex),
}

#[derive(Debug, Clone)]
struct Clause {
    negated: bool,
    term: Term,
}

fn parse_size_bytes(raw: &str) -> Option<u64> {
    let s = raw.trim().to_ascii_lowercase();
    let (num_str, mult) = if let Some(v) = s.strip_suffix("gb") {
        (v, 1024u64 * 1024 * 1024)
    } else if let Some(v) = s.strip_suffix("mb") {
        (v, 1024u64 * 1024)
    } else if let Some(v) = s.strip_suffix("kb") {
        (v, 1024u64)
    } else if let Some(v) = s.strip_suffix('b') {
        (v, 1u64)
    } else {
        (s.as_str(), 1u64)
    };
    num_str.parse::<u64>().ok().map(|n| n.saturating_mul(mult))
}

fn tokenize_query(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in input.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
            }
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn parse_groups(req: &SearchRequest) -> Vec<Vec<Clause>> {
    if req.regex {
        let norm_q = if req.match_case {
            req.query.clone()
        } else {
            normalize_key(&req.query)
        };
        if let Ok(re) = RegexBuilder::new(&norm_q)
            .case_insensitive(!req.match_case)
            .build()
        {
            return vec![vec![Clause {
                negated: false,
                term: Term::Regex(re),
            }]];
        }
        return Vec::new();
    }

    let tokens = tokenize_query(&req.query);
    if tokens.is_empty() {
        return Vec::new();
    }

    let mut groups: Vec<Vec<Clause>> = vec![Vec::new()];
    for token in tokens {
        if token == "OR" {
            if !groups.last().unwrap().is_empty() {
                groups.push(Vec::new());
            }
            continue;
        }
        let (negated, body) = match token.strip_prefix('!') {
            Some(rest) if !rest.is_empty() => (true, rest),
            _ => (false, token.as_str()),
        };

        let term = if let Some(exts) = body.strip_prefix("ext:") {
            let list = exts
                .split(';')
                .filter(|s| !s.is_empty())
                .map(|s| s.trim_start_matches('.').to_ascii_lowercase())
                .collect();
            Term::Ext(list)
        } else if let Some(sz) = body.strip_prefix("size:") {
            if let Some(rest) = sz.strip_prefix('>') {
                if let Some(b) = parse_size_bytes(rest) {
                    Term::SizeMin(b.saturating_add(1))
                } else {
                    continue;
                }
            } else if let Some(rest) = sz.strip_prefix('<') {
                if let Some(b) = parse_size_bytes(rest) {
                    Term::SizeMax(b.saturating_sub(1))
                } else {
                    continue;
                }
            } else if let Some(b) = parse_size_bytes(sz) {
                Term::SizeMin(b)
            } else {
                continue;
            }
        } else if let Some(pat) = body.strip_prefix("path:") {
            Term::Text {
                raw: pat.to_string(),
                norm: normalize_key(pat),
                wildcard: pat.contains('*') || pat.contains('?'),
                in_path: true,
                match_case: req.match_case,
            }
        } else if let Some(pat) = body.strip_prefix("case:") {
            Term::Text {
                raw: pat.to_string(),
                norm: normalize_key(pat),
                wildcard: pat.contains('*') || pat.contains('?'),
                in_path: req.match_path,
                match_case: true,
            }
        } else if let Some(pat) = body.strip_prefix("regex:") {
            if let Ok(re) = RegexBuilder::new(pat)
                .case_insensitive(!req.match_case)
                .build()
            {
                Term::Regex(re)
            } else {
                continue;
            }
        } else {
            Term::Text {
                raw: body.to_string(),
                norm: normalize_key(body),
                wildcard: body.contains('*') || body.contains('?'),
                in_path: req.match_path,
                match_case: req.match_case,
            }
        };

        groups.last_mut().unwrap().push(Clause { negated, term });
    }
    groups.retain(|g| !g.is_empty());
    groups
}

fn candidate_grams_for_group(group: &[Clause]) -> Vec<u64> {
    let mut grams = Vec::new();
    for clause in group {
        if clause.negated {
            continue;
        }
        match &clause.term {
            Term::Text {
                norm,
                wildcard,
                in_path,
                ..
            } if !in_path => {
                if *wildcard {
                    for seg in norm.split(['*', '?']) {
                        grams.extend(extract_query_grams(seg));
                    }
                } else {
                    grams.extend(extract_query_grams(norm));
                }
            }
            Term::Ext(exts) if exts.len() == 1 => {
                let dotted = format!(".{}", exts[0]);
                grams.extend(extract_query_grams(&dotted));
            }
            _ => {}
        }
    }
    grams.sort_unstable();
    grams.dedup();
    grams
}

fn narrow_candidates(db: &MmapDatabase, groups: &[Vec<Clause>]) -> Option<RoaringBitmap> {
    if groups.is_empty() {
        return None;
    }
    let mut union_map = RoaringBitmap::new();
    for group in groups {
        let grams = candidate_grams_for_group(group);
        if grams.is_empty() {
            return None;
        }
        let mut dir_entries = Vec::with_capacity(grams.len());
        for g in grams {
            match db.lookup_gram(g) {
                Some(entry) => dir_entries.push(entry),
                None => {
                    dir_entries.clear();
                    break;
                }
            }
        }
        if dir_entries.is_empty() {
            continue;
        }
        dir_entries.sort_unstable_by_key(|e| e.count);
        let mut group_map = db.load_posting(dir_entries[0]).ok()?;
        for entry in &dir_entries[1..] {
            if group_map.is_empty() {
                break;
            }
            let next = db.load_posting(*entry).ok()?;
            group_map &= next;
        }
        union_map |= group_map;
    }
    Some(union_map)
}

fn clause_matches(
    clause: &Clause,
    name: &str,
    name_norm: &str,
    path_lazy: &mut Option<String>,
    path_norm_lazy: &mut Option<String>,
    make_path: &dyn Fn() -> String,
    size_lazy: &dyn Fn() -> u64,
) -> bool {
    let matched = match &clause.term {
        Term::Text {
            raw,
            norm,
            wildcard,
            in_path,
            match_case,
        } => {
            if *in_path {
                let p = path_lazy.get_or_insert_with(make_path);
                if *match_case {
                    if *wildcard {
                        wildcard_match(raw, p)
                    } else {
                        p.contains(raw.as_str())
                    }
                } else {
                    let pn = path_norm_lazy.get_or_insert_with(|| normalize_key(p));
                    if *wildcard {
                        wildcard_match(norm, pn)
                    } else if contains_choseong_jamo(norm) {
                        pn.contains(norm.as_str()) || choseong_contains(norm, pn)
                    } else {
                        pn.contains(norm.as_str())
                    }
                }
            } else if *match_case {
                if *wildcard {
                    wildcard_match(raw, name)
                } else {
                    name.contains(raw.as_str())
                }
            } else if *wildcard {
                wildcard_match(norm, name_norm)
            } else if contains_choseong_jamo(norm) {
                name_norm.contains(norm.as_str()) || choseong_contains(norm, name_norm)
            } else {
                name_norm.contains(norm.as_str())
            }
        }
        Term::Ext(exts) => {
            if let Some((_, ext)) = name.rsplit_once('.') {
                let low = ext.to_ascii_lowercase();
                exts.iter().any(|e| e == &low)
            } else {
                false
            }
        }
        Term::SizeMin(min) => size_lazy() >= *min,
        Term::SizeMax(max) => size_lazy() <= *max,
        Term::Regex(re) => re.is_match(name_norm) || re.is_match(name),
    };
    if clause.negated {
        !matched
    } else {
        matched
    }
}

fn matches_entry(
    groups: &[Vec<Clause>],
    req: &SearchRequest,
    name: &str,
    is_dir: bool,
    make_path: &dyn Fn() -> String,
    size_lazy: &dyn Fn() -> u64,
) -> bool {
    if req.files_only && is_dir {
        return false;
    }
    if req.folders_only && !is_dir {
        return false;
    }
    let display_name = logical_name(name);
    let name_norm = normalize_key(display_name);
    let mut path_lazy: Option<String> = None;
    let mut path_norm_lazy: Option<String> = None;

    if let Some(scope) = req.scope.as_deref() {
        let p = path_lazy.get_or_insert_with(make_path);
        let trimmed = scope.trim_end_matches(['/', '\\']);
        #[cfg(windows)]
        let in_scope = {
            let p_low = p.to_ascii_lowercase();
            let t_low = trimmed.to_ascii_lowercase();
            p_low == t_low
                || p_low.starts_with(&format!("{t_low}\\"))
                || p_low.starts_with(&format!("{t_low}/"))
        };
        #[cfg(not(windows))]
        let in_scope = p == trimmed || p.starts_with(&format!("{trimmed}/"));
        if !in_scope {
            return false;
        }
    }

    if groups.is_empty() {
        return true;
    }

    for group in groups {
        let mut all_ok = true;
        for clause in group {
            if !clause_matches(
                clause,
                display_name,
                &name_norm,
                &mut path_lazy,
                &mut path_norm_lazy,
                make_path,
                size_lazy,
            ) {
                all_ok = false;
                break;
            }
        }
        if all_ok {
            return true;
        }
    }
    false
}

pub fn search_database(db: &MmapDatabase, req: &SearchRequest) -> SearchResponse {
    let groups = parse_groups(req);
    let need_all = req.sort.is_some() || req.limit == 0;
    let limit = if req.limit == 0 { usize::MAX } else { req.limit };

    let matched_ids: Vec<u32> = if let Some(bitmap) = narrow_candidates(db, &groups) {
        let mut ids = Vec::with_capacity(bitmap.len().min(limit as u64) as usize);
        for id in bitmap.iter() {
            let node = db.hot_node(id);
            let is_dir = (node.flags & FLAG_IS_DIR) != 0;
            let name = db.name_str(node);
            if matches_entry(
                &groups,
                req,
                name,
                is_dir,
                &|| db.full_path(id),
                &|| db.cold_meta(id).size,
            ) {
                ids.push(id);
                if !need_all && ids.len() >= limit {
                    break;
                }
            }
        }
        ids
    } else {
        let total_nodes = db.node_count();
        let found = AtomicUsize::new(0);
        let chunk_size = 8192u32;
        let num_chunks = total_nodes.div_ceil(chunk_size);
        let per_chunk: Vec<Vec<u32>> = (0..num_chunks)
            .into_par_iter()
            .map(|chunk_idx| {
                let mut local = Vec::new();
                if !need_all && found.load(Ordering::Relaxed) >= limit {
                    return local;
                }
                let start = chunk_idx * chunk_size;
                let end = (start + chunk_size).min(total_nodes);
                for id in start..end {
                    if !need_all && found.load(Ordering::Relaxed) >= limit {
                        break;
                    }
                    let node = db.hot_node(id);
                    let is_dir = (node.flags & FLAG_IS_DIR) != 0;
                    let name = db.name_str(node);
                    if matches_entry(
                        &groups,
                        req,
                        name,
                        is_dir,
                        &|| db.full_path(id),
                        &|| db.cold_meta(id).size,
                    ) {
                        local.push(id);
                        found.fetch_add(1, Ordering::Relaxed);
                    }
                }
                local
            })
            .collect();
        per_chunk.into_iter().flatten().collect()
    };

    let total = matched_ids.len();
    let mut hits: Vec<SearchHit> = matched_ids
        .into_iter()
        .map(|id| {
            let node = db.hot_node(id);
            let meta = db.cold_meta(id);
            let is_dir = (node.flags & FLAG_IS_DIR) != 0;
            SearchHit {
                path: db.full_path(id),
                name: db.name_str(node).to_string(),
                kind: if is_dir {
                    "folder".to_string()
                } else {
                    "file".to_string()
                },
                size: meta.size,
                mtime: meta.mtime_secs,
            }
        })
        .collect();

    if let Some(sort_key) = req.sort {
        hits.sort_by(|a, b| {
            let ord = match sort_key {
                SortKey::Name => a.name.cmp(&b.name),
                SortKey::Path => a.path.cmp(&b.path),
                SortKey::Size => a.size.cmp(&b.size),
                SortKey::Mtime => a.mtime.cmp(&b.mtime),
            };
            if req.descending {
                ord.reverse()
            } else {
                ord
            }
        });
    }

    if hits.len() > limit {
        hits.truncate(limit);
    }

    SearchResponse { hits, total }
}

pub fn matches_raw_entry(req: &SearchRequest, path: &str, name: &str, is_dir: bool, size: u64) -> bool {
    let groups = parse_groups(req);
    matches_entry(
        &groups,
        req,
        name,
        is_dir,
        &|| path.to_string(),
        &|| size,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{write_database, InputEntry, ROOT_PARENT};
    use tempfile::tempdir;
    use unicode_normalization::UnicodeNormalization;

    #[test]
    fn searches_with_trigrams_hangul_nfd_ext_not_and_or() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("q.ffdb");
        let nfd_name: String = "보안보고서.pdf".nfd().collect();
        let entries = vec![
            InputEntry {
                parent_id: ROOT_PARENT,
                name: "/work".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 0,
                name: nfd_name.clone(),
                is_dir: false,
                is_hidden: false,
                size: 5000,
                mtime_secs: 10,
            },
            InputEntry {
                parent_id: 0,
                name: "quarterly-report.docx".to_string(),
                is_dir: false,
                is_hidden: false,
                size: 2000,
                mtime_secs: 20,
            },
            InputEntry {
                parent_id: 0,
                name: "draft-report.txt".to_string(),
                is_dir: false,
                is_hidden: false,
                size: 100,
                mtime_secs: 30,
            },
        ];
        write_database(&db_path, &["/work".to_string()], &entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let r1 = search_database(
            &db,
            &SearchRequest {
                query: "보안".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r1.hits.len(), 1);
        assert_eq!(r1.hits[0].name, nfd_name);

        let r2 = search_database(
            &db,
            &SearchRequest {
                query: "report !draft ext:docx;pdf".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r2.hits.len(), 1);
        assert_eq!(r2.hits[0].name, "quarterly-report.docx");

        let r3 = search_database(
            &db,
            &SearchRequest {
                query: "보안 OR quarterly".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r3.hits.len(), 2);

        let r4 = search_database(
            &db,
            &SearchRequest {
                query: "ㅂㅇㅂㄱ".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r4.hits.len(), 1);
        assert_eq!(r4.hits[0].name, nfd_name);

        let r5 = search_database(
            &db,
            &SearchRequest {
                query: "보ㅇㅂㄱ ext:pdf".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r5.hits.len(), 1);
        assert_eq!(r5.hits[0].name, nfd_name);

        let r6 = search_database(
            &db,
            &SearchRequest {
                query: "ㅂ".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r6.hits.len(), 1);
        assert_eq!(r6.hits[0].name, nfd_name);
    }
}
