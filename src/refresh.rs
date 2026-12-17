use crate::builder::StreamingDatabaseBuilder;
use crate::exclude::ExcludeRules;
use crate::format::{
    FormatError, MmapDatabase, FLAG_IS_DIR, FLAG_IS_HIDDEN, ROOT_PARENT,
};
use crate::qos::{
    effective_concurrency, memory_budget_bytes, DEFAULT_GENTLE_CONCURRENCY,
    DEFAULT_MEMORY_BUDGET_MB,
};
use crate::scanner::clean_path_string;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Instant, UNIX_EPOCH};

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
    pub elapsed_secs: f64,
}

#[derive(Debug, Clone)]
pub struct RefreshOptions {
    pub include_override: Option<Vec<PathBuf>>,
    pub concurrency: usize,
    pub force_full: bool,
    pub memory_budget_mb: usize,
    pub background: bool,
}

impl Default for RefreshOptions {
    fn default() -> Self {
        Self {
            include_override: None,
            concurrency: DEFAULT_GENTLE_CONCURRENCY,
            force_full: false,
            memory_budget_mb: DEFAULT_MEMORY_BUDGET_MB,
            background: true,
        }
    }
}

struct RefreshChild {
    full_path: PathBuf,
    name: String,
    is_dir: bool,
    is_hidden: bool,
    size: u64,
    mtime_secs: i64,
    old_id: Option<u32>,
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
        let mut deduped: Vec<(u32, u32, u32)> = Vec::with_capacity(ranges.len());
        let mut i = 0usize;
        while i < ranges.len() {
            let p = ranges[i].0;
            let mut j = i + 1;
            while j < ranges.len() && ranges[j].0 == p {
                j += 1;
            }
            if j == i + 1 {
                deduped.push(ranges[i]);
            } else {
                non_contiguous.insert(p);
            }
            i = j;
        }

        db.advise_dontneed();
        Self {
            ranges: deduped,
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
    let concurrency = effective_concurrency(options.concurrency);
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
                    for cid in start..end {
                        if dirty.load(Ordering::Relaxed) {
                            return Vec::new();
                        }
                        let node = existing.hot_node(cid);
                        let name = existing.name_str(node);
                        let child_path = dir_path.join(name);
                        let child_str = clean_path_string(&child_path);
                        if excludes.is_excluded_with_roots(&child_str, name, root_strings) {
                            dirty.store(true, Ordering::Relaxed);
                            return Vec::new();
                        }
                        if (node.flags & FLAG_IS_DIR) != 0 {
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
            memory_budget_mb: DEFAULT_MEMORY_BUDGET_MB,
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
    let existing = MmapDatabase::open(db_path)?;
    let old_roots_list: Vec<String> = existing.roots().to_vec();
    let target_roots: Vec<PathBuf> = match &options.include_override {
        Some(list) if !list.is_empty() => list.clone(),
        _ => old_roots_list.iter().map(PathBuf::from).collect(),
    };
    let old_file_count = existing.header().file_count;
    let old_folder_count = existing.header().folder_count;
    let old_index = OldTreeIndex::build(&existing);

    let concurrency = effective_concurrency(options.concurrency);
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
    if !options.force_full && roots_match && !root_items.is_empty() {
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
            return Ok(RefreshStats {
                files: old_file_count,
                folders: old_folder_count,
                reused_dirs: probe.reused_dirs,
                rescanned_dirs: 0,
                removed_dirs: 0,
                reused_files: probe.reused_files,
                scanned_files: 0,
                rewritten: false,
                elapsed_secs: t0.elapsed().as_secs_f64(),
            });
        }
    }

    let mut builder =
        StreamingDatabaseBuilder::new(db_path, memory_budget_bytes(options.memory_budget_mb))?;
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
                        for cid in start..end {
                            let node = existing.hot_node(cid);
                            let name = existing.name_str(node);
                            let child_path = dir_path.join(name);
                            let child_str = clean_path_string(&child_path);
                            if excludes.is_excluded_with_roots(&child_str, name, &root_strings) {
                                removed_dirs.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            let is_dir_flag = (node.flags & FLAG_IS_DIR) != 0;
                            let is_hidden = (node.flags & FLAG_IS_HIDDEN) != 0;
                            if is_dir_flag {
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
                                                full_path: child_path,
                                                name: name.to_string(),
                                                is_dir: true,
                                                is_hidden,
                                                size: 0,
                                                mtime_secs: mtime_from_meta(&meta),
                                                old_id: Some(cid),
                                            });
                                        } else {
                                            children.push(RefreshChild {
                                                full_path: child_path,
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
                                    full_path: child_path,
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
                        let full_str = clean_path_string(&full_path);
                        if excludes.is_excluded_with_roots(&full_str, &name, &root_strings) {
                            continue;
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
                        children.push(RefreshChild {
                            full_path,
                            name: name.clone(),
                            is_dir,
                            is_hidden: is_hidden_entry(&name, &meta),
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
                if child.is_dir {
                    pending.push((id, child.full_path, child.mtime_secs, child.old_id));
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
        || options.force_full;

    drop(visited);
    drop(pending);
    drop(batch);
    drop(old_index);
    drop(existing);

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
}
