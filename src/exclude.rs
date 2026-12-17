use crate::builder::STAGING_DIR_PREFIX;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct ExcludeRules {
    fixed_full_paths: HashSet<String>,
    fixed_basenames: HashSet<String>,
    wildcard_patterns: Vec<String>,
    pub exclude_hidden: bool,
}

fn normalize_exclude_path(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    #[cfg(windows)]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_string()
    }
}

fn normalize_exclude_name(name: &str) -> String {
    #[cfg(windows)]
    {
        name.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        name.to_string()
    }
}

impl ExcludeRules {
    pub fn with_defaults() -> Self {
        let mut rules = Self::default();
        for name in [
            ".tmp",
            ".TMP",
            ".Trash",
            ".Trashes",
            ".Spotlight-V100",
            ".fseventsd",
            ".DocumentRevisions-V100",
            ".TemporaryItems",
            ".shortcut-targets-by-id",
            ".file-revisions-by-id",
        ] {
            rules.add_basename(name);
        }
        #[cfg(unix)]
        for p in [
            "/dev",
            "/proc",
            "/sys",
            "/Volumes/com.apple.TimeMachine.localsnapshots",
        ] {
            rules.add_full_path(p);
        }
        #[cfg(windows)]
        for name in ["$Recycle.Bin", "System Volume Information"] {
            rules.add_basename(name);
        }
        rules
    }

    pub fn add_full_path(&mut self, path: &str) {
        let norm = normalize_exclude_path(path);
        if !norm.is_empty() {
            self.fixed_full_paths.insert(norm.clone());
            if let Some(canon) = canonicalize_exclude_path(Path::new(&norm)) {
                let canon_norm = normalize_exclude_path(&canon);
                if !canon_norm.is_empty() {
                    self.fixed_full_paths.insert(canon_norm);
                }
            }
        }
    }

    pub fn add_basename(&mut self, name: &str) {
        if !name.is_empty() {
            self.fixed_basenames.insert(normalize_exclude_name(name));
        }
    }

    pub fn add_wildcard(&mut self, pattern: &str) {
        if !pattern.is_empty() {
            self.wildcard_patterns.push(pattern.to_string());
        }
    }

    pub fn load_exclude_from_file(&mut self, path: &Path) -> std::io::Result<usize> {
        let file = File::open(path)?;
        let reader = BufReader::new(file);
        let mut loaded = 0usize;
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed.contains('*') || trimmed.contains('?') {
                self.add_wildcard(trimmed);
            } else if trimmed.starts_with('/')
                || trimmed.starts_with('\\')
                || (trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':')
            {
                self.add_full_path(trimmed);
            } else {
                self.add_basename(trimmed);
            }
            loaded += 1;
        }
        Ok(loaded)
    }

    #[inline]
    pub fn is_excluded(&self, full_path: &str, basename: &str) -> bool {
        self.is_excluded_with_roots(full_path, basename, &[])
    }

    pub fn is_excluded_with_roots(&self, full_path: &str, basename: &str, roots: &[String]) -> bool {
        if basename.starts_with(STAGING_DIR_PREFIX) {
            return true;
        }
        if !self.fixed_full_paths.is_empty() && self.matches_fixed_full_path(full_path) {
            return true;
        }

        let rel = strip_matching_root(full_path, roots);
        if self.exclude_hidden {
            if basename.starts_with('.') && basename != "." && basename != ".." {
                return true;
            }
            if has_hidden_segment(rel) {
                return true;
            }
        }
        if !self.fixed_basenames.is_empty() {
            let key = normalize_exclude_name(basename);
            if self.fixed_basenames.contains(&key) {
                return true;
            }
            for seg in rel.split(['/', '\\']) {
                if seg.is_empty() {
                    continue;
                }
                let seg_key = normalize_exclude_name(seg);
                if self.fixed_basenames.contains(&seg_key) {
                    return true;
                }
            }
        }
        for pat in &self.wildcard_patterns {
            if wildcard_match(pat, basename) || wildcard_match(pat, full_path) {
                return true;
            }
        }
        false
    }

    fn matches_fixed_full_path(&self, full_path: &str) -> bool {
        let norm = normalize_exclude_path(full_path);
        if norm.is_empty() {
            return false;
        }
        if self.fixed_full_paths.contains(&norm) {
            return true;
        }
        let bytes = norm.as_bytes();
        for (idx, &b) in bytes.iter().enumerate() {
            if (b == b'/' || b == b'\\') && idx > 0 {
                let prefix = &norm[..idx];
                if self.fixed_full_paths.contains(prefix) {
                    return true;
                }
            }
        }
        false
    }
}

fn strip_matching_root<'a>(full_path: &'a str, roots: &[String]) -> &'a str {
    let mut best: Option<&'a str> = None;
    let mut best_len = 0usize;
    for root in roots {
        let trimmed = root.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = full_path.strip_prefix(trimmed)
            && (rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
            && trimmed.len() > best_len
        {
            best_len = trimmed.len();
            best = Some(rest);
        }
    }
    best.unwrap_or(full_path)
}

fn has_hidden_segment(path: &str) -> bool {
    for seg in path.split(['/', '\\']) {
        if seg.starts_with('.') && seg != "." && seg != ".." {
            return true;
        }
    }
    false
}

fn canonicalize_exclude_path(path: &Path) -> Option<String> {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Some(canon.to_string_lossy().into_owned());
    }
    let parent = path.parent()?;
    let name = path.file_name()?;
    let canon_parent = std::fs::canonicalize(parent).ok()?;
    Some(canon_parent.join(name).to_string_lossy().into_owned())
}

pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi].eq_ignore_ascii_case(&t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn matches_fixed_paths_basenames_wildcards_and_hidden() {
        let mut rules = ExcludeRules::with_defaults();
        rules.add_basename("node_modules");
        rules.add_wildcard("*.tmp");
        rules.exclude_hidden = true;

        #[cfg(unix)]
        assert!(rules.is_excluded("/dev", "dev"));
        #[cfg(windows)]
        assert!(rules.is_excluded("C:\\$Recycle.Bin", "$Recycle.Bin"));
        assert!(rules.is_excluded("/a/node_modules", "node_modules"));
        assert!(rules.is_excluded("/a/cache.tmp", "cache.tmp"));
        assert!(rules.is_excluded("/a/.git", ".git"));
        assert!(!rules.is_excluded("/a/report.pdf", "report.pdf"));
    }

    #[test]
    fn loads_exclude_from_file() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "# comment").unwrap();
        writeln!(tmp, "/Users/me/Library/Caches").unwrap();
        writeln!(tmp, "node_modules").unwrap();
        writeln!(tmp, "*.log").unwrap();

        let mut rules = ExcludeRules::default();
        let count = rules.load_exclude_from_file(tmp.path()).unwrap();
        assert_eq!(count, 3);
        assert!(rules.is_excluded("/Users/me/Library/Caches", "Caches"));
        assert!(rules.is_excluded("/x/node_modules", "node_modules"));
        assert!(rules.is_excluded("/x/app.log", "app.log"));
    }

    #[test]
    fn excludes_descendants_of_fixed_paths_basenames_and_hidden_ancestors() {
        let mut rules = ExcludeRules::with_defaults();
        rules.add_full_path("/Users/me/.autorag");
        rules.add_basename("node_modules");

        assert!(rules.is_excluded("/Users/me/.autorag/lightfind/lightfind.lfdb", "lightfind.lfdb"));
        assert!(!rules.is_excluded("/Users/me/.autorag-backup/note.txt", "note.txt"));
        assert!(rules.is_excluded("/Users/me/.Trash/nested/old.txt", "old.txt"));
        assert!(rules.is_excluded("/Volumes/SSD1/.fseventsd/00000001", "00000001"));
        assert!(rules.is_excluded("/work/app/node_modules/pkg/index.js", "index.js"));
        assert!(!rules.is_excluded("/work/app/src/index.js", "index.js"));

        rules.exclude_hidden = true;
        assert!(rules.is_excluded("/work/.cache/nested/item.bin", "item.bin"));
    }

    #[cfg(unix)]
    #[test]
    fn excludes_canonicalized_symlink_full_paths() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real-excluded");
        let link_dir = dir.path().join("link-excluded");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let mut rules = ExcludeRules::default();
        rules.add_full_path(link_dir.to_str().unwrap());

        let canon_child = std::fs::canonicalize(&real_dir).unwrap().join("nested.txt");
        assert!(rules.is_excluded(canon_child.to_str().unwrap(), "nested.txt"));
    }
}
