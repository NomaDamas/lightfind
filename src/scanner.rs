use crate::exclude::ExcludeRules;
use crate::format::{InputEntry, ROOT_PARENT};
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone)]
pub struct ScanResult {
    pub roots: Vec<String>,
    pub entries: Vec<InputEntry>,
}

struct ScannedChild {
    full_path: PathBuf,
    name: String,
    is_dir: bool,
    is_hidden: bool,
    size: u64,
    mtime_secs: i64,
}

fn mtime_from_meta(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn canonical_root_string(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw == "/" {
        "/".to_string()
    } else {
        raw.trim_end_matches('/').to_string()
    }
}

pub fn scan_roots(roots: &[PathBuf], excludes: &ExcludeRules) -> ScanResult {
    let visited: Mutex<HashSet<(u64, u64)>> = Mutex::new(HashSet::with_capacity(65536));
    let mut entries: Vec<InputEntry> = Vec::with_capacity(65536);
    let mut root_strings: Vec<String> = Vec::with_capacity(roots.len());
    let mut frontier: Vec<(u32, PathBuf)> = Vec::new();

    for root in roots {
        let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        let meta = match fs::metadata(&canonical) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let root_str = canonical_root_string(&canonical);
        let dev_ino = (meta.dev(), meta.ino());
        if !visited.lock().unwrap().insert(dev_ino) {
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
            frontier.push((id, canonical));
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
                    let full_str = full_path.to_string_lossy();
                    if excludes.is_excluded(&full_str, &name) {
                        continue;
                    }
                    let meta = match fs::symlink_metadata(&full_path) {
                        Ok(m) => m,
                        Err(_) => continue,
                    };
                    let is_symlink = meta.file_type().is_symlink();
                    let is_dir = !is_symlink && meta.is_dir();
                    if is_dir {
                        let dev_ino = (meta.dev(), meta.ino());
                        if !visited.lock().unwrap().insert(dev_ino) {
                            continue;
                        }
                    }
                    let is_hidden = name.starts_with('.');
                    children.push(ScannedChild {
                        full_path,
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
                if is_dir {
                    frontier.push((id, full_path));
                }
            }
        }
    }

    ScanResult {
        roots: root_strings,
        entries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    #[test]
    fn scans_tree_respecting_excludes_and_symlink_loops() {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("sub");
        let nm = dir.path().join("node_modules");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&nm).unwrap();
        fs::write(sub.join("hello.txt"), "hi").unwrap();
        fs::write(nm.join("ignored.js"), "x").unwrap();
        let _ = symlink(dir.path(), sub.join("loop_link"));

        let mut excludes = ExcludeRules::default();
        excludes.add_basename("node_modules");

        let scanned = scan_roots(&[dir.path().to_path_buf()], &excludes);
        let names: Vec<&str> = scanned.entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"hello.txt"));
        assert!(!names.contains(&"ignored.js"));
        assert!(names.contains(&"loop_link"));
    }
}
