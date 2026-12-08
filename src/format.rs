use crate::grams::{extract_grams_into, logical_name, normalize_key};
use memmap2::Mmap;
use roaring::RoaringBitmap;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const MAGIC: &[u8; 8] = b"LFDB0001";
pub const ROOT_PARENT: u32 = u32::MAX;
pub const FLAG_IS_DIR: u16 = 1 << 0;
pub const FLAG_IS_HIDDEN: u16 = 1 << 1;

const HEADER_SIZE: usize = 80;
const HOT_NODE_SIZE: usize = 12;
const COLD_META_SIZE: usize = 16;
const GRAM_DIR_ENTRY_SIZE: usize = 24;

#[derive(Debug, Error)]
pub enum FormatError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid database magic or truncated file")]
    InvalidFormat,
    #[error("corrupt posting list")]
    CorruptPostings,
}

#[derive(Debug, Clone)]
pub struct InputEntry {
    pub parent_id: u32,
    pub name: String,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub size: u64,
    pub mtime_secs: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct HotNode {
    pub parent_id: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub flags: u16,
}

#[derive(Debug, Clone, Copy)]
pub struct ColdMeta {
    pub size: u64,
    pub mtime_secs: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct GramDirEntry {
    pub gram: u64,
    pub offset: u64,
    pub len: u32,
    pub count: u32,
}

#[derive(Debug, Clone)]
pub struct DatabaseHeader {
    pub node_count: u32,
    pub file_count: u32,
    pub folder_count: u32,
    pub nodes_offset: u64,
    pub meta_offset: u64,
    pub names_offset: u64,
    pub names_len: u64,
    pub grams_dir_offset: u64,
    pub grams_count: u32,
    pub postings_offset: u64,
    pub roots_offset: u64,
}

pub struct MmapDatabase {
    mmap: Mmap,
    header: DatabaseHeader,
    roots: Vec<String>,
    path: PathBuf,
}

fn pad8(offset: u64) -> u64 {
    (offset + 7) & !7
}

fn read_u16(bytes: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([bytes[off], bytes[off + 1]])
}

fn read_u32(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

fn read_u64(bytes: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
        bytes[off + 4],
        bytes[off + 5],
        bytes[off + 6],
        bytes[off + 7],
    ])
}

fn read_i64(bytes: &[u8], off: usize) -> i64 {
    i64::from_le_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
        bytes[off + 4],
        bytes[off + 5],
        bytes[off + 6],
        bytes[off + 7],
    ])
}

pub fn write_database(
    path: &Path,
    roots: &[String],
    entries: &[InputEntry],
) -> Result<DatabaseHeader, FormatError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let node_count = entries.len() as u32;
    let mut file_count = 0u32;
    let mut folder_count = 0u32;

    let mut names_buf: Vec<u8> = Vec::with_capacity(entries.len() * 24);
    let mut hot_nodes: Vec<HotNode> = Vec::with_capacity(entries.len());
    let mut cold_meta: Vec<ColdMeta> = Vec::with_capacity(entries.len());
    let mut gram_map: HashMap<u64, RoaringBitmap> = HashMap::new();
    let mut gram_scratch: Vec<u64> = Vec::with_capacity(64);

    for (idx, entry) in entries.iter().enumerate() {
        let id = idx as u32;
        if entry.is_dir {
            folder_count += 1;
        } else {
            file_count += 1;
        }
        let name_bytes = entry.name.as_bytes();
        let name_off = names_buf.len() as u32;
        let name_len = name_bytes.len().min(u16::MAX as usize) as u16;
        names_buf.extend_from_slice(&name_bytes[..name_len as usize]);

        let mut flags = 0u16;
        if entry.is_dir {
            flags |= FLAG_IS_DIR;
        }
        if entry.is_hidden {
            flags |= FLAG_IS_HIDDEN;
        }
        hot_nodes.push(HotNode {
            parent_id: entry.parent_id,
            name_off,
            name_len,
            flags,
        });
        cold_meta.push(ColdMeta {
            size: entry.size,
            mtime_secs: entry.mtime_secs,
        });

        let norm = normalize_key(logical_name(&entry.name));
        extract_grams_into(&norm, &mut gram_scratch);
        for &g in &gram_scratch {
            gram_map.entry(g).or_default().insert(id);
        }
    }

    let mut sorted_grams: Vec<(u64, RoaringBitmap)> = gram_map.into_iter().collect();
    sorted_grams.sort_unstable_by_key(|(g, _)| *g);

    let mut postings_buf: Vec<u8> = Vec::new();
    let mut gram_dir: Vec<GramDirEntry> = Vec::with_capacity(sorted_grams.len());
    for (gram, bitmap) in sorted_grams {
        let off = postings_buf.len() as u64;
        let count = bitmap.len() as u32;
        bitmap.serialize_into(&mut postings_buf)?;
        let len = (postings_buf.len() as u64 - off) as u32;
        gram_dir.push(GramDirEntry {
            gram,
            offset: off,
            len,
            count,
        });
    }

    let mut roots_buf: Vec<u8> = Vec::new();
    roots_buf.extend_from_slice(&(roots.len() as u32).to_le_bytes());
    for root in roots {
        let b = root.as_bytes();
        roots_buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
        roots_buf.extend_from_slice(b);
    }

    let nodes_offset = HEADER_SIZE as u64;
    let meta_offset = pad8(nodes_offset + (hot_nodes.len() * HOT_NODE_SIZE) as u64);
    let names_offset = pad8(meta_offset + (cold_meta.len() * COLD_META_SIZE) as u64);
    let names_len = names_buf.len() as u64;
    let grams_dir_offset = pad8(names_offset + names_len);
    let grams_count = gram_dir.len() as u32;
    let postings_offset = pad8(grams_dir_offset + (gram_dir.len() * GRAM_DIR_ENTRY_SIZE) as u64);
    let roots_offset = pad8(postings_offset + postings_buf.len() as u64);

    let header = DatabaseHeader {
        node_count,
        file_count,
        folder_count,
        nodes_offset,
        meta_offset,
        names_offset,
        names_len,
        grams_dir_offset,
        grams_count,
        postings_offset,
        roots_offset,
    };

    let tmp_path = path.with_extension("lfdb.tmp");
    {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        let mut w = BufWriter::with_capacity(1 << 20, file);

        let mut hdr = [0u8; HEADER_SIZE];
        hdr[0..8].copy_from_slice(MAGIC);
        hdr[8..12].copy_from_slice(&node_count.to_le_bytes());
        hdr[12..16].copy_from_slice(&file_count.to_le_bytes());
        hdr[16..20].copy_from_slice(&folder_count.to_le_bytes());
        hdr[20..24].copy_from_slice(&grams_count.to_le_bytes());
        hdr[24..32].copy_from_slice(&nodes_offset.to_le_bytes());
        hdr[32..40].copy_from_slice(&meta_offset.to_le_bytes());
        hdr[40..48].copy_from_slice(&names_offset.to_le_bytes());
        hdr[48..56].copy_from_slice(&names_len.to_le_bytes());
        hdr[56..64].copy_from_slice(&grams_dir_offset.to_le_bytes());
        hdr[64..72].copy_from_slice(&postings_offset.to_le_bytes());
        hdr[72..80].copy_from_slice(&roots_offset.to_le_bytes());
        w.write_all(&hdr)?;

        let mut written = HEADER_SIZE as u64;
        for n in &hot_nodes {
            w.write_all(&n.parent_id.to_le_bytes())?;
            w.write_all(&n.name_off.to_le_bytes())?;
            w.write_all(&n.name_len.to_le_bytes())?;
            w.write_all(&n.flags.to_le_bytes())?;
            written += HOT_NODE_SIZE as u64;
        }
        write_pad(&mut w, &mut written, meta_offset)?;

        for m in &cold_meta {
            w.write_all(&m.size.to_le_bytes())?;
            w.write_all(&m.mtime_secs.to_le_bytes())?;
            written += COLD_META_SIZE as u64;
        }
        write_pad(&mut w, &mut written, names_offset)?;

        w.write_all(&names_buf)?;
        written += names_buf.len() as u64;
        write_pad(&mut w, &mut written, grams_dir_offset)?;

        for g in &gram_dir {
            w.write_all(&g.gram.to_le_bytes())?;
            w.write_all(&g.offset.to_le_bytes())?;
            w.write_all(&g.len.to_le_bytes())?;
            w.write_all(&g.count.to_le_bytes())?;
            written += GRAM_DIR_ENTRY_SIZE as u64;
        }
        write_pad(&mut w, &mut written, postings_offset)?;

        w.write_all(&postings_buf)?;
        written += postings_buf.len() as u64;
        write_pad(&mut w, &mut written, roots_offset)?;

        w.write_all(&roots_buf)?;
        w.flush()?;
    }
    std::fs::rename(&tmp_path, path)?;
    Ok(header)
}

fn write_pad<W: Write>(w: &mut W, written: &mut u64, target: u64) -> std::io::Result<()> {
    if target > *written {
        let diff = (target - *written) as usize;
        let zeros = [0u8; 8];
        w.write_all(&zeros[..diff])?;
        *written = target;
    }
    Ok(())
}

impl MmapDatabase {
    pub fn open(path: &Path) -> Result<Self, FormatError> {
        let file = File::open(path)?;
        // SAFETY: The database file is replaced atomically via rename, never mutated in place.
        let mmap = unsafe { Mmap::map(&file)? };
        if mmap.len() < HEADER_SIZE || &mmap[0..8] != MAGIC {
            return Err(FormatError::InvalidFormat);
        }
        let header = DatabaseHeader {
            node_count: read_u32(&mmap, 8),
            file_count: read_u32(&mmap, 12),
            folder_count: read_u32(&mmap, 16),
            grams_count: read_u32(&mmap, 20),
            nodes_offset: read_u64(&mmap, 24),
            meta_offset: read_u64(&mmap, 32),
            names_offset: read_u64(&mmap, 40),
            names_len: read_u64(&mmap, 48),
            grams_dir_offset: read_u64(&mmap, 56),
            postings_offset: read_u64(&mmap, 64),
            roots_offset: read_u64(&mmap, 72),
        };

        let mut roots = Vec::new();
        let mut cursor = header.roots_offset as usize;
        if cursor + 4 > mmap.len() {
            return Err(FormatError::InvalidFormat);
        }
        let root_count = read_u32(&mmap, cursor) as usize;
        cursor += 4;
        for _ in 0..root_count {
            if cursor + 4 > mmap.len() {
                return Err(FormatError::InvalidFormat);
            }
            let len = read_u32(&mmap, cursor) as usize;
            cursor += 4;
            if cursor + len > mmap.len() {
                return Err(FormatError::InvalidFormat);
            }
            let s = std::str::from_utf8(&mmap[cursor..cursor + len])
                .map_err(|_| FormatError::InvalidFormat)?;
            roots.push(s.to_string());
            cursor += len;
        }

        Ok(Self {
            mmap,
            header,
            roots,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn header(&self) -> &DatabaseHeader {
        &self.header
    }

    pub fn roots(&self) -> &[String] {
        &self.roots
    }

    #[inline]
    pub fn node_count(&self) -> u32 {
        self.header.node_count
    }

    #[inline]
    pub fn hot_node(&self, id: u32) -> HotNode {
        let off = self.header.nodes_offset as usize + (id as usize) * HOT_NODE_SIZE;
        HotNode {
            parent_id: read_u32(&self.mmap, off),
            name_off: read_u32(&self.mmap, off + 4),
            name_len: read_u16(&self.mmap, off + 8),
            flags: read_u16(&self.mmap, off + 10),
        }
    }

    #[inline]
    pub fn cold_meta(&self, id: u32) -> ColdMeta {
        let off = self.header.meta_offset as usize + (id as usize) * COLD_META_SIZE;
        ColdMeta {
            size: read_u64(&self.mmap, off),
            mtime_secs: read_i64(&self.mmap, off + 8),
        }
    }

    #[inline]
    pub fn name_str(&self, node: HotNode) -> &str {
        let start = self.header.names_offset as usize + node.name_off as usize;
        let end = start + node.name_len as usize;
        std::str::from_utf8(&self.mmap[start..end]).unwrap_or("")
    }

    pub fn full_path(&self, id: u32) -> String {
        let mut chain: Vec<&str> = Vec::with_capacity(16);
        let mut cur = id;
        let mut guard = 0usize;
        while cur != ROOT_PARENT && guard < 512 {
            let node = self.hot_node(cur);
            chain.push(self.name_str(node));
            cur = node.parent_id;
            guard += 1;
        }
        chain.reverse();
        if chain.is_empty() {
            return String::new();
        }
        let sep = if chain[0].contains('\\') { '\\' } else { '/' };
        let mut out = String::with_capacity(chain.iter().map(|s| s.len() + 1).sum());
        for (i, seg) in chain.iter().enumerate() {
            if i == 0 {
                out.push_str(seg);
            } else {
                if !out.ends_with('/') && !out.ends_with('\\') {
                    out.push(sep);
                }
                out.push_str(seg);
            }
        }
        out
    }

    pub fn lookup_gram(&self, gram: u64) -> Option<GramDirEntry> {
        let count = self.header.grams_count as usize;
        if count == 0 {
            return None;
        }
        let base = self.header.grams_dir_offset as usize;
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = base + mid * GRAM_DIR_ENTRY_SIZE;
            let mid_gram = read_u64(&self.mmap, off);
            if mid_gram < gram {
                lo = mid + 1;
            } else if mid_gram > gram {
                hi = mid;
            } else {
                return Some(GramDirEntry {
                    gram: mid_gram,
                    offset: read_u64(&self.mmap, off + 8),
                    len: read_u32(&self.mmap, off + 16),
                    count: read_u32(&self.mmap, off + 20),
                });
            }
        }
        None
    }

    pub fn load_posting(&self, entry: GramDirEntry) -> Result<RoaringBitmap, FormatError> {
        let start = self.header.postings_offset as usize + entry.offset as usize;
        let end = start + entry.len as usize;
        if end > self.mmap.len() {
            return Err(FormatError::CorruptPostings);
        }
        RoaringBitmap::deserialize_from(&self.mmap[start..end])
            .map_err(|_| FormatError::CorruptPostings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn roundtrips_mmap_database_and_gram_lookups() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.ffdb");
        let entries = vec![
            InputEntry {
                parent_id: ROOT_PARENT,
                name: "/tmp/work".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 100,
            },
            InputEntry {
                parent_id: 0,
                name: "report-2026.pdf".to_string(),
                is_dir: false,
                is_hidden: false,
                size: 4096,
                mtime_secs: 200,
            },
            InputEntry {
                parent_id: 0,
                name: "보안문서.hwp".to_string(),
                is_dir: false,
                is_hidden: false,
                size: 8192,
                mtime_secs: 300,
            },
        ];

        let hdr = write_database(&db_path, &["/tmp/work".to_string()], &entries).unwrap();
        assert_eq!(hdr.node_count, 3);
        assert_eq!(hdr.file_count, 2);
        assert_eq!(hdr.folder_count, 1);

        let db = MmapDatabase::open(&db_path).unwrap();
        assert_eq!(db.roots(), &["/tmp/work"]);
        assert_eq!(db.full_path(1), "/tmp/work/report-2026.pdf");
        assert_eq!(db.full_path(2), "/tmp/work/보안문서.hwp");
        assert_eq!(db.cold_meta(1).size, 4096);
        assert_eq!(db.cold_meta(2).mtime_secs, 300);

        let grams = crate::grams::extract_query_grams("보안");
        let dir_entry = db.lookup_gram(grams[0]).unwrap();
        let bitmap = db.load_posting(dir_entry).unwrap();
        assert!(bitmap.contains(2));
        assert!(!bitmap.contains(1));
    }
}
