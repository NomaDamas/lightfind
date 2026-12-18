use crate::exclude::wildcard_match;
use crate::format::{FLAG_IS_DIR, MmapDatabase};
use crate::grams::{
    choseong_contains, compact_key, contains_choseong_jamo, extract_legacy_kana_query_grams,
    extract_query_grams, is_cjk_or_hangul, logical_name, normalize_key,
};
use crate::rank::{
    is_noise_path_with_roots, node_depth, path_depth, score_hot, upgrade_full_rank, FullRankKey,
    HotRankKey, LazyNoiseCache, NodeClassTable,
};
use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::BinaryHeap;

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

pub(crate) fn lookup_term_bitmap(db: &MmapDatabase, norm: &str) -> Option<RoaringBitmap> {
    let grams = extract_query_grams(norm);
    if grams.is_empty() {
        return None;
    }
    let mut present = Vec::with_capacity(grams.len());
    for g in &grams {
        if let Some(entry) = db.lookup_gram(*g) {
            present.push(entry);
        }
    }
    let primary = if present.is_empty() {
        None
    } else {
        present.sort_unstable_by_key(|e| e.count);
        let mut map = db.load_posting(present[0]).ok()?;
        for entry in &present[1..] {
            if map.is_empty() {
                break;
            }
            let next = db.load_posting(*entry).ok()?;
            map &= next;
        }
        Some(map)
    };

    let legacy_kana_grams = extract_legacy_kana_query_grams(norm);
    let legacy_kana = if legacy_kana_grams.is_empty() {
        None
    } else {
        let mut k_present = Vec::with_capacity(legacy_kana_grams.len());
        for g in &legacy_kana_grams {
            if let Some(entry) = db.lookup_gram(*g) {
                k_present.push(entry);
            }
        }
        if k_present.is_empty() {
            None
        } else {
            k_present.sort_unstable_by_key(|e| e.count);
            let mut kmap = db.load_posting(k_present[0]).ok()?;
            for entry in &k_present[1..] {
                if kmap.is_empty() {
                    break;
                }
                let next = db.load_posting(*entry).ok()?;
                kmap &= next;
            }
            Some(kmap)
        }
    };

    match (primary, legacy_kana) {
        (Some(mut a), Some(b)) => {
            a |= b;
            Some(a)
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => Some(RoaringBitmap::new()),
    }
}

fn narrow_group_bitmap(db: &MmapDatabase, group: &[Clause]) -> Option<RoaringBitmap> {
    let mut group_map: Option<RoaringBitmap> = None;
    for clause in group {
        if clause.negated {
            continue;
        }
        let clause_map = match &clause.term {
            Term::Text {
                norm,
                wildcard,
                in_path,
                ..
            } if !in_path => {
                if *wildcard {
                    let mut wmap: Option<RoaringBitmap> = None;
                    for seg in norm.split(['*', '?']) {
                        if let Some(bm) = lookup_term_bitmap(db, seg) {
                            wmap = Some(match wmap {
                                Some(mut cur) => {
                                    cur &= bm;
                                    cur
                                }
                                None => bm,
                            });
                        }
                    }
                    wmap
                } else {
                    lookup_term_bitmap(db, norm)
                }
            }
            Term::Ext(exts) if exts.len() == 1 => {
                let dotted = format!(".{}", exts[0]);
                lookup_term_bitmap(db, &dotted)
            }
            _ => None,
        };
        if let Some(bm) = clause_map {
            group_map = Some(match group_map {
                Some(mut cur) => {
                    cur &= bm;
                    cur
                }
                None => bm,
            });
            if group_map.as_ref().is_some_and(RoaringBitmap::is_empty) {
                return group_map;
            }
        }
    }
    group_map
}

fn narrow_candidates(db: &MmapDatabase, groups: &[Vec<Clause>]) -> Option<RoaringBitmap> {
    if groups.is_empty() {
        return None;
    }
    let mut union_map = RoaringBitmap::new();
    for group in groups {
        let group_map = narrow_group_bitmap(db, group)?;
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
                name_norm.contains(norm.as_str())
                    || choseong_contains(norm, name_norm)
                    || {
                        let cn = compact_key(name_norm);
                        let ct = compact_key(norm);
                        cn.contains(ct.as_str()) || choseong_contains(&ct, &cn)
                    }
            } else if name_norm.contains(norm.as_str()) {
                true
            } else {
                let ct = compact_key(norm);
                if ct.chars().count() >= 3 || ct.chars().any(is_cjk_or_hangul) {
                    let cn = compact_key(name_norm);
                    cn.contains(ct.as_str())
                } else {
                    false
                }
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

fn extract_positive_terms_from_groups(groups: &[Vec<Clause>]) -> Vec<String> {
    let mut terms = Vec::new();
    for group in groups {
        for clause in group {
            if clause.negated {
                continue;
            }
            if let Term::Text {
                norm,
                wildcard,
                in_path,
                ..
            } = &clause.term
                && !*in_path
                && !*wildcard
                && !norm.is_empty()
                && !terms.contains(norm)
            {
                terms.push(norm.clone());
            }
        }
    }
    terms
}

pub fn extract_positive_name_terms(req: &SearchRequest) -> Vec<String> {
    let groups = parse_groups(req);
    extract_positive_terms_from_groups(&groups)
}

pub fn sort_hits_by_key(hits: &mut [SearchHit], sort_key: SortKey, descending: bool) {
    hits.sort_by(|a, b| {
        let ord = match sort_key {
            SortKey::Name => a.name.cmp(&b.name),
            SortKey::Path => a.path.cmp(&b.path),
            SortKey::Size => a.size.cmp(&b.size),
            SortKey::Mtime => a.mtime.cmp(&b.mtime),
        };
        if descending {
            ord.reverse()
        } else {
            ord
        }
    });
}

pub fn rank_search_hits(hits: &mut [SearchHit], req: &SearchRequest) {
    rank_search_hits_with_roots(hits, req, &[]);
}

pub fn rank_search_hits_with_roots(hits: &mut [SearchHit], req: &SearchRequest, roots: &[String]) {
    if let Some(sort_key) = req.sort {
        sort_hits_by_key(hits, sort_key, req.descending);
        return;
    }
    let positive_terms = extract_positive_name_terms(req);
    hits.sort_by(|a, b| {
        let ka = hit_full_rank(a, &positive_terms, roots);
        let kb = hit_full_rank(b, &positive_terms, roots);
        kb.cmp(&ka).then_with(|| a.path.cmp(&b.path))
    });
}

fn hit_full_rank(hit: &SearchHit, positive_terms: &[String], roots: &[String]) -> FullRankKey {
    let is_dir = hit.kind == "folder";
    let normal_zone = !is_noise_path_with_roots(&hit.path, is_dir, roots);
    let hot = score_hot(&hit.name, is_dir, normal_zone, positive_terms);
    let depth = path_depth(&hit.path);
    upgrade_full_rank(hot, is_dir, hit.size, depth, hit.mtime)
}

#[inline]
fn push_top_k(heap: &mut BinaryHeap<Reverse<(HotRankKey, Reverse<u32>)>>, key: HotRankKey, id: u32, cap: usize) {
    let item = Reverse((key, Reverse(id)));
    if heap.len() < cap {
        heap.push(item);
    } else if let Some(min_item) = heap.peek()
        && item.0 > min_item.0
    {
        heap.pop();
        heap.push(item);
    }
}

fn eval_ranked_slice(
    db: &MmapDatabase,
    groups: &[Vec<Clause>],
    req: &SearchRequest,
    positive_terms: &[String],
    ids: &[u32],
    classes: Option<&NodeClassTable>,
    pool_limit: usize,
) -> (Vec<(HotRankKey, u32)>, usize) {
    let mut heap: BinaryHeap<Reverse<(HotRankKey, Reverse<u32>)>> =
        BinaryHeap::with_capacity(pool_limit.min(ids.len()) + 1);
    let mut local_cache = if classes.is_none() {
        Some(LazyNoiseCache::with_capacity(256))
    } else {
        None
    };
    let mut matched = 0usize;

    for &id in ids {
        let node = db.hot_node(id);
        let is_dir = (node.flags & FLAG_IS_DIR) != 0;
        let name = db.name_str(node);
        if matches_entry(
            groups,
            req,
            name,
            is_dir,
            &|| db.full_path(id),
            &|| db.cold_meta(id).size,
        ) {
            matched += 1;
            let normal_zone = match classes {
                Some(table) => table.is_normal(id),
                None => local_cache.as_mut().unwrap().is_normal(db, id),
            };
            let key = score_hot(name, is_dir, normal_zone, positive_terms);
            push_top_k(&mut heap, key, id, pool_limit);
        }
    }

    let items = heap.into_iter().map(|Reverse((k, Reverse(id)))| (k, id)).collect();
    (items, matched)
}

fn search_database_ranked(
    db: &MmapDatabase,
    groups: &[Vec<Clause>],
    req: &SearchRequest,
    classes: Option<&NodeClassTable>,
) -> SearchResponse {
    let limit = req.limit;
    let pool_limit = limit.saturating_mul(4).clamp(64, 512).max(limit);
    let positive_terms = extract_positive_terms_from_groups(groups);

    let (pool, total): (Vec<(HotRankKey, u32)>, usize) = if let Some(bitmap) = narrow_candidates(db, groups) {
        if bitmap.len() <= 8_192 {
            let mut heap: BinaryHeap<Reverse<(HotRankKey, Reverse<u32>)>> =
                BinaryHeap::with_capacity(pool_limit.min(bitmap.len() as usize) + 1);
            let mut local_cache = if classes.is_none() {
                Some(LazyNoiseCache::with_capacity(256))
            } else {
                None
            };
            let mut matched = 0usize;
            for id in bitmap.iter() {
                let node = db.hot_node(id);
                let is_dir = (node.flags & FLAG_IS_DIR) != 0;
                let name = db.name_str(node);
                if matches_entry(
                    groups,
                    req,
                    name,
                    is_dir,
                    &|| db.full_path(id),
                    &|| db.cold_meta(id).size,
                ) {
                    matched += 1;
                    let normal_zone = match classes {
                        Some(table) => table.is_normal(id),
                        None => local_cache.as_mut().unwrap().is_normal(db, id),
                    };
                    let key = score_hot(name, is_dir, normal_zone, &positive_terms);
                    push_top_k(&mut heap, key, id, pool_limit);
                }
            }
            let items = heap.into_iter().map(|Reverse((k, Reverse(id)))| (k, id)).collect();
            (items, matched)
        } else {
            let all_ids: Vec<u32> = bitmap.iter().collect();
            let parts: Vec<(Vec<(HotRankKey, u32)>, usize)> = all_ids
                .par_chunks(4096)
                .map(|chunk| {
                    eval_ranked_slice(db, groups, req, &positive_terms, chunk, classes, pool_limit)
                })
                .collect();
            let mut merged_heap: BinaryHeap<Reverse<(HotRankKey, Reverse<u32>)>> =
                BinaryHeap::with_capacity(pool_limit + 1);
            let mut total = 0usize;
            for (items, count) in parts {
                total += count;
                for (key, id) in items {
                    push_top_k(&mut merged_heap, key, id, pool_limit);
                }
            }
            let items = merged_heap
                .into_iter()
                .map(|Reverse((k, Reverse(id)))| (k, id))
                .collect();
            (items, total)
        }
    } else {
        let total_nodes = db.node_count();
        let chunk_size = 8192u32;
        let num_chunks = total_nodes.div_ceil(chunk_size);
        let parts: Vec<(Vec<(HotRankKey, u32)>, usize)> = (0..num_chunks)
            .into_par_iter()
            .map(|chunk_idx| {
                let start = chunk_idx * chunk_size;
                let end = (start + chunk_size).min(total_nodes);
                let mut heap: BinaryHeap<Reverse<(HotRankKey, Reverse<u32>)>> =
                    BinaryHeap::with_capacity(pool_limit.min((end - start) as usize) + 1);
                let mut local_cache = if classes.is_none() {
                    Some(LazyNoiseCache::with_capacity(256))
                } else {
                    None
                };
                let mut matched = 0usize;
                for id in start..end {
                    let node = db.hot_node(id);
                    let is_dir = (node.flags & FLAG_IS_DIR) != 0;
                    let name = db.name_str(node);
                    if matches_entry(
                        groups,
                        req,
                        name,
                        is_dir,
                        &|| db.full_path(id),
                        &|| db.cold_meta(id).size,
                    ) {
                        matched += 1;
                        let normal_zone = match classes {
                            Some(table) => table.is_normal(id),
                            None => local_cache.as_mut().unwrap().is_normal(db, id),
                        };
                        let key = score_hot(name, is_dir, normal_zone, &positive_terms);
                        push_top_k(&mut heap, key, id, pool_limit);
                    }
                }
                let items = heap.into_iter().map(|Reverse((k, Reverse(id)))| (k, id)).collect();
                (items, matched)
            })
            .collect();
        let mut merged_heap: BinaryHeap<Reverse<(HotRankKey, Reverse<u32>)>> =
            BinaryHeap::with_capacity(pool_limit + 1);
        let mut total = 0usize;
        for (items, count) in parts {
            total += count;
            for (key, id) in items {
                push_top_k(&mut merged_heap, key, id, pool_limit);
            }
        }
        let items = merged_heap
            .into_iter()
            .map(|Reverse((k, Reverse(id)))| (k, id))
            .collect();
        (items, total)
    };

    let mut ranked: Vec<(FullRankKey, u32)> = pool
        .into_iter()
        .map(|(hot, id)| {
            let node = db.hot_node(id);
            let meta = db.cold_meta(id);
            let is_dir = (node.flags & FLAG_IS_DIR) != 0;
            let depth = node_depth(db, id);
            (upgrade_full_rank(hot, is_dir, meta.size, depth, meta.mtime_secs), id)
        })
        .collect();

    ranked.sort_by(|(ka, ida), (kb, idb)| kb.cmp(ka).then_with(|| ida.cmp(idb)));
    if ranked.len() > limit {
        ranked.truncate(limit);
    }

    let hits: Vec<SearchHit> = ranked
        .into_iter()
        .map(|(_, id)| {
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

    SearchResponse { hits, total }
}

pub fn search_database(db: &MmapDatabase, req: &SearchRequest) -> SearchResponse {
    search_database_with_classes(db, req, None)
}

pub fn search_database_with_classes(
    db: &MmapDatabase,
    req: &SearchRequest,
    classes: Option<&NodeClassTable>,
) -> SearchResponse {
    let groups = parse_groups(req);
    if req.sort.is_none() && req.limit > 0 {
        return search_database_ranked(db, &groups, req, classes);
    }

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
            }
        }
        ids
    } else {
        let total_nodes = db.node_count();
        let chunk_size = 8192u32;
        let num_chunks = total_nodes.div_ceil(chunk_size);
        let per_chunk: Vec<Vec<u32>> = (0..num_chunks)
            .into_par_iter()
            .map(|chunk_idx| {
                let mut local = Vec::new();
                let start = chunk_idx * chunk_size;
                let end = (start + chunk_size).min(total_nodes);
                for id in start..end {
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
        sort_hits_by_key(&mut hits, sort_key, req.descending);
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

    #[test]
    fn ranks_meaningful_prefix_and_external_ssd_above_noise_and_random_names() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("rank.lfdb");
        let mut entries = vec![
            InputEntry {
                parent_id: ROOT_PARENT,
                name: "/".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 0,
                name: "System".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 0,
                name: "Users".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 2,
                name: "alice".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 3,
                name: "Desktop".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 0,
                name: "Volumes".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 5,
                name: "SSD2".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 6,
                name: "archive".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
        ];

        for i in 0..150 {
            entries.push(InputEntry {
                parent_id: 1,
                name: format!("sys_apple_{i}.plist"),
                is_dir: false,
                is_hidden: false,
                size: 512,
                mtime_secs: 1000 + i,
            });
        }
        entries.push(InputEntry {
            parent_id: 4,
            name: "sdfegdsappefasdx.json".to_string(),
            is_dir: false,
            is_hidden: false,
            size: 1024,
            mtime_secs: 2000,
        });
        entries.push(InputEntry {
            parent_id: 7,
            name: "apple.pdf".to_string(),
            is_dir: false,
            is_hidden: false,
            size: 4096,
            mtime_secs: 500,
        });
        entries.push(InputEntry {
            parent_id: 4,
            name: "my_app_notes.md".to_string(),
            is_dir: false,
            is_hidden: false,
            size: 2048,
            mtime_secs: 500,
        });

        write_database(&db_path, &["/".to_string()], &entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let res = search_database(
            &db,
            &SearchRequest {
                query: "app".to_string(),
                limit: 5,
                ..Default::default()
            },
        );
        assert_eq!(res.hits.len(), 5);
        assert_eq!(res.hits[0].path, "/Volumes/SSD2/archive/apple.pdf");
        assert_eq!(res.hits[1].path, "/Users/alice/Desktop/my_app_notes.md");
        assert_eq!(res.hits[2].path, "/Users/alice/Desktop/sdfegdsappefasdx.json");
        assert!(res.total >= 153);
    }

    #[test]
    fn still_finds_system_files_when_no_user_matches_exist() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("sys.lfdb");
        let entries = vec![
            InputEntry {
                parent_id: ROOT_PARENT,
                name: "/".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 0,
                name: "System".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 1,
                name: "launchd_daemon.plist".to_string(),
                is_dir: false,
                is_hidden: false,
                size: 100,
                mtime_secs: 10,
            },
        ];
        write_database(&db_path, &["/".to_string()], &entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let res = search_database(
            &db,
            &SearchRequest {
                query: "launchd_daemon".to_string(),
                limit: 10,
                ..Default::default()
            },
        );
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].name, "launchd_daemon.plist");
    }

    #[test]
    fn parallel_large_candidate_pool_and_explicit_sort_work_correctly() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("large.lfdb");
        let mut entries = vec![
            InputEntry { parent_id: ROOT_PARENT, name: "/".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 0, name: "System".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 0, name: "Volumes".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 2, name: "SSD1".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
        ];
        for i in 0..9_000 {
            entries.push(InputEntry {
                parent_id: 1,
                name: format!("xapp_noise_{i:05}.plist"),
                is_dir: false,
                is_hidden: false,
                size: 100 + i as u64,
                mtime_secs: 100 + i as i64,
            });
        }
        entries.push(InputEntry {
            parent_id: 3,
            name: "apple.docx".to_string(),
            is_dir: false,
            is_hidden: false,
            size: 50,
            mtime_secs: 10,
        });

        write_database(&db_path, &["/".to_string()], &entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let ranked = search_database(
            &db,
            &SearchRequest {
                query: "app".to_string(),
                limit: 3,
                ..Default::default()
            },
        );
        assert_eq!(ranked.total, 9_001);
        assert_eq!(ranked.hits[0].path, "/Volumes/SSD1/apple.docx");

        let two_char = search_database(
            &db,
            &SearchRequest {
                query: "ap".to_string(),
                limit: 3,
                ..Default::default()
            },
        );
        assert_eq!(two_char.hits[0].path, "/Volumes/SSD1/apple.docx");

        let by_size = search_database(
            &db,
            &SearchRequest {
                query: "app".to_string(),
                limit: 3,
                sort: Some(SortKey::Size),
                descending: true,
                ..Default::default()
            },
        );
        assert_eq!(by_size.hits[0].name, "xapp_noise_08999.plist");
    }

    #[test]
    fn ranks_multiterm_proximity_order_and_handles_multilingual_space_insensitivity() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("multilingual.lfdb");
        let entries = vec![
            InputEntry { parent_id: ROOT_PARENT, name: "/docs".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 0, name: "짜장면_탕수육.pdf".to_string(), is_dir: false, is_hidden: false, size: 100, mtime_secs: 10 },
            InputEntry { parent_id: 0, name: "탕수육_2026_메뉴_정리_짜장면.pdf".to_string(), is_dir: false, is_hidden: false, size: 100, mtime_secs: 10 },
            InputEntry { parent_id: 0, name: "탕수육김치짜장면.pdf".to_string(), is_dir: false, is_hidden: false, size: 100, mtime_secs: 10 },
            InputEntry { parent_id: 0, name: "탕수육 짜장면.pdf".to_string(), is_dir: false, is_hidden: false, size: 100, mtime_secs: 10 },
            InputEntry { parent_id: 0, name: "탕자라나미수지리지미육 짜짜쨔짜자조조조장기기기기면.pdf".to_string(), is_dir: false, is_hidden: false, size: 100, mtime_secs: 10 },
            InputEntry { parent_id: 0, name: "ラーメン_メニュー.pdf".to_string(), is_dir: false, is_hidden: false, size: 100, mtime_secs: 10 },
            InputEntry { parent_id: 0, name: "北京年度报告.pdf".to_string(), is_dir: false, is_hidden: false, size: 100, mtime_secs: 10 },
            InputEntry { parent_id: 0, name: "Quarterly-Report-2026.docx".to_string(), is_dir: false, is_hidden: false, size: 100, mtime_secs: 10 },
            InputEntry { parent_id: 0, name: "2026보고서.pdf".to_string(), is_dir: false, is_hidden: false, size: 100, mtime_secs: 10 },
            InputEntry { parent_id: 0, name: "어쩌구보고서.pdf".to_string(), is_dir: false, is_hidden: false, size: 100, mtime_secs: 10 },
        ];
        write_database(&db_path, &["/docs".to_string()], &entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let multi = search_database(
            &db,
            &SearchRequest {
                query: "탕수육 짜장면".to_string(),
                limit: 10,
                ..Default::default()
            },
        );
        let names: Vec<&str> = multi.hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "탕수육 짜장면.pdf",
                "탕수육김치짜장면.pdf",
                "탕수육_2026_메뉴_정리_짜장면.pdf",
                "짜장면_탕수육.pdf",
            ]
        );

        let joined = search_database(
            &db,
            &SearchRequest {
                query: "탕수육짜장면".to_string(),
                limit: 10,
                ..Default::default()
            },
        );
        assert_eq!(joined.hits.len(), 1);
        assert_eq!(joined.hits[0].name, "탕수육 짜장면.pdf");

        let jp = search_database(
            &db,
            &SearchRequest {
                query: "らーめん　めにゅー".to_string(),
                limit: 10,
                ..Default::default()
            },
        );
        assert_eq!(jp.hits.len(), 1);
        assert_eq!(jp.hits[0].name, "ラーメン_メニュー.pdf");

        let zh = search_database(
            &db,
            &SearchRequest {
                query: "北京 报告".to_string(),
                limit: 10,
                ..Default::default()
            },
        );
        assert_eq!(zh.hits.len(), 1);
        assert_eq!(zh.hits[0].name, "北京年度报告.pdf");

        let en = search_database(
            &db,
            &SearchRequest {
                query: "ＱＵＡＲＴＥＲＬＹＲＥＰＯＲＴ".to_string(),
                limit: 10,
                ..Default::default()
            },
        );
        assert_eq!(en.hits.len(), 1);
        assert_eq!(en.hits[0].name, "Quarterly-Report-2026.docx");

        let boundary = search_database(
            &db,
            &SearchRequest {
                query: "보고서".to_string(),
                limit: 10,
                ..Default::default()
            },
        );
        assert_eq!(boundary.hits[0].name, "2026보고서.pdf");
        assert_eq!(boundary.hits[1].name, "어쩌구보고서.pdf");
    }
}
