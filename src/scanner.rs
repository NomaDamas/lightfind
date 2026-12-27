use crate::builder::StreamingDatabaseBuilder;
use crate::exclude::ExcludeRules;
use crate::format::{DatabaseHeader, FormatError, InputEntry, ROOT_PARENT};
use crate::qos::{
    effective_concurrency_for, effective_memory_budget_mb, memory_budget_bytes,
    release_allocator_memory,
};
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;

#[derive(Debug, Clone)]
pub struct ScanResult {
    pub roots: Vec<String>,
    pub entries: Vec<InputEntry>,
}

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub concurrency: usize,
    pub memory_budget_mb: usize,
    pub background: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            concurrency: 0,
            memory_budget_mb: 0,
            background: true,
        }
    }
}

struct ScannedChild {
    full_path: Option<PathBuf>,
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

pub fn clean_path_cow(path: &Path) -> Cow<'_, str> {
    match path.to_string_lossy() {
        Cow::Borrowed(raw) => {
            let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
            if stripped == "/" {
                return Cow::Borrowed("/");
            }
            if stripped.len() == 3 && stripped.as_bytes()[1] == b':' && stripped.ends_with('\\') {
                return Cow::Borrowed(stripped);
            }
            Cow::Borrowed(stripped.trim_end_matches(['/', '\\']))
        }
        Cow::Owned(raw) => {
            let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
            if stripped == "/" {
                return Cow::Borrowed("/");
            }
            if stripped.len() == 3 && stripped.as_bytes()[1] == b':' && stripped.ends_with('\\') {
                return Cow::Owned(stripped.to_string());
            }
            Cow::Owned(stripped.trim_end_matches(['/', '\\']).to_string())
        }
    }
}

pub fn clean_path_string(path: &Path) -> String {
    clean_path_cow(path).into_owned()
}

pub fn scan_roots(roots: &[PathBuf], excludes: &ExcludeRules) -> ScanResult {
    let visited: Mutex<HashSet<DirKey>> = Mutex::new(HashSet::with_capacity(65536));
    let mut entries: Vec<InputEntry> = Vec::with_capacity(65536);
    let mut root_strings: Vec<String> = Vec::with_capacity(roots.len());
    let mut frontier: Vec<(u32, PathBuf)> = Vec::new();

    for root in roots {
        let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        let meta = match fs::metadata(&canonical) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let root_str = clean_path_string(&canonical);
        let key = dir_key(&canonical, &meta);
        if !visited.lock().unwrap().insert(key) {
            continue;
        }
        let id = entries.len() as u32;
        root_strings.push(root_str.clone());
        entries.push(InputEntry {
            parent_id: ROOT_PARENT,
            name: root_str,
            is_dir: meta.is_dir(),
            is_hidden: false,
            size: if meta.is_dir() { 0 } else { meta.len() },
            mtime_secs: mtime_from_meta(&meta),
        });
        if meta.is_dir() {
            frontier.push((id, PathBuf::from(&entries[id as usize].name)));
        }
    }

    while !frontier.is_empty() {
        let wave: Vec<(u32, Vec<ScannedChild>)> = frontier
            .par_iter()
            .filter_map(|(parent_id, dir_path)| {
                let rd = fs::read_dir(dir_path).ok()?;
                let mut children = Vec::new();
                for item in rd.flatten() {
                    let file_name = item.file_name();
                    let name = file_name.to_string_lossy().into_owned();
                    let full_path = item.path();
                    {
                        let full_str = clean_path_cow(&full_path);
                        if excludes.is_excluded_with_roots(full_str.as_ref(), &name, &root_strings) {
                            continue;
                        }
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
                    }
                    let is_hidden = is_hidden_entry(&name, &meta);
                    children.push(ScannedChild {
                        full_path: if is_dir { Some(full_path) } else { None },
                        name,
                        is_dir,
                        is_hidden,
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
                entries.push(InputEntry {
                    parent_id,
                    name: child.name,
                    is_dir,
                    is_hidden: child.is_hidden,
                    size: child.size,
                    mtime_secs: child.mtime_secs,
                });
                if let Some(dir_path) = full_path {
                    frontier.push((id, dir_path));
                }
            }
        }
    }

    ScanResult {
        roots: root_strings,
        entries,
    }
}

pub fn scan_roots_to_database(
    db_path: &Path,
    roots: &[PathBuf],
    excludes: &ExcludeRules,
    options: &ScanOptions,
) -> Result<DatabaseHeader, FormatError> {
    let concurrency = effective_concurrency_for(options.concurrency, !options.background);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(concurrency)
        .build()
        .map_err(|e| FormatError::Io(std::io::Error::other(e.to_string())))?;

    let mut builder = StreamingDatabaseBuilder::new(
        db_path,
        memory_budget_bytes(effective_memory_budget_mb(options.memory_budget_mb)),
    )?;
    let visited: Mutex<HashSet<DirKey>> = Mutex::new(HashSet::with_capacity(16_384));
    let mut root_strings: Vec<String> = Vec::with_capacity(roots.len());
    let mut pending: Vec<(u32, PathBuf)> = Vec::new();

    for root in roots {
        let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        let meta = match fs::metadata(&canonical) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let root_str = clean_path_string(&canonical);
        let key = dir_key(&canonical, &meta);
        if !visited.lock().unwrap().insert(key) {
            continue;
        }
        let is_dir = meta.is_dir();
        let id = builder.push_entry(
            ROOT_PARENT,
            &root_str,
            is_dir,
            false,
            if is_dir { 0 } else { meta.len() },
            mtime_from_meta(&meta),
        )?;
        root_strings.push(root_str.clone());
        if is_dir {
            pending.push((id, PathBuf::from(root_str)));
        }
    }

    let batch_size = (concurrency * 16).clamp(16, 64);
    let mut batch: Vec<(u32, PathBuf)> = Vec::with_capacity(batch_size);

    while !pending.is_empty() {
        batch.clear();
        let take = pending.len().min(batch_size);
        let split_at = pending.len() - take;
        batch.extend(pending.drain(split_at..));

        let wave: Vec<(u32, Vec<ScannedChild>)> = pool.install(|| {
            batch
                .par_iter()
                .filter_map(|(parent_id, dir_path)| {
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
                        if is_dir {
                            let key = dir_key(&full_path, &meta);
                            if !visited.lock().unwrap().insert(key) {
                                continue;
                            }
                        }
                        let is_hidden = is_hidden_entry(&name, &meta);
                        children.push(ScannedChild {
                            full_path: if is_dir { Some(full_path) } else { None },
                            name,
                            is_dir,
                            is_hidden,
                            size: if is_dir { 0 } else { meta.len() },
                            mtime_secs: mtime_from_meta(&meta),
                        });
                    }
                    Some((*parent_id, children))
                })
                .collect()
        });

        for (parent_id, children) in wave {
            for child in children {
                let id = builder.push_entry(
                    parent_id,
                    &child.name,
                    child.is_dir,
                    child.is_hidden,
                    child.size,
                    child.mtime_secs,
                )?;
                if let Some(dir_path) = child.full_path {
                    pending.push((id, dir_path));
                }
            }
        }

        if options.background {
            std::thread::yield_now();
        }
    }

    drop(visited);
    drop(pending);
    drop(batch);
    release_allocator_memory();
    builder.finish(db_path, &root_strings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn scans_tree_respecting_excludes() {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("sub");
        let nm = dir.path().join("node_modules");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&nm).unwrap();
        fs::write(sub.join("hello.txt"), "hi").unwrap();
        fs::write(nm.join("ignored.js"), "x").unwrap();

        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(dir.path(), sub.join("loop_link"));

        let mut excludes = ExcludeRules::default();
        excludes.add_basename("node_modules");

        let scanned = scan_roots(&[dir.path().to_path_buf()], &excludes);
        let names: Vec<&str> = scanned.entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"hello.txt"));
        assert!(!names.contains(&"ignored.js"));
    }

    #[test]
    fn strips_windows_verbatim_prefix() {
        let p = Path::new(r"\\?\C:\Users\jeffrey\Documents\");
        assert_eq!(clean_path_string(p), r"C:\Users\jeffrey\Documents");
        let drive = Path::new(r"\\?\C:\");
        assert_eq!(clean_path_string(drive), r"C:\");
    }

    #[test]
    fn streaming_scan_writes_searchable_database_respecting_excludes() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("tree");
        let sub = root.join("nested").join("deep");
        let nm = root.join("node_modules");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&nm).unwrap();
        fs::write(sub.join("보안계획서.pdf"), "data").unwrap();
        fs::write(nm.join("ignored.js"), "x").unwrap();

        let mut excludes = ExcludeRules::default();
        excludes.add_basename("node_modules");
        let db_path = dir.path().join("stream.lfdb");

        let hdr = scan_roots_to_database(
            &db_path,
            &[root],
            &excludes,
            &ScanOptions {
                concurrency: 2,
                memory_budget_mb: 16,
                background: false,
            },
        )
        .unwrap();
        assert_eq!(hdr.file_count, 1);
        assert_eq!(hdr.folder_count, 3);

        let opened = crate::format::MmapDatabase::open(&db_path).unwrap();
        let res = crate::query::search_database(
            &opened,
            &crate::query::SearchRequest {
                query: "ㅂㅇㄱㅎ".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].name, "보안계획서.pdf");
    }
}
