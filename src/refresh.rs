use crate::exclude::ExcludeRules;
use crate::format::{
    write_database, FormatError, InputEntry, MmapDatabase, FLAG_IS_DIR, FLAG_IS_HIDDEN, ROOT_PARENT,
};
use crate::scanner::clean_path_string;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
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

#[derive(Clone)]
struct CachedFile {
    name: String,
    is_hidden: bool,
    size: u64,
    mtime_secs: i64,
}

struct CachedDir {
    mtime_secs: i64,
    direct_files: Vec<CachedFile>,
    child_dirs: Vec<(String, String, bool, i64)>,
}

struct RefreshChild {
    full_path: PathBuf,
    name: String,
    is_dir: bool,
    is_hidden: bool,
    size: u64,
    mtime_secs: i64,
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

fn build_cached_tree(db: &MmapDatabase) -> HashMap<String, CachedDir> {
    let n = db.node_count();
    let mut full_paths: Vec<String> = vec![String::new(); n as usize];
    let mut dirs: HashMap<String, CachedDir> = HashMap::new();

    for id in 0..n {
        let node = db.hot_node(id);
        let name = db.name_str(node);
        let full = if node.parent_id == ROOT_PARENT {
            name.to_string()
        } else {
            let parent_path = &full_paths[node.parent_id as usize];
            let sep = if parent_path.contains('\\') { '\\' } else { '/' };
            if parent_path.ends_with('/') || parent_path.ends_with('\\') {
                format!("{parent_path}{name}")
            } else {
                format!("{parent_path}{sep}{name}")
            }
        };
        full_paths[id as usize] = full.clone();

        let meta = db.cold_meta(id);
        let is_dir = (node.flags & FLAG_IS_DIR) != 0;
        let is_hidden = (node.flags & FLAG_IS_HIDDEN) != 0;

        if is_dir {
            dirs.entry(full.clone()).or_insert_with(|| CachedDir {
                mtime_secs: meta.mtime_secs,
                direct_files: Vec::new(),
                child_dirs: Vec::new(),
            });
            if node.parent_id != ROOT_PARENT {
                let parent_path = &full_paths[node.parent_id as usize];
                if let Some(parent_entry) = dirs.get_mut(parent_path) {
                    parent_entry.child_dirs.push((
                        name.to_string(),
                        full,
                        is_hidden,
                        meta.mtime_secs,
                    ));
                }
            }
        } else if node.parent_id != ROOT_PARENT {
            let parent_path = &full_paths[node.parent_id as usize];
            if let Some(parent_entry) = dirs.get_mut(parent_path) {
                parent_entry.direct_files.push(CachedFile {
                    name: name.to_string(),
                    is_hidden,
                    size: meta.size,
                    mtime_secs: meta.mtime_secs,
                });
            }
        }
    }
    dirs
}

pub fn refresh_database(
    db_path: &Path,
    excludes: &ExcludeRules,
    concurrency: usize,
    force_full: bool,
) -> Result<RefreshStats, FormatError> {
    let t0 = Instant::now();
    let existing = MmapDatabase::open(db_path)?;
    let roots: Vec<PathBuf> = existing.roots().iter().map(PathBuf::from).collect();
    let old_file_count = existing.header().file_count;
    let old_folder_count = existing.header().folder_count;
    let cached = build_cached_tree(&existing);
    drop(existing);

    let run_refresh = || {
        let visited: Mutex<HashSet<DirKey>> = Mutex::new(HashSet::with_capacity(cached.len().max(1024)));
        let reused_dirs = AtomicUsize::new(0);
        let rescanned_dirs = AtomicUsize::new(0);
        let removed_dirs = AtomicUsize::new(0);
        let reused_files = AtomicUsize::new(0);
        let scanned_files = AtomicUsize::new(0);

        let mut entries: Vec<InputEntry> = Vec::with_capacity(cached.len() * 8);
        let mut root_strings: Vec<String> = Vec::with_capacity(roots.len());
        let mut frontier: Vec<(u32, PathBuf, i64)> = Vec::new();

        for root in &roots {
            let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
            let meta = match fs::metadata(&canonical) {
                Ok(m) => m,
                Err(_) => {
                    removed_dirs.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            };
            let root_str = clean_path_string(&canonical);
            let key = dir_key(&canonical, &meta);
            if !visited.lock().unwrap().insert(key) {
                continue;
            }
            let mtime = mtime_from_meta(&meta);
            let id = entries.len() as u32;
            root_strings.push(root_str.clone());
            entries.push(InputEntry {
                parent_id: ROOT_PARENT,
                name: root_str.clone(),
                is_dir: meta.is_dir(),
                is_hidden: false,
                size: if meta.is_dir() { 0 } else { meta.len() },
                mtime_secs: mtime,
            });
            if meta.is_dir() {
                frontier.push((id, PathBuf::from(&root_str), mtime));
            }
        }

        while !frontier.is_empty() {
            let wave: Vec<(u32, Vec<RefreshChild>)> = frontier
                .par_iter()
                .filter_map(|(parent_id, dir_path, dir_mtime)| {
                    let dir_key_str = clean_path_string(dir_path);
                    if !force_full
                        && *dir_mtime > 0
                        && let Some(hit) = cached.get(&dir_key_str)
                        && hit.mtime_secs == *dir_mtime
                    {
                        reused_dirs.fetch_add(1, Ordering::Relaxed);
                        reused_files.fetch_add(hit.direct_files.len(), Ordering::Relaxed);
                        let mut children =
                            Vec::with_capacity(hit.direct_files.len() + hit.child_dirs.len());
                        for f in &hit.direct_files {
                            children.push(RefreshChild {
                                full_path: dir_path.join(&f.name),
                                name: f.name.clone(),
                                is_dir: false,
                                is_hidden: f.is_hidden,
                                size: f.size,
                                mtime_secs: f.mtime_secs,
                            });
                        }
                        for (child_name, child_full, child_hidden, _) in &hit.child_dirs {
                            let child_pb = PathBuf::from(child_full);
                            match fs::symlink_metadata(&child_pb) {
                                Ok(meta) => {
                                    let reparse = is_reparse_or_symlink(&meta);
                                    let is_dir = !reparse && meta.is_dir();
                                    if is_dir {
                                        let key = dir_key(&child_pb, &meta);
                                        if !visited.lock().unwrap().insert(key) {
                                            continue;
                                        }
                                    }
                                    children.push(RefreshChild {
                                        full_path: child_pb,
                                        name: child_name.clone(),
                                        is_dir,
                                        is_hidden: *child_hidden,
                                        size: if is_dir { 0 } else { meta.len() },
                                        mtime_secs: mtime_from_meta(&meta),
                                    });
                                }
                                Err(_) => {
                                    removed_dirs.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        return Some((*parent_id, children));
                    }

                    rescanned_dirs.fetch_add(1, Ordering::Relaxed);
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
                        if is_dir {
                            let key = dir_key(&full_path, &meta);
                            if !visited.lock().unwrap().insert(key) {
                                continue;
                            }
                        } else {
                            scanned_files.fetch_add(1, Ordering::Relaxed);
                        }
                        children.push(RefreshChild {
                            full_path,
                            name: name.clone(),
                            is_dir,
                            is_hidden: is_hidden_entry(&name, &meta),
                            size: if is_dir { 0 } else { meta.len() },
                            mtime_secs: mtime_from_meta(&meta),
                        });
                    }
                    Some((*parent_id, children))
                })
                .collect();

            frontier.clear();
            for (parent_id, children) in wave {
                for child in children {
                    let id = entries.len() as u32;
                    let is_dir = child.is_dir;
                    let full_path = child.full_path;
                    let mtime = child.mtime_secs;
                    entries.push(InputEntry {
                        parent_id,
                        name: child.name,
                        is_dir,
                        is_hidden: child.is_hidden,
                        size: child.size,
                        mtime_secs: mtime,
                    });
                    if is_dir {
                        frontier.push((id, full_path, mtime));
                    }
                }
            }
        }

        (
            root_strings,
            entries,
            reused_dirs.into_inner(),
            rescanned_dirs.into_inner(),
            removed_dirs.into_inner(),
            reused_files.into_inner(),
            scanned_files.into_inner(),
        )
    };

    let (root_strings, entries, reused_dirs, rescanned_dirs, removed_dirs, reused_files, scanned_files) =
        if concurrency > 0 {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(concurrency)
                .build()
                .map_err(|e| FormatError::Io(std::io::Error::other(e.to_string())))?;
            pool.install(run_refresh)
        } else {
            run_refresh()
        };

    drop(cached);

    let mut new_files = 0u32;
    let mut new_folders = 0u32;
    for e in &entries {
        if e.is_dir {
            new_folders += 1;
        } else {
            new_files += 1;
        }
    }

    let changed = rescanned_dirs > 0
        || removed_dirs > 0
        || new_files != old_file_count
        || new_folders != old_folder_count
        || force_full;

    if changed {
        write_database(db_path, &root_strings, &entries)?;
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

        let noop = refresh_database(&db_path, &excludes, 4, false).unwrap();
        assert_eq!(noop.rescanned_dirs, 0);
        assert!(noop.reused_dirs >= 3);
        assert_eq!(noop.reused_files, 2);
        assert!(!noop.rewritten);

        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(active.join("added-gamma.docx"), "g").unwrap();
        fs::remove_file(active.join("old-beta.txt")).unwrap();

        let inc = refresh_database(&db_path, &excludes, 4, false).unwrap();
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
