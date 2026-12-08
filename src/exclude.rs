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

impl ExcludeRules {
    pub fn with_defaults() -> Self {
        let mut rules = Self::default();
        for p in [
            "/dev",
            "/proc",
            "/sys",
            "/Volumes/com.apple.TimeMachine.localsnapshots",
        ] {
            rules.add_full_path(p);
        }
        rules
    }

    pub fn add_full_path(&mut self, path: &str) {
        let trimmed = path.trim_end_matches('/');
        if !trimmed.is_empty() {
            self.fixed_full_paths.insert(trimmed.to_string());
        }
    }

    pub fn add_basename(&mut self, name: &str) {
        if !name.is_empty() {
            self.fixed_basenames.insert(name.to_string());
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
            } else if trimmed.starts_with('/') {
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
        if self.exclude_hidden && basename.starts_with('.') && basename != "." && basename != ".." {
            return true;
        }
        if !self.fixed_basenames.is_empty() && self.fixed_basenames.contains(basename) {
            return true;
        }
        if !self.fixed_full_paths.is_empty() && self.fixed_full_paths.contains(full_path) {
            return true;
        }
        for pat in &self.wildcard_patterns {
            if wildcard_match(pat, basename) || wildcard_match(pat, full_path) {
                return true;
            }
        }
        false
    }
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

        assert!(rules.is_excluded("/dev", "dev"));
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
}
