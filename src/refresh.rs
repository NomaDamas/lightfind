use crate::builder::{cleanup_orphan_staging_dirs, StreamingDatabaseBuilder};
use crate::delta::{DeltaLayer, DEFAULT_MAX_DELTA_ENTRIES};
use crate::exclude::ExcludeRules;
use crate::format::{
    FormatError, MmapDatabase, FLAG_IS_DIR, FLAG_IS_HIDDEN, ROOT_PARENT,
};
use crate::qos::{
    effective_concurrency_for, effective_memory_budget_mb, memory_budget_bytes,
    release_allocator_memory,
};
use crate::query::SearchHit;
use crate::scanner::{clean_path_cow, clean_path_string};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Instant, UNIX_EPOCH};

pub const DEFAULT_DELTA_REFRESH_MIN_BASE_NODES: u32 = 100_000;
pub const DEFAULT_DELTA_REFRESH_MAX_ENTRIES: usize = DEFAULT_MAX_DELTA_ENTRIES / 2;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshStats {
    pub files: u32,
    pub folders: u32,
    pub reused_dirs: usize,
    pub rescanned_dirs: usize,
    pub removed_dirs: usize,
    pub reused_files: usize,
    pub scanned_files: usize,
    pub rewritten: bool,
    #[serde(default)]
    pub delta_entries: usize,
    pub elapsed_secs: f64,
}

#[derive(Debug, Clone)]
pub struct RefreshOptions {
    pub include_override: Option<Vec<PathBuf>>,
    pub concurrency: usize,
    pub force_full: bool,
    pub compact: bool,
    pub delta_min_base_nodes: u32,
    pub delta_max_entries: usize,
    pub memory_budget_mb: usize,
    pub background: bool,
}

impl Default for RefreshOptions {
    fn default() -> Self {
        Self {
            include_override: None,
            concurrency: 0,
            force_full: false,
            compact: false,
            delta_min_base_nodes: DEFAULT_DELTA_REFRESH_MIN_BASE_NODES,
            delta_max_entries: DEFAULT_DELTA_REFRESH_MAX_ENTRIES,
            memory_budget_mb: 0,
            background: true,
        }
    }
}

struct RefreshChild {
    full_path: Option<PathBuf>,
    name: String,
    is_dir: bool,
    is_hidden: bool,
    size: u64,
    mtime_secs: i64,
    old_id: Option<u32>,
}

fn dir_prefix_buffer(dir_path: &Path) -> (String, usize) {
    let mut buf = clean_path_string(dir_path);
    if !buf.ends_with(['/', '\\']) {
        buf.push(std::path::MAIN_SEPARATOR);
    }
    let base_len = buf.len();
    (buf, base_len)
}

struct OldTreeIndex {
    ranges: Vec<(u32, u32, u32)>,
    non_contiguous: HashSet<u32>,
    old_roots: HashMap<String, u32>,
}

#[cfg(unix)]
type DirKey = (u64, u64);
#[cfg(not(unix))]
type DirKey = String;

fn dir_key(path: &Path, meta: &fs::Metadata) -> DirKey {
    #[cfg(unix)]
    {
        let _ = path;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        clean_path_string(path).to_ascii_lowercase()
    }
}

#[cfg(windows)]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

#[cfg(windows)]
fn is_hidden_entry(name: &str, meta: &fs::Metadata) -> bool {
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0002;
    name.starts_with('.') || (meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN) != 0
}

#[cfg(not(windows))]
fn is_hidden_entry(name: &str, _meta: &fs::Metadata) -> bool {
    name.starts_with('.')
}

fn mtime_from_meta(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn normalize_root_key(path: &str) -> String {
    let trimmed = clean_path_string(Path::new(path));
    #[cfg(windows)]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed
    }
}

fn names_equal(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn same_root_set(a: &[String], b: &[String]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let set_a: HashSet<String> = a.iter().map(|s| normalize_root_key(s)).collect();
    let set_b: HashSet<String> = b.iter().map(|s| normalize_root_key(s)).collect();
    set_a == set_b
}

fn relative_segments_under<'a>(target: &'a str, root: &str) -> Option<Vec<&'a str>> {
    let root_norm = normalize_root_key(root);
    let target_norm = normalize_root_key(target);
    if target_norm == root_norm {
        return Some(Vec::new());
    }
    let rest = if root_norm == "/" {
        target.strip_prefix('/')?
    } else if root_norm.len() == 3 && root_norm.as_bytes()[1] == b':' && root_norm.ends_with('\\') {
        if !target_norm.starts_with(&root_norm) {
            return None;
        }
        &target[root_norm.len()..]
    } else {
        if !target_norm.starts_with(&root_norm) {
            return None;
        }
        let after = &target[root_norm.len()..];
        after.strip_prefix('/').or_else(|| after.strip_prefix('\\'))?
    };
    let segs: Vec<&str> = rest
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    Some(segs)
}

impl OldTreeIndex {
    fn build(db: &MmapDatabase) -> Self {
        let n = db.node_count();
        let mut ranges: Vec<(u32, u32, u32)> = Vec::new();
        let mut old_roots: HashMap<String, u32> = HashMap::new();

        let mut cur_parent: Option<u32> = None;
        let mut cur_start = 0u32;

        for id in 0..n {
            if id > 0 && (id & 0xF_FFFF) == 0 {
                db.advise_dontneed();
            }
            let node = db.hot_node(id);
            if node.parent_id == ROOT_PARENT {
                if let Some(p) = cur_parent.take() {
                    ranges.push((p, cur_start, id));
                }
                let raw_name = db.name_str(node);
                let key = normalize_root_key(raw_name);
                old_roots.insert(key, id);
                if let Ok(canon) = fs::canonicalize(raw_name) {
                    old_roots.insert(normalize_root_key(&clean_path_string(&canon)), id);
                }
                continue;
            }
            match cur_parent {
                Some(p) if p == node.parent_id => {}
                Some(p) => {
                    ranges.push((p, cur_start, id));
                    cur_parent = Some(node.parent_id);
                    cur_start = id;
                }
                None => {
                    cur_parent = Some(node.parent_id);
                    cur_start = id;
                }
            }
        }
        if let Some(p) = cur_parent {
            ranges.push((p, cur_start, n));
        }

        ranges.sort_unstable_by_key(|&(p, s, _)| (p, s));
        let mut non_contiguous = HashSet::new();
        let mut write_idx = 0usize;
        let mut i = 0usize;
        while i < ranges.len() {
            let p = ranges[i].0;
            let mut j = i + 1;
            while j < ranges.len() && ranges[j].0 == p {
                j += 1;
            }
            if j == i + 1 {
                ranges[write_idx] = ranges[i];
                write_idx += 1;
            } else {
                non_contiguous.insert(p);
            }
            i = j;
        }
        ranges.truncate(write_idx);
        ranges.shrink_to_fit();

        db.advise_dontneed();
        Self {
            ranges,
            non_contiguous,
            old_roots,
        }
    }

    fn lookup_children(&self, old_dir_id: u32) -> Option<(u32, u32)> {
        if self.non_contiguous.contains(&old_dir_id) {
            return None;
        }
        match self.ranges.binary_search_by_key(&old_dir_id, |&(p, _, _)| p) {
            Ok(idx) => {
                let (_, start, end) = self.ranges[idx];
                Some((start, end))
            }
            Err(_) => Some((0, 0)),
        }
    }

    fn lookup_old_root(&self, path_str: &str) -> Option<u32> {
        self.old_roots.get(&normalize_root_key(path_str)).copied()
    }

    fn resolve_node_for_path(&self, db: &MmapDatabase, target_path: &str) -> Option<u32> {
        if let Some(exact) = self.lookup_old_root(target_path) {
            return Some(exact);
        }
        for (root_key, &root_id) in &self.old_roots {
            let Some(segments) = relative_segments_under(target_path, root_key) else {
                continue;
            };
            let mut cur = root_id;
            let mut ok = true;
            for seg in segments {
                let Some((start, end)) = self.lookup_children(cur) else {
                    ok = false;
                    break;
                };
                let mut found = None;
                for cid in start..end {
                    let node = db.hot_node(cid);
                    if (node.flags & FLAG_IS_DIR) != 0 && names_equal(db.name_str(node), seg) {
                        found = Some(cid);
                        break;
                    }
                }
                if let Some(next_id) = found {
                    cur = next_id;
                } else {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Some(cur);
            }
        }
        None
    }
}

struct ProbeResult {
    clean: bool,
    reused_dirs: usize,
    reused_files: usize,
}

fn probe_unchanged(
    existing: &MmapDatabase,
    old_index: &OldTreeIndex,
    root_items: &[(String, PathBuf, i64, Option<u32>)],
    root_strings: &[String],
    excludes: &ExcludeRules,
    pool: &rayon::ThreadPool,
    options: &RefreshOptions,
) -> ProbeResult {
    let concurrency = effective_concurrency_for(options.concurrency, !options.background);
    let background = options.background;
    let dirty = AtomicBool::new(false);
    let reused_dirs = AtomicUsize::new(0);
    let reused_files = AtomicUsize::new(0);
    let visited: Mutex<HashSet<DirKey>> = Mutex::new(HashSet::with_capacity(16_384));
    let mut pending: Vec<(PathBuf, i64, u32)> = Vec::new();

    for (_, path, mtime, old_id) in root_items {
        let Some(oid) = *old_id else {
            return ProbeResult {
                clean: false,
                reused_dirs: 0,
                reused_files: 0,
            };
        };
        let Ok(meta) = fs::metadata(path) else {
            return ProbeResult {
                clean: false,
                reused_dirs: 0,
                reused_files: 0,
            };
        };
        if !visited.lock().unwrap().insert(dir_key(path, &meta)) {
            continue;
        }
        if meta.is_dir() {
            pending.push((path.clone(), *mtime, oid));
        }
    }

    let batch_size = (concurrency * 16).clamp(16, 64);
    let mut batch: Vec<(PathBuf, i64, u32)> = Vec::with_capacity(batch_size);
    let mut processed_dirs = 0usize;

    while !pending.is_empty() && !dirty.load(Ordering::Relaxed) {
        batch.clear();
        let take = pending.len().min(batch_size);
        let split_at = pending.len() - take;
        batch.extend(pending.drain(split_at..));

        let next_dirs: Vec<Vec<(PathBuf, i64, u32)>> = pool.install(|| {
            batch
                .par_iter()
                .map(|(dir_path, dir_mtime, oid)| {
                    if dirty.load(Ordering::Relaxed) {
                        return Vec::new();
                    }
                    let old_meta = existing.cold_meta(*oid);
                    let Some((start, end)) = old_index.lookup_children(*oid) else {
                        dirty.store(true, Ordering::Relaxed);
                        return Vec::new();
                    };
                    if *dir_mtime <= 0 || old_meta.mtime_secs != *dir_mtime {
                        dirty.store(true, Ordering::Relaxed);
                        return Vec::new();
                    }
                    reused_dirs.fetch_add(1, Ordering::Relaxed);
                    let mut sub_dirs = Vec::new();
                    let (mut child_buf, base_len) = dir_prefix_buffer(dir_path);
                    for cid in start..end {
                        if dirty.load(Ordering::Relaxed) {
                            return Vec::new();
                        }
                        let node = existing.hot_node(cid);
                        let name = existing.name_str(node);
                        child_buf.truncate(base_len);
                        child_buf.push_str(name);
                        if excludes.is_excluded_with_roots(&child_buf, name, root_strings) {
                            dirty.store(true, Ordering::Relaxed);
                            return Vec::new();
                        }
                        if (node.flags & FLAG_IS_DIR) != 0 {
                            let child_path = PathBuf::from(&child_buf);
                            match fs::symlink_metadata(&child_path) {
                                Ok(meta) if !is_reparse_or_symlink(&meta) && meta.is_dir() => {
                                    if visited.lock().unwrap().insert(dir_key(&child_path, &meta)) {
                                        sub_dirs.push((child_path, mtime_from_meta(&meta), cid));
                                    }
                                }
                                _ => {
                                    dirty.store(true, Ordering::Relaxed);
                                    return Vec::new();
                                }
                            }
                        } else {
                            reused_files.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    sub_dirs
                })
                .collect()
        });

        for list in next_dirs {
            pending.extend(list);
        }

        processed_dirs += batch.len();
        if processed_dirs >= 4096 {
            existing.advise_dontneed();
            processed_dirs = 0;
        }
        if background {
            std::thread::yield_now();
        }
    }

    ProbeResult {
        clean: !dirty.load(Ordering::Relaxed),
        reused_dirs: reused_dirs.into_inner(),
        reused_files: reused_files.into_inner(),
    }
}

fn name_map_key(name: &str) -> String {
    #[cfg(windows)]
    {
        name.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        name.to_string()
    }
}

struct DeltaWaveOutput {
    sub_dirs: Vec<(PathBuf, i64, Option<u32>)>,
    upserts: Vec<SearchHit>,
    tombstones: Vec<String>,
    overflowed: bool,
}

fn collect_old_subtree_tombstones(
    existing: &MmapDatabase,
    old_index: &OldTreeIndex,
    dir_id: u32,
    dir_path: &Path,
    out: &mut Vec<String>,
    budget: usize,
) -> bool {
    let mut stack: Vec<(u32, PathBuf)> = vec![(dir_id, dir_path.to_path_buf())];
    while let Some((oid, path)) = stack.pop() {
        let Some((start, end)) = old_index.lookup_children(oid) else {
            return true;
        };
        for cid in start..end {
            let node = existing.hot_node(cid);
            let name = existing.name_str(node);
            let child_path = path.join(name);
            out.push(clean_path_string(&child_path));
            if out.len() > budget {
                return true;
            }
            if (node.flags & FLAG_IS_DIR) != 0 {
                stack.push((cid, child_path));
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn try_delta_refresh(
    existing: &MmapDatabase,
    old_index: &OldTreeIndex,
    root_items: &[(String, PathBuf, i64, Option<u32>)],
    root_strings: &[String],
    excludes: &ExcludeRules,
    pool: &rayon::ThreadPool,
    options: &RefreshOptions,
    t0: Instant,
) -> Result<Option<RefreshStats>, FormatError> {
    let concurrency = effective_concurrency_for(options.concurrency, !options.background);
    let max_entries = options.delta_max_entries;
    let overflowed = AtomicBool::new(false);
    let reused_dirs = AtomicUsize::new(0);
    let rescanned_dirs = AtomicUsize::new(0);
    let removed_dirs = AtomicUsize::new(0);
    let reused_files = AtomicUsize::new(0);
    let scanned_files = AtomicUsize::new(0);
    let visited: Mutex<HashSet<DirKey>> = Mutex::new(HashSet::with_capacity(16_384));
    let mut pending: Vec<(PathBuf, i64, Option<u32>)> = Vec::new();

    for (_, path, mtime, old_id) in root_items {
        let Ok(meta) = fs::metadata(path) else {
            return Ok(None);
        };
        if !visited.lock().unwrap().insert(dir_key(path, &meta)) {
            continue;
        }
        if meta.is_dir() {
            pending.push((path.clone(), *mtime, *old_id));
        }
    }

    let mut delta = DeltaLayer::with_max_entries(max_entries.saturating_add(1));
    let batch_size = (concurrency * 16).clamp(16, 64);
    let mut batch: Vec<(PathBuf, i64, Option<u32>)> = Vec::with_capacity(batch_size);
    let mut processed_dirs = 0usize;

    while !pending.is_empty() && !overflowed.load(Ordering::Relaxed) {
        batch.clear();
        let take = pending.len().min(batch_size);
        let split_at = pending.len() - take;
        batch.extend(pending.drain(split_at..));

        let wave: Vec<DeltaWaveOutput> = pool.install(|| {
            batch
                .par_iter()
                .map(|(dir_path, dir_mtime, old_dir_id)| {
                    if overflowed.load(Ordering::Relaxed) {
                        return DeltaWaveOutput {
                            sub_dirs: Vec::new(),
                            upserts: Vec::new(),
                            tombstones: Vec::new(),
                            overflowed: true,
                        };
                    }
                    let mut sub_dirs = Vec::new();
                    let mut upserts = Vec::new();
                    let mut tombstones = Vec::new();

                    if *dir_mtime > 0
                        && let Some(oid) = *old_dir_id
                        && existing.cold_meta(oid).mtime_secs == *dir_mtime
                    {
                        let Some((start, end)) = old_index.lookup_children(oid) else {
                            overflowed.store(true, Ordering::Relaxed);
                            return DeltaWaveOutput {
                                sub_dirs,
                                upserts,
                                tombstones,
                                overflowed: true,
                            };
                        };
                        reused_dirs.fetch_add(1, Ordering::Relaxed);
                        let (mut child_buf, base_len) = dir_prefix_buffer(dir_path);
                        for cid in start..end {
                            let node = existing.hot_node(cid);
                            let name = existing.name_str(node);
                            child_buf.truncate(base_len);
                            child_buf.push_str(name);
                            let is_dir_flag = (node.flags & FLAG_IS_DIR) != 0;
                            if excludes.is_excluded_with_roots(&child_buf, name, root_strings) {
                                let child_str = child_buf.clone();
                                tombstones.push(child_str);
                                if is_dir_flag {
                                    let child_path = PathBuf::from(&child_buf);
                                    removed_dirs.fetch_add(1, Ordering::Relaxed);
                                    if collect_old_subtree_tombstones(
                                        existing,
                                        old_index,
                                        cid,
                                        &child_path,
                                        &mut tombstones,
                                        max_entries,
                                    ) {
                                        overflowed.store(true, Ordering::Relaxed);
                                        return DeltaWaveOutput {
                                            sub_dirs,
                                            upserts,
                                            tombstones,
                                            overflowed: true,
                                        };
                                    }
                                }
                                continue;
                            }
                            if is_dir_flag {
                                let child_path = PathBuf::from(&child_buf);
                                match fs::symlink_metadata(&child_path) {
                                    Ok(meta) => {
                                        let reparse = is_reparse_or_symlink(&meta);
                                        let is_dir = !reparse && meta.is_dir();
                                        if is_dir {
                                            if visited
                                                .lock()
                                                .unwrap()
                                                .insert(dir_key(&child_path, &meta))
                                            {
                                                sub_dirs.push((
                                                    child_path,
                                                    mtime_from_meta(&meta),
                                                    Some(cid),
                                                ));
                                            }
                                        } else {
                                            if collect_old_subtree_tombstones(
                                                existing,
                                                old_index,
                                                cid,
                                                &child_path,
                                                &mut tombstones,
                                                max_entries,
                                            ) {
                                                overflowed.store(true, Ordering::Relaxed);
                                                return DeltaWaveOutput {
                                                    sub_dirs,
                                                    upserts,
                                                    tombstones,
                                                    overflowed: true,
                                                };
                                            }
                                            scanned_files.fetch_add(1, Ordering::Relaxed);
                                            upserts.push(SearchHit {
                                                path: child_buf.clone(),
                                                name: name.to_string(),
                                                kind: "file".to_string(),
                                                size: meta.len(),
                                                mtime: mtime_from_meta(&meta),
                                            });
                                        }
                                    }
                                    Err(_) => {
                                        removed_dirs.fetch_add(1, Ordering::Relaxed);
                                        tombstones.push(child_buf.clone());
                                        if collect_old_subtree_tombstones(
                                            existing,
                                            old_index,
                                            cid,
                                            &child_path,
                                            &mut tombstones,
                                            max_entries,
                                        ) {
                                            overflowed.store(true, Ordering::Relaxed);
                                            return DeltaWaveOutput {
                                                sub_dirs,
                                                upserts,
                                                tombstones,
                                                overflowed: true,
                                            };
                                        }
                                    }
                                }
                            } else {
                                reused_files.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        return DeltaWaveOutput {
                            sub_dirs,
                            upserts,
                            tombstones,
                            overflowed: false,
                        };
                    }

                    rescanned_dirs.fetch_add(1, Ordering::Relaxed);
                    let mut old_children: HashMap<String, (u32, bool, u64, i64, PathBuf, String)> =
                        HashMap::new();
                    if let Some(oid) = *old_dir_id {
                        let Some((start, end)) = old_index.lookup_children(oid) else {
                            overflowed.store(true, Ordering::Relaxed);
                            return DeltaWaveOutput {
                                sub_dirs,
                                upserts,
                                tombstones,
                                overflowed: true,
                            };
                        };
                        for cid in start..end {
                            let node = existing.hot_node(cid);
                            let name = existing.name_str(node);
                            let meta = existing.cold_meta(cid);
                            let child_path = dir_path.join(name);
                            let child_str = clean_path_string(&child_path);
                            old_children.insert(
                                name_map_key(name),
                                (
                                    cid,
                                    (node.flags & FLAG_IS_DIR) != 0,
                                    meta.size,
                                    meta.mtime_secs,
                                    child_path,
                                    child_str,
                                ),
                            );
                        }
                    }

                    if let Ok(rd) = fs::read_dir(dir_path) {
                        for item in rd.flatten() {
                            let file_name = item.file_name();
                            let name = file_name.to_string_lossy().into_owned();
                            let full_path = item.path();
                            let full_str = clean_path_string(&full_path);
                            if excludes.is_excluded_with_roots(&full_str, &name, root_strings) {
                                continue;
                            }
                            let Ok(meta) = fs::symlink_metadata(&full_path) else {
                                continue;
                            };
                            let reparse = is_reparse_or_symlink(&meta);
                            let is_dir = !reparse && meta.is_dir();
                            let mtime = mtime_from_meta(&meta);
                            let size = if is_dir { 0 } else { meta.len() };
                            let prev = old_children.remove(&name_map_key(&name));

                            if is_dir {
                                if !visited.lock().unwrap().insert(dir_key(&full_path, &meta)) {
                                    continue;
                                }
                                match prev {
                                    Some((old_cid, true, _, _, _, _)) => {
                                        sub_dirs.push((full_path, mtime, Some(old_cid)));
                                    }
                                    _ => {
                                        upserts.push(SearchHit {
                                            path: full_str,
                                            name,
                                            kind: "folder".to_string(),
                                            size: 0,
                                            mtime,
                                        });
                                        sub_dirs.push((full_path, mtime, None));
                                    }
                                }
                            } else {
                                match prev {
                                    Some((_, false, old_size, old_mtime, _, _))
                                        if old_size == size && old_mtime == mtime =>
                                    {
                                        reused_files.fetch_add(1, Ordering::Relaxed);
                                    }
                                    Some((old_cid, true, _, _, old_path, _)) => {
                                        if collect_old_subtree_tombstones(
                                            existing,
                                            old_index,
                                            old_cid,
                                            &old_path,
                                            &mut tombstones,
                                            max_entries,
                                        ) {
                                            overflowed.store(true, Ordering::Relaxed);
                                            return DeltaWaveOutput {
                                                sub_dirs,
                                                upserts,
                                                tombstones,
                                                overflowed: true,
                                            };
                                        }
                                        scanned_files.fetch_add(1, Ordering::Relaxed);
                                        upserts.push(SearchHit {
                                            path: full_str,
                                            name,
                                            kind: "file".to_string(),
                                            size,
                                            mtime,
                                        });
                                    }
                                    _ => {
                                        scanned_files.fetch_add(1, Ordering::Relaxed);
                                        upserts.push(SearchHit {
                                            path: full_str,
                                            name,
                                            kind: "file".to_string(),
                                            size,
                                            mtime,
                                        });
                                    }
                                }
                            }
                            if upserts.len() + tombstones.len() > max_entries {
                                overflowed.store(true, Ordering::Relaxed);
                                return DeltaWaveOutput {
                                    sub_dirs,
                                    upserts,
                                    tombstones,
                                    overflowed: true,
                                };
                            }
                        }
                    }

                    for (_, (old_cid, old_is_dir, _, _, old_path, old_str)) in old_children {
                        tombstones.push(old_str);
                        if old_is_dir {
                            removed_dirs.fetch_add(1, Ordering::Relaxed);
                            if collect_old_subtree_tombstones(
                                existing,
                                old_index,
                                old_cid,
                                &old_path,
                                &mut tombstones,
                                max_entries,
                            ) {
                                overflowed.store(true, Ordering::Relaxed);
                                return DeltaWaveOutput {
                                    sub_dirs,
                                    upserts,
                                    tombstones,
                                    overflowed: true,
                                };
                            }
                        }
                        if upserts.len() + tombstones.len() > max_entries {
                            overflowed.store(true, Ordering::Relaxed);
                            return DeltaWaveOutput {
                                sub_dirs,
                                upserts,
                                tombstones,
                                overflowed: true,
                            };
                        }
                    }

                    DeltaWaveOutput {
                        sub_dirs,
                        upserts,
                        tombstones,
                        overflowed: false,
                    }
                })
                .collect()
        });

        for out in wave {
            if out.overflowed {
                overflowed.store(true, Ordering::Relaxed);
                break;
            }
            pending.extend(out.sub_dirs);
            for path in out.tombstones {
                delta.remove(&path);
                if delta.len() > max_entries {
                    overflowed.store(true, Ordering::Relaxed);
                    break;
                }
            }
            if overflowed.load(Ordering::Relaxed) {
                break;
            }
            for hit in out.upserts {
                delta.upsert(hit);
                if delta.len() > max_entries {
                    overflowed.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }

        processed_dirs += batch.len();
        if processed_dirs >= 4096 {
            existing.advise_dontneed();
            processed_dirs = 0;
        }
        if options.background {
            std::thread::yield_now();
        }
    }

    if overflowed.load(Ordering::Relaxed) {
        return Ok(None);
    }

    delta.save_for_database(existing)?;
    let delta_entries = delta.len();
    let header = existing.header();
    Ok(Some(RefreshStats {
        files: header.file_count,
        folders: header.folder_count,
        reused_dirs: reused_dirs.into_inner(),
        rescanned_dirs: rescanned_dirs.into_inner(),
        removed_dirs: removed_dirs.into_inner(),
        reused_files: reused_files.into_inner(),
        scanned_files: scanned_files.into_inner(),
        rewritten: false,
        delta_entries,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    }))
}

pub fn refresh_database(
    db_path: &Path,
    excludes: &ExcludeRules,
    concurrency: usize,
    force_full: bool,
) -> Result<RefreshStats, FormatError> {
    refresh_database_with_options(
        db_path,
        excludes,
        &RefreshOptions {
            include_override: None,
            concurrency,
            force_full,
            compact: false,
            delta_min_base_nodes: DEFAULT_DELTA_REFRESH_MIN_BASE_NODES,
            delta_max_entries: DEFAULT_DELTA_REFRESH_MAX_ENTRIES,
            memory_budget_mb: 0,
            background: false,
        },
    )
}

pub fn refresh_database_with_options(
    db_path: &Path,
    excludes: &ExcludeRules,
    options: &RefreshOptions,
) -> Result<RefreshStats, FormatError> {
    let t0 = Instant::now();
    cleanup_orphan_staging_dirs(db_path);
    let existing = MmapDatabase::open(db_path)?;
    let old_roots_list: Vec<String> = existing.roots().to_vec();
    let target_roots: Vec<PathBuf> = match &options.include_override {
        Some(list) if !list.is_empty() => list.clone(),
        _ => old_roots_list.iter().map(PathBuf::from).collect(),
    };
    let old_file_count = existing.header().file_count;
    let old_folder_count = existing.header().folder_count;
    let old_index = OldTreeIndex::build(&existing);

    let concurrency = effective_concurrency_for(options.concurrency, !options.background);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(concurrency)
        .build()
        .map_err(|e| FormatError::Io(std::io::Error::other(e.to_string())))?;

    let mut root_items: Vec<(String, PathBuf, i64, Option<u32>)> = Vec::with_capacity(target_roots.len());
    let mut root_strings: Vec<String> = Vec::with_capacity(target_roots.len());
    let mut removed_roots = 0usize;
    let mut seen_root_keys: HashSet<DirKey> = HashSet::new();

    for root in &target_roots {
        let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        let meta = match fs::metadata(&canonical) {
            Ok(m) => m,
            Err(_) => {
                removed_roots += 1;
                continue;
            }
        };
        let key = dir_key(&canonical, &meta);
        if !seen_root_keys.insert(key) {
            continue;
        }
        let root_str = clean_path_string(&canonical);
        let old_id = old_index.resolve_node_for_path(&existing, &root_str);
        let mtime = mtime_from_meta(&meta);
        root_strings.push(root_str.clone());
        root_items.push((root_str, canonical, mtime, old_id));
    }

    let roots_match = removed_roots == 0 && same_root_set(&root_strings, &old_roots_list);
    if !options.force_full
        && !options.compact
        && roots_match
        && !root_items.is_empty()
        && existing.node_count() >= options.delta_min_base_nodes
        && options.delta_max_entries > 0
        && let Some(delta_stats) = try_delta_refresh(
            &existing,
            &old_index,
            &root_items,
            &root_strings,
            excludes,
            &pool,
            options,
            t0,
        )?
    {
        return Ok(delta_stats);
    }

    if !options.force_full && !options.compact && roots_match && !root_items.is_empty() {
        let probe = probe_unchanged(
            &existing,
            &old_index,
            &root_items,
            &root_strings,
            excludes,
            &pool,
            options,
        );
        if probe.clean {
            DeltaLayer::remove_for_path(db_path);
            return Ok(RefreshStats {
                files: old_file_count,
                folders: old_folder_count,
                reused_dirs: probe.reused_dirs,
                rescanned_dirs: 0,
                removed_dirs: 0,
                reused_files: probe.reused_files,
                scanned_files: 0,
                rewritten: false,
                delta_entries: 0,
                elapsed_secs: t0.elapsed().as_secs_f64(),
            });
        }
    }

    let mut builder = StreamingDatabaseBuilder::new(
        db_path,
        memory_budget_bytes(effective_memory_budget_mb(options.memory_budget_mb)),
    )?;
    let visited: Mutex<HashSet<DirKey>> = Mutex::new(HashSet::with_capacity(16_384));
    let reused_dirs = AtomicUsize::new(0);
    let rescanned_dirs = AtomicUsize::new(0);
    let removed_dirs = AtomicUsize::new(removed_roots);
    let reused_files = AtomicUsize::new(0);
    let scanned_files = AtomicUsize::new(0);

    let mut pending: Vec<(u32, PathBuf, i64, Option<u32>)> = Vec::new();
    for (root_str, canonical, mtime, old_id) in root_items {
        let Ok(meta) = fs::metadata(&canonical) else {
            removed_dirs.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        if !visited.lock().unwrap().insert(dir_key(&canonical, &meta)) {
            continue;
        }
        let is_dir = meta.is_dir();
        let new_id = builder.push_entry(
            ROOT_PARENT,
            &root_str,
            is_dir,
            false,
            if is_dir { 0 } else { meta.len() },
            mtime,
        )?;
        if is_dir {
            pending.push((new_id, PathBuf::from(root_str), mtime, old_id));
        }
    }

    let batch_size = (concurrency * 16).clamp(16, 64);
    let mut batch: Vec<(u32, PathBuf, i64, Option<u32>)> = Vec::with_capacity(batch_size);
    let mut processed_dirs = 0usize;

    while !pending.is_empty() {
        batch.clear();
        let take = pending.len().min(batch_size);
        let split_at = pending.len() - take;
        batch.extend(pending.drain(split_at..));

        let wave: Vec<(u32, Vec<RefreshChild>)> = pool.install(|| {
            batch
                .par_iter()
                .filter_map(|(new_parent_id, dir_path, dir_mtime, old_dir_id)| {
                    let resolved_old_id = old_dir_id.or_else(|| {
                        old_index.lookup_old_root(&clean_path_string(dir_path))
                    });

                    if !options.force_full
                        && *dir_mtime > 0
                        && let Some(oid) = resolved_old_id
                        && existing.cold_meta(oid).mtime_secs == *dir_mtime
                        && let Some((start, end)) = old_index.lookup_children(oid)
                    {
                        reused_dirs.fetch_add(1, Ordering::Relaxed);
                        let mut children = Vec::with_capacity((end - start) as usize);
                        let (mut child_buf, base_len) = dir_prefix_buffer(dir_path);
                        for cid in start..end {
                            let node = existing.hot_node(cid);
                            let name = existing.name_str(node);
                            child_buf.truncate(base_len);
                            child_buf.push_str(name);
                            if excludes.is_excluded_with_roots(&child_buf, name, &root_strings) {
                                removed_dirs.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            let is_dir_flag = (node.flags & FLAG_IS_DIR) != 0;
                            let is_hidden = (node.flags & FLAG_IS_HIDDEN) != 0;
                            if is_dir_flag {
                                let child_path = PathBuf::from(&child_buf);
                                match fs::symlink_metadata(&child_path) {
                                    Ok(meta) => {
                                        let reparse = is_reparse_or_symlink(&meta);
                                        let is_dir = !reparse && meta.is_dir();
                                        if is_dir {
                                            if !visited
                                                .lock()
                                                .unwrap()
                                                .insert(dir_key(&child_path, &meta))
                                            {
                                                continue;
                                            }
                                            children.push(RefreshChild {
                                                full_path: Some(child_path),
                                                name: name.to_string(),
                                                is_dir: true,
                                                is_hidden,
                                                size: 0,
                                                mtime_secs: mtime_from_meta(&meta),
                                                old_id: Some(cid),
                                            });
                                        } else {
                                            children.push(RefreshChild {
                                                full_path: None,
                                                name: name.to_string(),
                                                is_dir: false,
                                                is_hidden,
                                                size: meta.len(),
                                                mtime_secs: mtime_from_meta(&meta),
                                                old_id: None,
                                            });
                                        }
                                    }
                                    Err(_) => {
                                        removed_dirs.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            } else {
                                let meta = existing.cold_meta(cid);
                                reused_files.fetch_add(1, Ordering::Relaxed);
                                children.push(RefreshChild {
                                    full_path: None,
                                    name: name.to_string(),
                                    is_dir: false,
                                    is_hidden,
                                    size: meta.size,
                                    mtime_secs: meta.mtime_secs,
                                    old_id: None,
                                });
                            }
                        }
                        return Some((*new_parent_id, children));
                    }

                    rescanned_dirs.fetch_add(1, Ordering::Relaxed);
                    let mut old_child_dirs: HashMap<String, u32> = HashMap::new();
                    if let Some(oid) = resolved_old_id
                        && let Some((start, end)) = old_index.lookup_children(oid)
                    {
                        for cid in start..end {
                            let node = existing.hot_node(cid);
                            if (node.flags & FLAG_IS_DIR) != 0 {
                                let name = existing.name_str(node);
                                #[cfg(windows)]
                                old_child_dirs.insert(name.to_ascii_lowercase(), cid);
                                #[cfg(not(windows))]
                                old_child_dirs.insert(name.to_string(), cid);
                            }
                        }
                    }

                    let rd = fs::read_dir(dir_path).ok()?;
                    let mut children = Vec::new();
                    for item in rd.flatten() {
                        let file_name = item.file_name();
                        let name = file_name.to_string_lossy().into_owned();
                        let full_path = item.path();
                        {
                            let full_str = clean_path_cow(&full_path);
                            if excludes.is_excluded_with_roots(
                                full_str.as_ref(),
                                &name,
                                &root_strings,
                            ) {
                                continue;
                            }
                        }
                        let meta = match fs::symlink_metadata(&full_path) {
                            Ok(m) => m,
                            Err(_) => continue,
                        };
                        let reparse = is_reparse_or_symlink(&meta);
                        let is_dir = !reparse && meta.is_dir();
                        let matched_old_id = if is_dir {
                            if !visited.lock().unwrap().insert(dir_key(&full_path, &meta)) {
                                continue;
                            }
                            #[cfg(windows)]
                            let matched = old_child_dirs.get(&name.to_ascii_lowercase()).copied();
                            #[cfg(not(windows))]
                            let matched = old_child_dirs.get(name.as_str()).copied();
                            matched
                        } else {
                            scanned_files.fetch_add(1, Ordering::Relaxed);
                            None
                        };
                        let is_hidden = is_hidden_entry(&name, &meta);
                        children.push(RefreshChild {
                            full_path: if is_dir { Some(full_path) } else { None },
                            name,
                            is_dir,
                            is_hidden,
                            size: if is_dir { 0 } else { meta.len() },
                            mtime_secs: mtime_from_meta(&meta),
                            old_id: matched_old_id,
                        });
                    }
                    Some((*new_parent_id, children))
                })
                .collect()
        });

        for (new_parent_id, children) in wave {
            for child in children {
                let id = builder.push_entry(
                    new_parent_id,
                    &child.name,
                    child.is_dir,
                    child.is_hidden,
                    child.size,
                    child.mtime_secs,
                )?;
                if let Some(dir_path) = child.full_path {
                    pending.push((id, dir_path, child.mtime_secs, child.old_id));
                }
            }
        }

        processed_dirs += batch.len();
        if processed_dirs >= 4096 {
            existing.advise_dontneed();
            processed_dirs = 0;
        }
        if options.background {
            std::thread::yield_now();
        }
    }

    let new_files = builder.file_count();
    let new_folders = builder.folder_count();
    let reused_dirs = reused_dirs.into_inner();
    let rescanned_dirs = rescanned_dirs.into_inner();
    let removed_dirs = removed_dirs.into_inner();
    let reused_files = reused_files.into_inner();
    let scanned_files = scanned_files.into_inner();

    let changed = rescanned_dirs > 0
        || removed_dirs > 0
        || !roots_match
        || new_files != old_file_count
        || new_folders != old_folder_count
        || options.force_full
        || options.compact;

    drop(visited);
    drop(pending);
    drop(batch);
    drop(old_index);
    drop(existing);
    release_allocator_memory();

    if changed {
        builder.finish(db_path, &root_strings)?;
    }

    Ok(RefreshStats {
        files: new_files,
        folders: new_folders,
        reused_dirs,
        rescanned_dirs,
        removed_dirs,
        reused_files,
        scanned_files,
        rewritten: changed,
        delta_entries: 0,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::write_database;
    use crate::query::{search_database, SearchRequest};
    use crate::scanner::scan_roots;
    use tempfile::tempdir;

    #[test]
    fn incremental_refresh_reuses_unchanged_dirs_and_picks_up_mutated_dir() {
        let dir = tempdir().unwrap();
        let stable = dir.path().join("stable");
        let active = dir.path().join("active");
        fs::create_dir_all(&stable).unwrap();
        fs::create_dir_all(&active).unwrap();
        fs::write(stable.join("keep-alpha.pdf"), "a").unwrap();
        fs::write(active.join("old-beta.txt"), "b").unwrap();

        let db_path = dir.path().join("inc.lfdb");
        let excludes = ExcludeRules::with_defaults();
        let initial = scan_roots(&[dir.path().to_path_buf()], &excludes);
        write_database(&db_path, &initial.roots, &initial.entries).unwrap();

        let noop = refresh_database(&db_path, &excludes, 2, false).unwrap();
        assert_eq!(noop.rescanned_dirs, 0);
        assert!(noop.reused_dirs >= 3);
        assert_eq!(noop.reused_files, 2);
        assert!(!noop.rewritten);

        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(active.join("added-gamma.docx"), "g").unwrap();
        fs::remove_file(active.join("old-beta.txt")).unwrap();

        let inc = refresh_database(&db_path, &excludes, 2, false).unwrap();
        assert_eq!(inc.rescanned_dirs, 1);
        assert!(inc.reused_dirs >= 2);
        assert!(inc.rewritten);

        let db = MmapDatabase::open(&db_path).unwrap();
        let r_added = search_database(
            &db,
            &SearchRequest {
                query: "gamma".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r_added.hits.len(), 1);
        assert_eq!(r_added.hits[0].name, "added-gamma.docx");

        let r_removed = search_database(
            &db,
            &SearchRequest {
                query: "old-beta".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r_removed.hits.len(), 0);

        let r_reused = search_database(
            &db,
            &SearchRequest {
                query: "keep-alpha".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r_reused.hits.len(), 1);
    }

    #[test]
    fn incremental_refresh_with_expanded_and_narrowed_roots_reuses_untouched_subtrees() {
        let dir = tempdir().unwrap();
        let parent = dir.path().join("drive");
        let sub_a = parent.join("sub_a");
        let sub_b = parent.join("sub_b");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();
        fs::write(sub_a.join("alpha-report.pdf"), "a").unwrap();
        fs::write(sub_b.join("beta-budget.xlsx"), "b").unwrap();

        let db_path = dir.path().join("roots.lfdb");
        let excludes = ExcludeRules::with_defaults();
        let initial = scan_roots(std::slice::from_ref(&sub_a), &excludes);
        write_database(&db_path, &initial.roots, &initial.entries).unwrap();

        let expanded = refresh_database_with_options(
            &db_path,
            &excludes,
            &RefreshOptions {
                include_override: Some(vec![parent.clone()]),
                concurrency: 2,
                force_full: false,
                memory_budget_mb: 16,
                background: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(expanded.rewritten);
        assert!(expanded.reused_dirs >= 1, "expected sub_a to be reused on expansion: {expanded:?}");
        assert_eq!(expanded.reused_files, 1);
        assert_eq!(expanded.files, 2);

        let narrowed = refresh_database_with_options(
            &db_path,
            &excludes,
            &RefreshOptions {
                include_override: Some(vec![sub_b.clone()]),
                concurrency: 2,
                force_full: false,
                memory_budget_mb: 16,
                background: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(narrowed.rewritten);
        assert_eq!(narrowed.rescanned_dirs, 0, "expected sub_b to be reused on narrowing: {narrowed:?}");
        assert_eq!(narrowed.reused_dirs, 1);
        assert_eq!(narrowed.reused_files, 1);
        assert_eq!(narrowed.files, 1);
    }

    #[test]
    fn indexes_evicted_icloud_stub_by_logical_name_and_extension() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join(".보안계획서.pdf.icloud"), "stub").unwrap();
        fs::create_dir_all(dir.path().join(".tmp")).unwrap();
        fs::write(dir.path().join(".tmp").join("ignored.pdf"), "x").unwrap();

        let db_path = dir.path().join("icloud.lfdb");
        let excludes = ExcludeRules::with_defaults();
        let scanned = scan_roots(&[dir.path().to_path_buf()], &excludes);
        write_database(&db_path, &scanned.roots, &scanned.entries).unwrap();

        let db = MmapDatabase::open(&db_path).unwrap();
        let res = search_database(
            &db,
            &SearchRequest {
                query: "보안 ext:pdf".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].name, ".보안계획서.pdf.icloud");
    }

    #[test]
    fn delta_mode_refresh_persists_lfdelta_without_rewriting_base_lfdb() {
        let dir = tempdir().unwrap();
        let stable = dir.path().join("stable");
        let active = dir.path().join("active");
        let doomed = dir.path().join("doomed");
        fs::create_dir_all(&stable).unwrap();
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&doomed).unwrap();
        fs::write(stable.join("keep-alpha.pdf"), "a").unwrap();
        fs::write(active.join("old-beta.txt"), "b").unwrap();
        fs::write(doomed.join("nested-gone.txt"), "c").unwrap();

        let db_path = dir.path().join("delta-refresh.lfdb");
        let excludes = ExcludeRules::with_defaults();
        let initial = scan_roots(&[dir.path().to_path_buf()], &excludes);
        write_database(&db_path, &initial.roots, &initial.entries).unwrap();
        let base_bytes_before = fs::read(&db_path).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(active.join("added-gamma.docx"), "g").unwrap();
        fs::remove_file(active.join("old-beta.txt")).unwrap();
        fs::remove_dir_all(&doomed).unwrap();
        let fresh_sub = dir.path().join("fresh_sub");
        fs::create_dir_all(&fresh_sub).unwrap();
        fs::write(fresh_sub.join("new-child.md"), "m").unwrap();

        let stats = refresh_database_with_options(
            &db_path,
            &excludes,
            &RefreshOptions {
                include_override: None,
                concurrency: 2,
                force_full: false,
                compact: false,
                delta_min_base_nodes: 1,
                delta_max_entries: 1000,
                memory_budget_mb: 16,
                background: false,
            },
        )
        .unwrap();

        assert!(!stats.rewritten, "base lfdb must not be rewritten: {stats:?}");
        assert!(stats.delta_entries >= 4, "expected persisted delta entries: {stats:?}");
        assert_eq!(fs::read(&db_path).unwrap(), base_bytes_before);
        assert!(crate::delta::delta_path_for(&db_path).exists());

        let db = MmapDatabase::open(&db_path).unwrap();
        let delta = crate::delta::DeltaLayer::load_for_database(
            &db,
            crate::delta::DEFAULT_MAX_DELTA_ENTRIES,
        );
        let r_added = delta.search_merged(
            &db,
            &SearchRequest {
                query: "gamma".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r_added.hits.len(), 1);
        assert_eq!(r_added.hits[0].name, "added-gamma.docx");

        let r_nested_new = delta.search_merged(
            &db,
            &SearchRequest {
                query: "new-child".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r_nested_new.hits.len(), 1);

        let r_removed = delta.search_merged(
            &db,
            &SearchRequest {
                query: "old-beta".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r_removed.hits.len(), 0);

        let r_doomed = delta.search_merged(
            &db,
            &SearchRequest {
                query: "nested-gone".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r_doomed.hits.len(), 0);

        let r_reused = delta.search_merged(
            &db,
            &SearchRequest {
                query: "keep-alpha".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(r_reused.hits.len(), 1);
    }

    #[test]
    fn delta_mode_refresh_compacts_when_budget_exceeded_or_compact_requested() {
        let dir = tempdir().unwrap();
        let active = dir.path().join("active");
        fs::create_dir_all(&active).unwrap();
        fs::write(active.join("seed.txt"), "s").unwrap();

        let db_path = dir.path().join("delta-compact.lfdb");
        let excludes = ExcludeRules::with_defaults();
        let initial = scan_roots(&[dir.path().to_path_buf()], &excludes);
        write_database(&db_path, &initial.roots, &initial.entries).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(active.join("one.txt"), "1").unwrap();
        fs::write(active.join("two.txt"), "2").unwrap();
        fs::write(active.join("three.txt"), "3").unwrap();

        let overflowed = refresh_database_with_options(
            &db_path,
            &excludes,
            &RefreshOptions {
                include_override: None,
                concurrency: 2,
                force_full: false,
                compact: false,
                delta_min_base_nodes: 1,
                delta_max_entries: 1,
                memory_budget_mb: 16,
                background: false,
            },
        )
        .unwrap();
        assert!(overflowed.rewritten);
        assert_eq!(overflowed.delta_entries, 0);
        assert!(!crate::delta::delta_path_for(&db_path).exists());

        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(active.join("four.txt"), "4").unwrap();

        let delta_only = refresh_database_with_options(
            &db_path,
            &excludes,
            &RefreshOptions {
                include_override: None,
                concurrency: 2,
                force_full: false,
                compact: false,
                delta_min_base_nodes: 1,
                delta_max_entries: 100,
                memory_budget_mb: 16,
                background: false,
            },
        )
        .unwrap();
        assert!(!delta_only.rewritten);
        assert!(delta_only.delta_entries >= 1);
        assert!(crate::delta::delta_path_for(&db_path).exists());

        let compacted = refresh_database_with_options(
            &db_path,
            &excludes,
            &RefreshOptions {
                include_override: None,
                concurrency: 2,
                force_full: false,
                compact: true,
                delta_min_base_nodes: 1,
                delta_max_entries: 100,
                memory_budget_mb: 16,
                background: false,
            },
        )
        .unwrap();
        assert!(compacted.rewritten);
        assert_eq!(compacted.delta_entries, 0);
        assert!(!crate::delta::delta_path_for(&db_path).exists());

        let db = MmapDatabase::open(&db_path).unwrap();
        let found = search_database(
            &db,
            &SearchRequest {
                query: "four".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(found.hits.len(), 1);
    }
}
