use crate::builder::STAGING_DIR_PREFIX;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

#[derive(Debug, Clone)]
enum WildcardRule {
    Suffix(String),
    PrefixAndWildcard { prefix: String, pattern: String },
    General(String),
}

impl WildcardRule {
    fn compile(pattern: &str) -> Self {
        if let Some(suffix) = pattern.strip_prefix('*')
            && !suffix.is_empty()
            && !suffix.contains('*')
            && !suffix.contains('?')
        {
            return Self::Suffix(suffix.to_string());
        }
        let first_wild = pattern.find(['*', '?']).unwrap_or(pattern.len());
        if first_wild > 0 {
            return Self::PrefixAndWildcard {
                prefix: pattern[..first_wild].to_string(),
                pattern: pattern.to_string(),
            };
        }
        Self::General(pattern.to_string())
    }

    #[inline]
    fn matches(&self, text: &str) -> bool {
        match self {
            Self::Suffix(suffix) => ends_with_ignore_ascii_case(text, suffix),
            Self::PrefixAndWildcard { prefix, pattern } => {
                starts_with_ignore_ascii_case(text, prefix) && wildcard_match(pattern, text)
            }
            Self::General(pattern) => wildcard_match(pattern, text),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExcludeRules {
    fixed_full_paths: HashSet<String>,
    fixed_basenames: HashSet<String>,
    fixed_segment_pairs: Vec<(String, String)>,
    basename_wildcards: Vec<WildcardRule>,
    path_wildcards: Vec<WildcardRule>,
    pub exclude_hidden: bool,
}

#[inline]
fn normalize_exclude_path(path: &str) -> Cow<'_, str> {
    let trimmed = path.trim_end_matches(['/', '\\']);
    #[cfg(windows)]
    {
        if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(trimmed.to_ascii_lowercase())
        } else {
            Cow::Borrowed(trimmed)
        }
    }
    #[cfg(not(windows))]
    {
        Cow::Borrowed(trimmed)
    }
}

#[inline]
fn normalize_exclude_name(name: &str) -> Cow<'_, str> {
    #[cfg(windows)]
    {
        if name.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(name.to_ascii_lowercase())
        } else {
            Cow::Borrowed(name)
        }
    }
    #[cfg(not(windows))]
    {
        Cow::Borrowed(name)
    }
}

#[inline]
fn starts_with_ignore_ascii_case(text: &str, prefix: &str) -> bool {
    let tb = text.as_bytes();
    let pb = prefix.as_bytes();
    tb.len() >= pb.len() && tb[..pb.len()].eq_ignore_ascii_case(pb)
}

#[inline]
fn ends_with_ignore_ascii_case(text: &str, suffix: &str) -> bool {
    let tb = text.as_bytes();
    let sb = suffix.as_bytes();
    tb.len() >= sb.len() && tb[tb.len() - sb.len()..].eq_ignore_ascii_case(sb)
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
        #[cfg(target_os = "macos")]
        {
            for p in ["/private/var/vm", "/System/Volumes/Data"] {
                rules.add_full_path(p);
            }
            rules.add_basename("Backups.backupdb");
            rules.add_segment_pair("Library", "Caches");
            for pat in [
                "/Volumes/*TimeMachine*",
                "/Volumes/*Time Machine*",
                "*.previous",
                "*.inprogress",
            ] {
                rules.add_wildcard(pat);
            }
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
            let owned = norm.into_owned();
            if let Some(canon) = canonicalize_exclude_path(Path::new(&owned)) {
                let canon_norm = normalize_exclude_path(&canon);
                if !canon_norm.is_empty() {
                    self.fixed_full_paths.insert(canon_norm.into_owned());
                }
            }
            self.fixed_full_paths.insert(owned);
        }
    }

    pub fn add_basename(&mut self, name: &str) {
        if !name.is_empty() {
            self.fixed_basenames
                .insert(normalize_exclude_name(name).into_owned());
        }
    }

    pub fn add_segment_pair(&mut self, parent: &str, child: &str) {
        if !parent.is_empty() && !child.is_empty() {
            self.fixed_segment_pairs.push((
                normalize_exclude_name(parent).into_owned(),
                normalize_exclude_name(child).into_owned(),
            ));
        }
    }

    pub fn add_wildcard(&mut self, pattern: &str) {
        if pattern.is_empty() {
            return;
        }
        let rule = WildcardRule::compile(pattern);
        if pattern.contains('/') || pattern.contains('\\') {
            self.path_wildcards.push(rule);
        } else {
            self.basename_wildcards.push(rule);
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
            if self.fixed_basenames.contains(key.as_ref()) {
                return true;
            }
            for seg in rel.split(['/', '\\']) {
                if seg.is_empty() {
                    continue;
                }
                let seg_key = normalize_exclude_name(seg);
                if self.fixed_basenames.contains(seg_key.as_ref()) {
                    return true;
                }
            }
        }
        if !self.fixed_segment_pairs.is_empty() && self.matches_segment_pair(full_path) {
            return true;
        }
        if !self.basename_wildcards.is_empty() {
            for rule in &self.basename_wildcards {
                if rule.matches(basename) {
                    return true;
                }
            }
            for seg in rel.split(['/', '\\']) {
                if seg.is_empty() {
                    continue;
                }
                for rule in &self.basename_wildcards {
                    if rule.matches(seg) {
                        return true;
                    }
                }
            }
        }
        for rule in &self.path_wildcards {
            if rule.matches(full_path) {
                return true;
            }
        }
        false
    }

    fn matches_segment_pair(&self, full_path: &str) -> bool {
        let mut prev: Option<&str> = None;
        for seg in full_path.split(['/', '\\']) {
            if seg.is_empty() {
                continue;
            }
            if let Some(p) = prev {
                let p_key = normalize_exclude_name(p);
                let s_key = normalize_exclude_name(seg);
                for (want_parent, want_child) in &self.fixed_segment_pairs {
                    if p_key.as_ref() == want_parent && s_key.as_ref() == want_child {
                        return true;
                    }
                }
            }
            prev = Some(seg);
        }
        false
    }

    fn matches_fixed_full_path(&self, full_path: &str) -> bool {
        let norm = normalize_exclude_path(full_path);
        let norm_ref = norm.as_ref();
        if norm_ref.is_empty() {
            return false;
        }
        if self.fixed_full_paths.contains(norm_ref) {
            return true;
        }
        let bytes = norm_ref.as_bytes();
        for (idx, &b) in bytes.iter().enumerate() {
            if (b == b'/' || b == b'\\') && idx > 0 {
                let prefix = &norm_ref[..idx];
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

fn wildcard_match_bytes(p: &[u8], t: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi].eq_ignore_ascii_case(&t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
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
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    if pattern.is_ascii() && text.is_ascii() {
        return wildcard_match_bytes(pattern.as_bytes(), text.as_bytes());
    }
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

    #[cfg(target_os = "macos")]
    #[test]
    fn defaults_exclude_macos_os_and_timemachine_paths_without_blocking_dev_folders() {
        let rules = ExcludeRules::with_defaults();

        assert!(rules.is_excluded("/Volumes/TimeMachine/2026-12-26/Users/me/a.txt", "a.txt"));
        assert!(rules.is_excluded("/Volumes/My Time Machine/Backups/a.txt", "a.txt"));
        assert!(rules.is_excluded("/Volumes/Backup/2026-12-26-120000.previous", "2026-12-26-120000.previous"));
        assert!(rules.is_excluded("/Volumes/Backup/2026-12-26-120000.previous/Users/me/doc.pdf", "doc.pdf"));
        assert!(rules.is_excluded("/Volumes/Backup/2026-12-26-120000.inprogress/a.txt", "a.txt"));
        assert!(rules.is_excluded("/Volumes/Backup/Backups.backupdb/Mac/a.txt", "a.txt"));
        assert!(rules.is_excluded("/Users/me/Library/Caches/com.app/data.bin", "data.bin"));
        assert!(rules.is_excluded("/Library/Caches/item.bin", "item.bin"));
        assert!(rules.is_excluded("/private/var/vm/swapfile0", "swapfile0"));
        assert!(rules.is_excluded("/System/Volumes/Data/Users/me/report.pdf", "report.pdf"));

        assert!(!rules.is_excluded("/Users/me/Documents/report.pdf", "report.pdf"));
        assert!(!rules.is_excluded("/Users/me/Caches/app.json", "app.json"));
        assert!(!rules.is_excluded("/Users/me/repo/.git/HEAD", "HEAD"));
        assert!(!rules.is_excluded("/Users/me/repo/node_modules/pkg/index.js", "index.js"));
        assert!(!rules.is_excluded("/Users/me/repo/target/debug/app", "app"));
    }
}
