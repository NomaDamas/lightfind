use crate::format::{HotNode, MmapDatabase, FLAG_IS_DIR, FLAG_IS_HIDDEN, ROOT_PARENT};
use crate::grams::{compact_key, logical_name, normalize_key};
use std::collections::HashMap;

pub const CLASS_UNKNOWN: u8 = 0;
pub const CLASS_NORMAL: u8 = 1;
pub const CLASS_NOISE: u8 = 2;

pub const TIER_RANDOM_HASH: u8 = 0;
pub const TIER_SUBSTRING: u8 = 1;
pub const TIER_BOUNDARY: u8 = 2;
pub const TIER_PREFIX: u8 = 3;
pub const TIER_EXACT: u8 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct HotRankKey {
    pub normal_zone: bool,
    pub not_noise_ext: bool,
    pub match_tier: u8,
    pub multi_term_order: u8,
    pub proximity_bps: u16,
    pub coverage_bps: u16,
    pub content_kind: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FullRankKey {
    pub hot: HotRankKey,
    pub non_empty: bool,
    pub inv_depth: u8,
    pub mtime_secs: i64,
}

#[derive(Debug, Clone)]
pub struct NodeClassTable {
    classes: Vec<u8>,
}

impl NodeClassTable {
    pub fn build(db: &MmapDatabase) -> Self {
        let count = db.node_count() as usize;
        let mut classes = vec![CLASS_UNKNOWN; count];
        for id in 0..count as u32 {
            resolve_node_class_vec(db, id, &mut classes);
        }
        Self { classes }
    }

    #[inline]
    pub fn is_normal(&self, id: u32) -> bool {
        self.classes.get(id as usize).copied().unwrap_or(CLASS_NORMAL) != CLASS_NOISE
    }
}

#[derive(Debug, Default)]
pub struct LazyNoiseCache {
    map: HashMap<u32, u8>,
}

impl LazyNoiseCache {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            map: HashMap::with_capacity(cap),
        }
    }

    pub fn is_normal(&mut self, db: &MmapDatabase, id: u32) -> bool {
        resolve_node_class_map(db, id, &mut self.map) != CLASS_NOISE
    }
}

fn is_icloud_stub(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".icloud") && name.len() > 8
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.') && name != "." && name != ".." && !is_icloud_stub(name)
}

fn is_bundle_dir_name(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    ext.eq_ignore_ascii_case("app")
        || ext.eq_ignore_ascii_case("framework")
        || ext.eq_ignore_ascii_case("kext")
        || ext.eq_ignore_ascii_case("xpc")
        || ext.eq_ignore_ascii_case("bundle")
        || ext.eq_ignore_ascii_case("plugin")
        || ext.eq_ignore_ascii_case("appex")
}

fn is_bundle_internal_dir(name: &str) -> bool {
    name.eq_ignore_ascii_case("Contents") || name.eq_ignore_ascii_case("Versions")
}

fn is_noise_segment_name(name: &str) -> bool {
    const NOISE_DIRS: &[&str] = &[
        "node_modules",
        ".git",
        ".hg",
        ".svn",
        "__pycache__",
        ".venv",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
        ".next",
        ".nuxt",
        ".turbo",
        ".parcel-cache",
        ".gradle",
        ".m2",
        ".cargo",
        ".rustup",
        ".npm",
        ".pnpm-store",
        ".yarn",
        "DerivedData",
        "Caches",
        "CacheStorage",
        "Code Cache",
        "GPUCache",
        "DawnCache",
        "ShaderCache",
        "Service Worker",
        "CrashPad",
        "IndexedDB",
        "Local Storage",
        "Session Storage",
        "WebStorage",
    ];
    NOISE_DIRS.iter().any(|&d| name.eq_ignore_ascii_case(d))
}

fn is_os_root_noise_child(name: &str) -> bool {
    const ROOT_NOISE: &[&str] = &[
        "System",
        "Library",
        "usr",
        "bin",
        "sbin",
        "private",
        "var",
        "etc",
        "proc",
        "sys",
        "dev",
        "snap",
        "Windows",
        "ProgramData",
        "$Recycle.Bin",
        "System Volume Information",
    ];
    ROOT_NOISE.iter().any(|&d| name.eq_ignore_ascii_case(d))
}

fn is_user_library_cloud_exception(name: &str) -> bool {
    name.eq_ignore_ascii_case("Mobile Documents") || name.eq_ignore_ascii_case("CloudStorage")
}

fn is_windows_drive_root(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn is_fs_root_str(s: &str) -> bool {
    s == "/" || is_windows_drive_root(s)
}

fn is_user_library_dir_chain(db: &MmapDatabase, node: HotNode, name: &str) -> bool {
    if !name.eq_ignore_ascii_case("Library") || node.parent_id == ROOT_PARENT {
        return false;
    }
    let user_node = db.hot_node(node.parent_id);
    if user_node.parent_id == ROOT_PARENT {
        let user_root = db.name_str(user_node);
        return user_root.starts_with("/Users/") || user_root.starts_with("/home/");
    }
    let users_node = db.hot_node(user_node.parent_id);
    let users_name = db.name_str(users_node);
    users_name.eq_ignore_ascii_case("Users") && (users_node.parent_id == ROOT_PARENT || is_fs_root_str(db.name_str(db.hot_node(users_node.parent_id))))
}

fn is_appdata_noise_dir(db: &MmapDatabase, node: HotNode, name: &str) -> bool {
    if node.parent_id == ROOT_PARENT {
        return false;
    }
    if name.eq_ignore_ascii_case("AppData") {
        return true;
    }
    if name.eq_ignore_ascii_case("Cellar") {
        let parent = db.hot_node(node.parent_id);
        return db.name_str(parent).eq_ignore_ascii_case("homebrew");
    }
    if name.eq_ignore_ascii_case("store") {
        let parent = db.hot_node(node.parent_id);
        return db.name_str(parent).eq_ignore_ascii_case("nix");
    }
    false
}

fn classify_single_node(db: &MmapDatabase, node: HotNode, parent_class: u8) -> u8 {
    let name = db.name_str(node);
    let is_dir = (node.flags & FLAG_IS_DIR) != 0;

    if node.parent_id == ROOT_PARENT {
        if is_fs_root_str(name) {
            return CLASS_NORMAL;
        }
        let trimmed = name.trim_end_matches(['/', '\\']);
        let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
        if is_dir && is_noise_segment_name(base) {
            return CLASS_NOISE;
        }
        return CLASS_NORMAL;
    }

    let parent_node = db.hot_node(node.parent_id);
    let parent_name = db.name_str(parent_node);

    if is_dir
        && is_user_library_cloud_exception(name)
        && is_user_library_dir_chain(db, parent_node, parent_name)
    {
        return CLASS_NORMAL;
    }

    if parent_class == CLASS_NOISE {
        return CLASS_NOISE;
    }

    if (node.flags & FLAG_IS_HIDDEN) != 0 && !is_icloud_stub(name) {
        return CLASS_NOISE;
    }
    if is_hidden_name(name) {
        return CLASS_NOISE;
    }
    if is_dir && is_noise_segment_name(name) {
        return CLASS_NOISE;
    }
    if is_dir && is_bundle_internal_dir(name) && is_bundle_dir_name(parent_name) {
        return CLASS_NOISE;
    }
    if is_dir && is_fs_root_str(parent_name) && is_os_root_noise_child(name) {
        return CLASS_NOISE;
    }
    if is_dir && is_user_library_dir_chain(db, node, name) {
        return CLASS_NOISE;
    }
    if is_dir && is_appdata_noise_dir(db, node, name) {
        return CLASS_NOISE;
    }

    CLASS_NORMAL
}

fn resolve_node_class_vec(db: &MmapDatabase, id: u32, classes: &mut [u8]) -> u8 {
    let idx = id as usize;
    if classes[idx] != CLASS_UNKNOWN {
        return classes[idx];
    }
    let mut stack: Vec<u32> = Vec::with_capacity(16);
    let mut cur = id;
    let mut guard = 0usize;
    while cur != ROOT_PARENT && guard < 512 {
        let c = classes[cur as usize];
        if c != CLASS_UNKNOWN {
            break;
        }
        stack.push(cur);
        cur = db.hot_node(cur).parent_id;
        guard += 1;
    }
    while let Some(nid) = stack.pop() {
        let node = db.hot_node(nid);
        let parent_class = if node.parent_id == ROOT_PARENT {
            CLASS_NORMAL
        } else {
            classes
                .get(node.parent_id as usize)
                .copied()
                .unwrap_or(CLASS_NORMAL)
        };
        classes[nid as usize] = classify_single_node(db, node, parent_class);
    }
    classes[idx]
}

fn resolve_node_class_map(db: &MmapDatabase, id: u32, cache: &mut HashMap<u32, u8>) -> u8 {
    if let Some(&c) = cache.get(&id) {
        return c;
    }
    let mut stack: Vec<u32> = Vec::with_capacity(16);
    let mut cur = id;
    let mut guard = 0usize;
    while cur != ROOT_PARENT && guard < 512 {
        if cache.contains_key(&cur) {
            break;
        }
        stack.push(cur);
        cur = db.hot_node(cur).parent_id;
        guard += 1;
    }
    while let Some(nid) = stack.pop() {
        let node = db.hot_node(nid);
        let parent_class = if node.parent_id == ROOT_PARENT {
            CLASS_NORMAL
        } else {
            cache.get(&node.parent_id).copied().unwrap_or(CLASS_NORMAL)
        };
        let c = classify_single_node(db, node, parent_class);
        cache.insert(nid, c);
    }
    cache.get(&id).copied().unwrap_or(CLASS_NORMAL)
}

pub fn is_noise_path(path: &str, is_dir: bool) -> bool {
    is_noise_path_with_roots(path, is_dir, &[])
}

pub fn is_noise_path_with_roots(path: &str, is_dir: bool, roots: &[String]) -> bool {
    let effective = strip_non_fs_root(path, roots);
    let check_os_root = effective.len() == path.len();
    let trimmed = effective.trim_matches(['/', '\\']);
    if trimmed.is_empty() {
        return false;
    }
    let segs: Vec<&str> = trimmed.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return false;
    }
    let start_idx = if segs[0].len() == 2 && segs[0].as_bytes()[1] == b':' {
        1
    } else {
        0
    };
    let mut in_noise = false;
    let mut in_user_library = false;
    for i in start_idx..segs.len() {
        let seg = segs[i];
        let is_last = i + 1 == segs.len();
        let seg_is_dir = !is_last || is_dir;

        if in_user_library && seg_is_dir && is_user_library_cloud_exception(seg) {
            in_noise = false;
            in_user_library = false;
            continue;
        }
        in_user_library = false;

        if in_noise {
            return true;
        }
        if is_hidden_name(seg) {
            return true;
        }
        if seg_is_dir && is_noise_segment_name(seg) {
            return true;
        }
        if check_os_root && i == start_idx && seg_is_dir && is_os_root_noise_child(seg) {
            return true;
        }
        if seg_is_dir && i > start_idx && is_bundle_internal_dir(seg) && is_bundle_dir_name(segs[i - 1]) {
            return true;
        }
        if seg_is_dir
            && seg.eq_ignore_ascii_case("Library")
            && i >= start_idx + 2
            && segs[i - 2].eq_ignore_ascii_case("Users")
        {
            in_noise = true;
            in_user_library = true;
            continue;
        }
        if seg_is_dir && seg.eq_ignore_ascii_case("AppData") {
            return true;
        }
        if seg_is_dir
            && seg.eq_ignore_ascii_case("Cellar")
            && i > start_idx
            && segs[i - 1].eq_ignore_ascii_case("homebrew")
        {
            return true;
        }
        if seg_is_dir
            && seg.eq_ignore_ascii_case("store")
            && i > start_idx
            && segs[i - 1].eq_ignore_ascii_case("nix")
        {
            return true;
        }
    }
    in_noise
}

fn strip_non_fs_root<'a>(path: &'a str, roots: &[String]) -> &'a str {
    let mut best: Option<&'a str> = None;
    let mut best_root_len = 0usize;
    for root in roots {
        if is_fs_root_str(root) {
            continue;
        }
        let r = root.trim_end_matches(['/', '\\']);
        if r.is_empty() {
            continue;
        }
        if let Some(rest) = path.strip_prefix(r)
            && (rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
            && r.len() > best_root_len
        {
            best_root_len = r.len();
            best = Some(rest);
        }
    }
    best.unwrap_or(path)
}

pub fn node_depth(db: &MmapDatabase, id: u32) -> u8 {
    let mut depth = 0u8;
    let mut cur = id;
    while cur != ROOT_PARENT && depth < 255 {
        cur = db.hot_node(cur).parent_id;
        depth = depth.saturating_add(1);
    }
    depth
}

pub fn path_depth(path: &str) -> u8 {
    let count = path
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .count();
    count.min(255) as u8
}

pub fn split_stem_and_ext(display_name: &str, is_dir: bool) -> (&str, Option<&str>) {
    if is_dir {
        return (display_name, None);
    }
    if let Some((stem, ext)) = display_name.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
    {
        return (stem, Some(ext));
    }
    (display_name, None)
}

fn is_noise_extension(ext: &str) -> bool {
    const NOISE_EXTS: &[&str] = &[
        "tmp", "temp", "lock", "pyc", "pyo", "o", "obj", "d", "a", "so", "dylib", "dll", "plist",
        "nib", "car", "log", "map", "db-wal", "db-shm", "wal", "shm", "cache", "bak", "swp",
        "swo", "ds_store", "localized", "bin", "dat", "idx", "pack", "rev", "rlib", "rmeta",
    ];
    NOISE_EXTS.iter().any(|&e| ext.eq_ignore_ascii_case(e))
}

fn is_content_extension(ext: &str) -> bool {
    const CONTENT_EXTS: &[&str] = &[
        "pdf", "doc", "docx", "hwp", "hwpx", "ppt", "pptx", "xls", "xlsx", "csv", "tsv", "md",
        "markdown", "txt", "rtf", "odt", "ods", "odp", "pages", "numbers", "key", "epub", "org",
        "tex", "rs", "ts", "tsx", "js", "jsx", "py", "go", "java", "kt", "swift", "c", "cc",
        "cpp", "h", "hpp", "rb", "php", "sh", "zsh", "sql", "html", "css", "scss", "yaml", "yml",
        "toml", "png", "jpg", "jpeg", "webp", "gif", "svg", "heic", "mp4", "mov", "mkv", "mp3",
        "wav", "m4a", "flac", "fig", "sketch", "psd", "ai",
    ];
    CONTENT_EXTS.iter().any(|&e| ext.eq_ignore_ascii_case(e))
}

fn is_uuid_like(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &ch) in b.iter().enumerate() {
        if i == 8 || i == 13 || i == 18 || i == 23 {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn has_camel_boundary(s: &str) -> bool {
    let b = s.as_bytes();
    let mut transitions = 0usize;
    for w in b.windows(2) {
        if w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase() {
            transitions += 1;
        }
    }
    (1..=5).contains(&transitions)
}

fn is_ascii_vowel(ch: u8) -> bool {
    matches!(ch.to_ascii_lowercase(), b'a' | b'e' | b'i' | b'o' | b'u' | b'y')
}

fn is_hash_suffix_segment(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    if bytes.len() < 7 || !seg.is_ascii() || !bytes.iter().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    if bytes.len() >= 8 && bytes.iter().all(|b| b.is_ascii_hexdigit()) {
        let has_alpha = bytes.iter().any(|b| b.is_ascii_alphabetic());
        let has_digit = bytes.iter().any(|b| b.is_ascii_digit());
        if has_alpha && has_digit {
            return true;
        }
    }
    let mut digits = 0usize;
    let mut lowers = 0usize;
    let mut uppers = 0usize;
    let mut transitions = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b.is_ascii_digit() {
            digits += 1;
        } else if b.is_ascii_lowercase() {
            lowers += 1;
        } else {
            uppers += 1;
        }
        if i > 0 {
            let pk = if bytes[i - 1].is_ascii_digit() {
                0
            } else if bytes[i - 1].is_ascii_uppercase() {
                1
            } else {
                2
            };
            let ck = if b.is_ascii_digit() {
                0
            } else if b.is_ascii_uppercase() {
                1
            } else {
                2
            };
            if pk != ck {
                transitions += 1;
            }
        }
    }
    if lowers > 0 && uppers > 0 && transitions >= 3 {
        return true;
    }
    if digits >= 2 && (lowers + uppers) >= 3 && transitions >= 3 {
        return true;
    }
    false
}

pub fn has_hashed_chunk_suffix(stem: &str) -> bool {
    if !stem.is_ascii() {
        return false;
    }
    let mut parts = stem.split(['-', '_', '.']);
    if parts.next().is_none() {
        return false;
    }
    parts.any(is_hash_suffix_segment)
}

pub fn is_random_or_hash_stem(stem: &str) -> bool {
    if stem.len() < 14 || !stem.is_ascii() {
        return false;
    }
    if is_uuid_like(stem) {
        return true;
    }
    if stem
        .bytes()
        .any(|b| matches!(b, b' ' | b'-' | b'_' | b'.' | b'/' | b'(' | b')' | b'[' | b']'))
    {
        return false;
    }
    if stem.len() >= 16 && stem.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if !stem.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }

    let mut digits = 0usize;
    let mut lowers = 0usize;
    let mut uppers = 0usize;
    let mut transitions = 0usize;
    let bytes = stem.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b.is_ascii_digit() {
            digits += 1;
        } else if b.is_ascii_lowercase() {
            lowers += 1;
        } else if b.is_ascii_uppercase() {
            uppers += 1;
        }
        if i > 0 {
            let prev = bytes[i - 1];
            let prev_kind = if prev.is_ascii_digit() {
                0
            } else if prev.is_ascii_uppercase() {
                1
            } else {
                2
            };
            let cur_kind = if b.is_ascii_digit() {
                0
            } else if b.is_ascii_uppercase() {
                1
            } else {
                2
            };
            if prev_kind != cur_kind {
                transitions += 1;
            }
        }
    }

    if digits >= 3 && (lowers + uppers) >= 3 && transitions >= 4 {
        return true;
    }
    if digits > 0 && lowers > 0 && uppers > 0 && transitions >= 4 {
        return true;
    }
    if lowers > 0 && uppers > 0 {
        if has_camel_boundary(stem) && digits == 0 {
            return false;
        }
        if transitions >= 6 {
            return true;
        }
    }

    if digits == 0 && (lowers == bytes.len() || uppers == bytes.len()) {
        let mut vowels = 0usize;
        let mut cur_cons = 0usize;
        let mut max_cons = 0usize;
        let mut cons3_runs = 0usize;
        for &b in bytes {
            if is_ascii_vowel(b) {
                vowels += 1;
                if cur_cons >= 3 {
                    cons3_runs += 1;
                }
                cur_cons = 0;
            } else {
                cur_cons += 1;
                if cur_cons > max_cons {
                    max_cons = cur_cons;
                }
            }
        }
        if cur_cons >= 3 {
            cons3_runs += 1;
        }
        if max_cons >= 5 {
            return true;
        }
        if max_cons >= 4 && (vowels * 100 / bytes.len() < 30 || cons3_runs >= 2) {
            return true;
        }
        if cons3_runs >= 3 {
            return true;
        }
        if vowels * 100 / bytes.len() < 18 {
            return true;
        }
    }

    false
}

fn is_separator_char(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '-'
            | '_'
            | '.'
            | '/'
            | '\\'
            | '('
            | ')'
            | '['
            | ']'
            | '{'
            | '}'
            | ':'
            | '@'
            | '\u{3000}'
    )
}

#[inline]
fn char_script(c: char) -> u8 {
    if c.is_ascii_digit() {
        return 2;
    }
    if c.is_ascii_alphabetic() {
        return 1;
    }
    let cp = c as u32;
    if (0xAC00..=0xD7A3).contains(&cp)
        || (0x1100..=0x11FF).contains(&cp)
        || (0x3130..=0x318F).contains(&cp)
    {
        return 3;
    }
    if (0x4E00..=0x9FFF).contains(&cp) || (0x3400..=0x4DBF).contains(&cp) {
        return 4;
    }
    if (0x3040..=0x309F).contains(&cp) {
        return 5;
    }
    if (0x30A0..=0x30FF).contains(&cp) {
        return 6;
    }
    if c.is_alphabetic() {
        return 1;
    }
    0
}

fn has_word_boundary_match(stem_raw: &str, stem_norm: &str, term_norm: &str) -> bool {
    if term_norm.is_empty() {
        return false;
    }
    let mut offset = 0usize;
    while let Some(rel) = stem_norm[offset..].find(term_norm) {
        let pos = offset + rel;
        if pos == 0 {
            return true;
        }
        if let (Some(prev), Some(cur)) = (
            stem_norm[..pos].chars().next_back(),
            stem_norm[pos..].chars().next(),
        ) {
            if is_separator_char(prev) {
                return true;
            }
            let ps = char_script(prev);
            let cs = char_script(cur);
            if ps != 0 && cs != 0 && ps != cs {
                return true;
            }
        }
        if stem_raw.len() == stem_norm.len() && stem_raw.is_char_boundary(pos) {
            let prev_raw = stem_raw[..pos].chars().next_back();
            let cur_raw = stem_raw[pos..].chars().next();
            if let (Some(p), Some(c)) = (prev_raw, cur_raw)
                && p.is_ascii_lowercase()
                && c.is_ascii_uppercase()
            {
                return true;
            }
        }
        let step = stem_norm[pos..].chars().next().map_or(1, char::len_utf8);
        offset = pos + step;
    }
    false
}

fn find_ordered_term_span(stem_norm: &str, terms: &[String]) -> Option<(bool, usize, usize)> {
    let mut cursor_byte = 0usize;
    let mut first_char: Option<usize> = None;
    let mut last_end_char = 0usize;
    let mut prev_end_char: Option<usize> = None;
    let mut adjacent = true;

    for term in terms {
        let rel = stem_norm[cursor_byte..].find(term.as_str())?;
        let start_byte = cursor_byte + rel;
        let end_byte = start_byte + term.len();
        let start_char = stem_norm[..start_byte].chars().count();
        let term_chars = term.chars().count();
        let end_char = start_char + term_chars;
        if first_char.is_none() {
            first_char = Some(start_char);
        }
        if let Some(prev_end) = prev_end_char {
            let gap = start_char.saturating_sub(prev_end);
            if gap > 1 {
                adjacent = false;
            } else if gap == 1 {
                let between = stem_norm[..start_byte].chars().next_back();
                if !between.is_some_and(is_separator_char) {
                    adjacent = false;
                }
            }
        }
        prev_end_char = Some(end_char);
        last_end_char = end_char;
        cursor_byte = end_byte;
    }

    let min_c = first_char?;
    Some((adjacent, min_c, last_end_char.saturating_sub(min_c).max(1)))
}

fn find_unordered_term_span(stem_norm: &str, terms: &[String]) -> Option<usize> {
    let mut min_char = usize::MAX;
    let mut max_end_char = 0usize;
    for term in terms {
        let pos = stem_norm.find(term.as_str())?;
        let start_char = stem_norm[..pos].chars().count();
        let end_char = start_char + term.chars().count();
        if start_char < min_char {
            min_char = start_char;
        }
        if end_char > max_end_char {
            max_end_char = end_char;
        }
    }
    if min_char == usize::MAX {
        None
    } else {
        Some(max_end_char.saturating_sub(min_char).max(1))
    }
}

pub fn score_hot(
    raw_name: &str,
    is_dir: bool,
    normal_zone: bool,
    positive_terms: &[String],
) -> HotRankKey {
    let display_name = logical_name(raw_name);
    let (stem_raw, ext_opt) = split_stem_and_ext(display_name, is_dir);
    let not_noise_ext = match ext_opt {
        Some(ext) => !is_noise_extension(ext),
        None => true,
    };
    let content_kind = if is_dir {
        2
    } else if let Some(ext) = ext_opt {
        if is_noise_extension(ext) {
            0
        } else if is_content_extension(ext) {
            2
        } else {
            1
        }
    } else {
        1
    };

    if positive_terms.is_empty() {
        let tier = if is_random_or_hash_stem(stem_raw) {
            TIER_RANDOM_HASH
        } else {
            TIER_SUBSTRING
        };
        return HotRankKey {
            normal_zone,
            not_noise_ext,
            match_tier: tier,
            multi_term_order: 0,
            proximity_bps: 0,
            coverage_bps: 0,
            content_kind,
        };
    }

    let stem_norm = normalize_key(stem_raw);
    let stem_chars = stem_norm.chars().count().max(1);
    let random_stem = is_random_or_hash_stem(stem_raw);
    let hashed_chunk = !random_stem && has_hashed_chunk_suffix(stem_raw);

    if positive_terms.len() == 1 {
        let term = &positive_terms[0];
        let term_chars = term.chars().count();
        let mut best_tier = if stem_norm == *term {
            TIER_EXACT
        } else if stem_norm.starts_with(term.as_str()) {
            TIER_PREFIX
        } else if has_word_boundary_match(stem_raw, &stem_norm, term) {
            TIER_BOUNDARY
        } else if stem_norm.contains(term.as_str()) {
            TIER_SUBSTRING
        } else {
            let compact_stem = compact_key(&stem_norm);
            let compact_term = compact_key(term);
            if compact_stem == compact_term {
                TIER_EXACT
            } else if compact_stem.starts_with(compact_term.as_str()) {
                TIER_PREFIX
            } else {
                TIER_SUBSTRING
            }
        };

        if (random_stem || hashed_chunk) && best_tier < TIER_EXACT {
            best_tier = TIER_RANDOM_HASH;
        }
        let coverage_bps = ((term_chars.saturating_mul(1000)) / stem_chars).min(1000) as u16;
        return HotRankKey {
            normal_zone,
            not_noise_ext,
            match_tier: best_tier,
            multi_term_order: 0,
            proximity_bps: 0,
            coverage_bps,
            content_kind,
        };
    }

    let stem_compact = compact_key(&stem_norm);
    let mut joined_compact = String::new();
    let mut sum_term_chars = 0usize;
    for term in positive_terms {
        let ct = compact_key(term);
        sum_term_chars = sum_term_chars.saturating_add(ct.chars().count());
        joined_compact.push_str(&ct);
    }

    let (mut match_tier, multi_term_order, proximity_bps) = if !joined_compact.is_empty() && stem_compact == joined_compact {
        (TIER_EXACT, 3, 1000)
    } else if !joined_compact.is_empty() && stem_compact.starts_with(joined_compact.as_str()) {
        (TIER_PREFIX, 3, 1000)
    } else if let Some((adjacent, first_pos, span)) = find_ordered_term_span(&stem_norm, positive_terms) {
        let order = if adjacent { 3 } else { 2 };
        let prox = ((sum_term_chars.saturating_mul(1000)) / span.max(1)).min(1000) as u16;
        let tier = if first_pos == 0 {
            TIER_PREFIX
        } else if positive_terms
            .iter()
            .all(|t| has_word_boundary_match(stem_raw, &stem_norm, t))
        {
            TIER_BOUNDARY
        } else {
            TIER_SUBSTRING
        };
        (tier, order, prox)
    } else if let Some(span) = find_unordered_term_span(&stem_norm, positive_terms) {
        let prox = ((sum_term_chars.saturating_mul(1000)) / span.max(1)).min(1000) as u16;
        let tier = if positive_terms
            .iter()
            .any(|t| stem_norm.starts_with(t.as_str()))
        {
            TIER_PREFIX
        } else if positive_terms
            .iter()
            .all(|t| has_word_boundary_match(stem_raw, &stem_norm, t))
        {
            TIER_BOUNDARY
        } else {
            TIER_SUBSTRING
        };
        (tier, 1, prox)
    } else {
        (TIER_SUBSTRING, 1, 0)
    };

    if (random_stem || hashed_chunk) && match_tier < TIER_EXACT {
        match_tier = TIER_RANDOM_HASH;
    }

    let coverage_bps = ((sum_term_chars.saturating_mul(1000)) / stem_chars).min(1000) as u16;

    HotRankKey {
        normal_zone,
        not_noise_ext,
        match_tier,
        multi_term_order,
        proximity_bps,
        coverage_bps,
        content_kind,
    }
}

pub fn upgrade_full_rank(hot: HotRankKey, is_dir: bool, size: u64, depth: u8, mtime_secs: i64) -> FullRankKey {
    FullRankKey {
        hot,
        non_empty: is_dir || size > 0,
        inv_depth: 255u8.saturating_sub(depth),
        mtime_secs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_stem_detector_catches_noise_without_false_positives() {
        assert!(is_random_or_hash_stem("sdfegdsappefasdx"));
        assert!(is_random_or_hash_stem("a9f3e2c1b4d8f0123456"));
        assert!(is_random_or_hash_stem("550e8400-e29b-41d4-a716-446655440000"));
        assert!(is_random_or_hash_stem("x8K2mP9qR4vL7nW3"));

        assert!(!is_random_or_hash_stem("apple"));
        assert!(!is_random_or_hash_stem("application"));
        assert!(!is_random_or_hash_stem("internationalization"));
        assert!(!is_random_or_hash_stem("ApplicationSupport"));
        assert!(!is_random_or_hash_stem("quarterly_report_2026"));
        assert!(!is_random_or_hash_stem("보안보고서_최종본"));
        assert!(!is_random_or_hash_stem("configuration"));
        assert!(!is_random_or_hash_stem("authentication"));

        assert!(has_hashed_chunk_suffix("apple-DhyLCuTB-DaRaj7ls"));
        assert!(has_hashed_chunk_suffix("apple-DhyLCuTB-B8sZK-eB"));
        assert!(has_hashed_chunk_suffix("applescript-COlZkQYs"));
        assert!(has_hashed_chunk_suffix("bundle-a9f3e2c1"));
        assert!(!has_hashed_chunk_suffix("quarterly-report-2026"));
        assert!(!has_hashed_chunk_suffix("apple-notes"));
        assert!(!has_hashed_chunk_suffix("my-Application"));
    }

    #[test]
    fn noise_path_classifier_treats_external_ssd_and_icloud_as_normal() {
        assert!(!is_noise_path("/Volumes/SSD2/archive/apple.pdf", false));
        assert!(!is_noise_path("/Users/alice/Desktop/apple.pdf", false));
        assert!(!is_noise_path("/Users/alice/Library/Mobile Documents/com~apple~CloudDocs/apple.pdf", false));
        assert!(!is_noise_path("/Users/alice/Library/CloudStorage/GoogleDrive/apple.pdf", false));
        assert!(!is_noise_path("/Applications/Apple.app", true));
        assert!(!is_noise_path("/Users/alice/Documents/.Quarterly Plan.pdf.icloud", false));

        assert!(is_noise_path("/System/Library/LaunchDaemons/apple.plist", false));
        assert!(is_noise_path("/Users/alice/Library/Caches/com.foo/apple.json", false));
        assert!(is_noise_path("/Applications/Apple.app/Contents/Resources/apple.nib", false));
        assert!(is_noise_path("/Users/alice/project/node_modules/pkg/apple.js", false));
        assert!(is_noise_path("/Users/alice/project/.git/objects/apple", false));
        assert!(is_noise_path("/Users/alice/.hidden/apple.txt", false));
    }

    #[test]
    fn hot_rank_orders_exact_prefix_boundary_substring_random() {
        let terms = vec!["app".to_string()];
        let exact = score_hot("app.pdf", false, true, &terms);
        let prefix = score_hot("apple.pdf", false, true, &terms);
        let boundary = score_hot("my_app_notes.md", false, true, &terms);
        let camel = score_hot("MyAppNotes.md", false, true, &terms);
        let sub = score_hot("wrapper.rs", false, true, &terms);
        let random = score_hot("sdfegdsappefasdx.json", false, true, &terms);
        let sys_exact = score_hot("app.pdf", false, false, &terms);

        assert!(exact > prefix);
        assert!(prefix > boundary);
        assert!(camel > sub);
        assert!(boundary > sub);
        assert!(sub > random);
        assert!(random > sys_exact);
    }

    #[test]
    fn node_class_table_lazy_cache_and_path_classifier_agree() {
        use crate::format::{write_database, InputEntry};
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("parity.lfdb");
        let entries = vec![
            InputEntry { parent_id: ROOT_PARENT, name: "/".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 0, name: "Users".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 1, name: "alice".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 2, name: "Library".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 3, name: "Caches".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 4, name: "apple.json".to_string(), is_dir: false, is_hidden: false, size: 10, mtime_secs: 1 },
            InputEntry { parent_id: 3, name: "Mobile Documents".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 6, name: "apple.pdf".to_string(), is_dir: false, is_hidden: false, size: 10, mtime_secs: 1 },
            InputEntry { parent_id: 0, name: "Applications".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 8, name: "Apple.app".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 9, name: "Contents".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 10, name: "apple.nib".to_string(), is_dir: false, is_hidden: false, size: 10, mtime_secs: 1 },
            InputEntry { parent_id: 0, name: "Volumes".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 12, name: "SSD2".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 13, name: "apple.md".to_string(), is_dir: false, is_hidden: false, size: 10, mtime_secs: 1 },
        ];
        write_database(&db_path, &["/".to_string()], &entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let table = NodeClassTable::build(&db);
        let mut lazy = LazyNoiseCache::default();
        for id in 0..db.node_count() {
            let node = db.hot_node(id);
            let is_dir = (node.flags & FLAG_IS_DIR) != 0;
            let full = db.full_path(id);
            let from_table = table.is_normal(id);
            let from_lazy = lazy.is_normal(&db, id);
            let from_path = !is_noise_path(&full, is_dir);
            assert_eq!(from_table, from_lazy, "table vs lazy mismatch for {full}");
            assert_eq!(from_table, from_path, "table vs path mismatch for {full}");
        }
        assert!(!table.is_normal(5));
        assert!(table.is_normal(7));
        assert!(table.is_normal(9));
        assert!(!table.is_normal(11));
        assert!(table.is_normal(14));
    }
}
