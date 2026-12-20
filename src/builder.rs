use crate::delta::DeltaLayer;
use crate::format::{
    DatabaseHeader, FormatError, COLD_META_SIZE, FLAG_IS_DIR, FLAG_IS_HIDDEN, GRAM_DIR_ENTRY_SIZE,
    HEADER_SIZE, HOT_NODE_SIZE, MAGIC,
};
use crate::grams::{extract_grams_into, logical_name, normalize_key};
use crate::qos::{is_pid_alive, mark_file_nocache, release_allocator_memory};
use roaring::RoaringBitmap;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const STAGING_DIR_PREFIX: &str = ".lightfind-build-";

pub fn cleanup_orphan_staging_dirs(db_path: &Path) {
    let parent = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let current_pid = std::process::id();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix(STAGING_DIR_PREFIX) else {
            continue;
        };
        let Some(pid_part) = rest.split('-').next() else {
            continue;
        };
        let Ok(pid) = pid_part.parse::<u32>() else {
            continue;
        };
        if pid != current_pid && !is_pid_alive(pid) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

const IO_BUF_CAPACITY: usize = 256 * 1024;
const MERGE_READ_BUF_CAPACITY: usize = 64 * 1024;
const MAX_MERGE_FANIN: usize = 64;
const MIN_POSTINGS_CAP: usize = 16;

static BUILD_NONCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
struct Posting {
    gram: u64,
    doc_id: u32,
}

struct StagingDirGuard {
    path: PathBuf,
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct RunReader {
    reader: BufReader<File>,
    current_gram: Option<(u64, u32)>,
}

impl RunReader {
    fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        mark_file_nocache(&file);
        let mut me = Self {
            reader: BufReader::with_capacity(MERGE_READ_BUF_CAPACITY, file),
            current_gram: None,
        };
        me.read_next_header()?;
        Ok(me)
    }

    fn read_next_header(&mut self) -> io::Result<()> {
        let mut buf = [0u8; 12];
        match self.reader.read_exact(&mut buf) {
            Ok(()) => {
                let gram = u64::from_le_bytes(buf[0..8].try_into().unwrap());
                let count = u32::from_le_bytes(buf[8..12].try_into().unwrap());
                self.current_gram = Some((gram, count));
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                self.current_gram = None;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn consume_into_bitmap(&mut self, bitmap: &mut RoaringBitmap) -> io::Result<()> {
        let Some((_, count)) = self.current_gram else {
            return Ok(());
        };
        let mut buf = [0u8; 4];
        for _ in 0..count {
            self.reader.read_exact(&mut buf)?;
            bitmap.insert(u32::from_le_bytes(buf));
        }
        self.read_next_header()
    }

    fn consume_into_vec(&mut self, out: &mut Vec<u32>) -> io::Result<()> {
        let Some((_, count)) = self.current_gram else {
            return Ok(());
        };
        out.reserve(count as usize);
        let mut buf = [0u8; 4];
        for _ in 0..count {
            self.reader.read_exact(&mut buf)?;
            out.push(u32::from_le_bytes(buf));
        }
        self.read_next_header()
    }
}

pub struct StreamingDatabaseBuilder {
    staging: StagingDirGuard,
    nodes_path: PathBuf,
    meta_path: PathBuf,
    names_path: PathBuf,
    nodes_w: BufWriter<File>,
    meta_w: BufWriter<File>,
    names_w: BufWriter<File>,
    node_count: u32,
    file_count: u32,
    folder_count: u32,
    name_off: u32,
    names_len: u64,
    postings: Vec<Posting>,
    max_postings: usize,
    gram_scratch: Vec<u64>,
    run_paths: Vec<PathBuf>,
    next_run_id: u32,
}

fn pad8(offset: u64) -> u64 {
    (offset + 7) & !7
}

fn open_staging_writer(path: &Path) -> io::Result<BufWriter<File>> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    mark_file_nocache(&file);
    Ok(BufWriter::with_capacity(IO_BUF_CAPACITY, file))
}

fn write_pad<W: Write>(w: &mut W, written: &mut u64, target: u64) -> io::Result<()> {
    if target > *written {
        let diff = (target - *written) as usize;
        let zeros = [0u8; 8];
        w.write_all(&zeros[..diff])?;
        *written = target;
    }
    Ok(())
}

fn stream_copy_file<W: Write>(src: &Path, dst: &mut W, written: &mut u64) -> io::Result<()> {
    let file = File::open(src)?;
    mark_file_nocache(&file);
    let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, file);
    let copied = io::copy(&mut reader, dst)?;
    *written += copied;
    Ok(())
}

fn postings_cap_for_budget(memory_budget_bytes: usize) -> usize {
    let gram_budget = (memory_budget_bytes / 2).clamp(4 * 1024 * 1024, 512 * 1024 * 1024);
    (gram_budget / std::mem::size_of::<Posting>()).max(MIN_POSTINGS_CAP)
}

impl StreamingDatabaseBuilder {
    pub fn new(db_path: &Path, memory_budget_bytes: usize) -> Result<Self, FormatError> {
        Self::with_max_postings(db_path, postings_cap_for_budget(memory_budget_bytes))
    }

    pub fn with_max_postings(db_path: &Path, max_postings: usize) -> Result<Self, FormatError> {
        let parent = db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        cleanup_orphan_staging_dirs(db_path);
        let nonce = BUILD_NONCE.fetch_add(1, Ordering::Relaxed);
        let staging_path = parent.join(format!(
            "{STAGING_DIR_PREFIX}{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&staging_path)?;
        let staging = StagingDirGuard { path: staging_path };

        let nodes_path = staging.path.join("nodes.bin");
        let meta_path = staging.path.join("meta.bin");
        let names_path = staging.path.join("names.bin");
        let nodes_w = open_staging_writer(&nodes_path)?;
        let meta_w = open_staging_writer(&meta_path)?;
        let names_w = open_staging_writer(&names_path)?;

        let cap = max_postings.max(MIN_POSTINGS_CAP);
        Ok(Self {
            staging,
            nodes_path,
            meta_path,
            names_path,
            nodes_w,
            meta_w,
            names_w,
            node_count: 0,
            file_count: 0,
            folder_count: 0,
            name_off: 0,
            names_len: 0,
            postings: Vec::with_capacity(cap.min(65_536)),
            max_postings: cap,
            gram_scratch: Vec::with_capacity(64),
            run_paths: Vec::new(),
            next_run_id: 0,
        })
    }

    pub fn node_count(&self) -> u32 {
        self.node_count
    }

    pub fn file_count(&self) -> u32 {
        self.file_count
    }

    pub fn folder_count(&self) -> u32 {
        self.folder_count
    }

    pub fn spill_count(&self) -> usize {
        self.run_paths.len()
    }

    pub fn push_entry(
        &mut self,
        parent_id: u32,
        name: &str,
        is_dir: bool,
        is_hidden: bool,
        size: u64,
        mtime_secs: i64,
    ) -> Result<u32, FormatError> {
        let id = self.node_count;
        self.node_count += 1;
        if is_dir {
            self.folder_count += 1;
        } else {
            self.file_count += 1;
        }

        let name_bytes = name.as_bytes();
        let name_len = name_bytes.len().min(u16::MAX as usize);
        let mut flags = 0u16;
        if is_dir {
            flags |= FLAG_IS_DIR;
        }
        if is_hidden {
            flags |= FLAG_IS_HIDDEN;
        }

        self.nodes_w.write_all(&parent_id.to_le_bytes())?;
        self.nodes_w.write_all(&self.name_off.to_le_bytes())?;
        self.nodes_w.write_all(&(name_len as u16).to_le_bytes())?;
        self.nodes_w.write_all(&flags.to_le_bytes())?;
        self.name_off = self.name_off.wrapping_add(name_len as u32);

        self.meta_w.write_all(&size.to_le_bytes())?;
        self.meta_w.write_all(&mtime_secs.to_le_bytes())?;

        self.names_w.write_all(&name_bytes[..name_len])?;
        self.names_len += name_len as u64;

        let norm = normalize_key(logical_name(name));
        extract_grams_into(&norm, &mut self.gram_scratch);
        for &gram in &self.gram_scratch {
            self.postings.push(Posting { gram, doc_id: id });
        }
        if self.postings.len() >= self.max_postings {
            self.spill_run()?;
        }

        Ok(id)
    }

    fn spill_run(&mut self) -> Result<(), FormatError> {
        if self.postings.is_empty() {
            return Ok(());
        }
        self.postings.sort_unstable();
        let run_path = self.staging.path.join(format!("run_{:05}.bin", self.next_run_id));
        self.next_run_id += 1;
        let mut w = open_staging_writer(&run_path)?;
        let mut i = 0usize;
        let len = self.postings.len();
        let mut group_ids: Vec<u32> = Vec::with_capacity(64);
        while i < len {
            let gram = self.postings[i].gram;
            group_ids.clear();
            let mut prev = u32::MAX;
            while i < len && self.postings[i].gram == gram {
                let doc_id = self.postings[i].doc_id;
                if doc_id != prev || group_ids.is_empty() {
                    group_ids.push(doc_id);
                    prev = doc_id;
                }
                i += 1;
            }
            w.write_all(&gram.to_le_bytes())?;
            w.write_all(&(group_ids.len() as u32).to_le_bytes())?;
            for &doc_id in &group_ids {
                w.write_all(&doc_id.to_le_bytes())?;
            }
        }
        w.flush()?;
        drop(w);
        self.run_paths.push(run_path);
        self.postings.clear();
        Ok(())
    }

    fn compact_runs_if_needed(&mut self) -> Result<(), FormatError> {
        while self.run_paths.len() > MAX_MERGE_FANIN {
            let mut next_generation = Vec::new();
            let mut idx = 0usize;
            while idx < self.run_paths.len() {
                let end = (idx + MAX_MERGE_FANIN).min(self.run_paths.len());
                let chunk = &self.run_paths[idx..end];
                if chunk.len() == 1 {
                    next_generation.push(chunk[0].clone());
                } else {
                    let out_path = self
                        .staging
                        .path
                        .join(format!("merge_{:05}.bin", self.next_run_id));
                    self.next_run_id += 1;
                    merge_runs_to_run(chunk, &out_path)?;
                    for consumed in chunk {
                        let _ = fs::remove_file(consumed);
                    }
                    next_generation.push(out_path);
                }
                idx = end;
            }
            self.run_paths = next_generation;
        }
        Ok(())
    }

    pub fn finish(
        mut self,
        final_path: &Path,
        roots: &[String],
    ) -> Result<DatabaseHeader, FormatError> {
        if !self.run_paths.is_empty() {
            self.spill_run()?;
            self.postings = Vec::new();
            release_allocator_memory();
            self.compact_runs_if_needed()?;
        }

        self.nodes_w.flush()?;
        self.meta_w.flush()?;
        self.names_w.flush()?;
        drop(self.nodes_w);
        drop(self.meta_w);
        drop(self.names_w);

        let gram_dir_path = self.staging.path.join("gram_dir.bin");
        let postings_path = self.staging.path.join("postings.bin");

        let (grams_count, posting_cursor) = if self.run_paths.is_empty() {
            let mut postings = std::mem::take(&mut self.postings);
            let res = write_in_memory_grams(&mut postings, &gram_dir_path, &postings_path)?;
            drop(postings);
            release_allocator_memory();
            res
        } else {
            let res = merge_runs_to_postings(&self.run_paths, &gram_dir_path, &postings_path)?;
            for run in &self.run_paths {
                let _ = fs::remove_file(run);
            }
            self.run_paths.clear();
            release_allocator_memory();
            res
        };

        let nodes_offset = HEADER_SIZE as u64;
        let meta_offset = pad8(nodes_offset + (self.node_count as u64) * (HOT_NODE_SIZE as u64));
        let names_offset = pad8(meta_offset + (self.node_count as u64) * (COLD_META_SIZE as u64));
        let grams_dir_offset = pad8(names_offset + self.names_len);
        let postings_offset =
            pad8(grams_dir_offset + (grams_count as u64) * (GRAM_DIR_ENTRY_SIZE as u64));
        let roots_offset = pad8(postings_offset + posting_cursor);

        let header = DatabaseHeader {
            node_count: self.node_count,
            file_count: self.file_count,
            folder_count: self.folder_count,
            nodes_offset,
            meta_offset,
            names_offset,
            names_len: self.names_len,
            grams_dir_offset,
            grams_count,
            postings_offset,
            roots_offset,
        };

        let mut hdr = [0u8; HEADER_SIZE];
        hdr[0..8].copy_from_slice(MAGIC);
        hdr[8..12].copy_from_slice(&header.node_count.to_le_bytes());
        hdr[12..16].copy_from_slice(&header.file_count.to_le_bytes());
        hdr[16..20].copy_from_slice(&header.folder_count.to_le_bytes());
        hdr[20..24].copy_from_slice(&header.grams_count.to_le_bytes());
        hdr[24..32].copy_from_slice(&header.nodes_offset.to_le_bytes());
        hdr[32..40].copy_from_slice(&header.meta_offset.to_le_bytes());
        hdr[40..48].copy_from_slice(&header.names_offset.to_le_bytes());
        hdr[48..56].copy_from_slice(&header.names_len.to_le_bytes());
        hdr[56..64].copy_from_slice(&header.grams_dir_offset.to_le_bytes());
        hdr[64..72].copy_from_slice(&header.postings_offset.to_le_bytes());
        hdr[72..80].copy_from_slice(&header.roots_offset.to_le_bytes());

        let tmp_path = final_path.with_extension("lfdb.tmp");
        {
            let mut out = open_staging_writer(&tmp_path)?;
            out.write_all(&hdr)?;
            let mut written = HEADER_SIZE as u64;

            stream_copy_file(&self.nodes_path, &mut out, &mut written)?;
            write_pad(&mut out, &mut written, meta_offset)?;

            stream_copy_file(&self.meta_path, &mut out, &mut written)?;
            write_pad(&mut out, &mut written, names_offset)?;

            stream_copy_file(&self.names_path, &mut out, &mut written)?;
            write_pad(&mut out, &mut written, grams_dir_offset)?;

            stream_copy_file(&gram_dir_path, &mut out, &mut written)?;
            write_pad(&mut out, &mut written, postings_offset)?;

            stream_copy_file(&postings_path, &mut out, &mut written)?;
            write_pad(&mut out, &mut written, roots_offset)?;

            out.write_all(&(roots.len() as u32).to_le_bytes())?;
            for root in roots {
                let b = root.as_bytes();
                out.write_all(&(b.len() as u32).to_le_bytes())?;
                out.write_all(b)?;
            }
            out.flush()?;
        }

        fs::rename(&tmp_path, final_path)?;
        DeltaLayer::remove_for_path(final_path);
        drop(self.staging);
        Ok(header)
    }
}

fn write_in_memory_grams(
    postings: &mut [Posting],
    gram_dir_path: &Path,
    postings_path: &Path,
) -> Result<(u32, u64), FormatError> {
    postings.sort_unstable();
    let mut dir_w = open_staging_writer(gram_dir_path)?;
    let mut post_w = open_staging_writer(postings_path)?;
    let mut grams_count = 0u32;
    let mut posting_cursor = 0u64;

    let mut i = 0usize;
    let len = postings.len();
    let mut bitmap = RoaringBitmap::new();
    while i < len {
        let gram = postings[i].gram;
        bitmap.clear();
        while i < len && postings[i].gram == gram {
            bitmap.insert(postings[i].doc_id);
            i += 1;
        }
        let serialized_len = bitmap.serialized_size() as u32;
        let count = bitmap.len() as u32;
        dir_w.write_all(&gram.to_le_bytes())?;
        dir_w.write_all(&posting_cursor.to_le_bytes())?;
        dir_w.write_all(&serialized_len.to_le_bytes())?;
        dir_w.write_all(&count.to_le_bytes())?;
        bitmap.serialize_into(&mut post_w)?;
        posting_cursor += serialized_len as u64;
        grams_count += 1;
    }

    dir_w.flush()?;
    post_w.flush()?;
    Ok((grams_count, posting_cursor))
}

fn merge_runs_to_run(run_paths: &[PathBuf], out_path: &Path) -> Result<(), FormatError> {
    let mut readers = Vec::with_capacity(run_paths.len());
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::new();
    for (idx, path) in run_paths.iter().enumerate() {
        let reader = RunReader::open(path)?;
        if let Some((gram, _)) = reader.current_gram {
            heap.push(Reverse((gram, idx)));
        }
        readers.push(reader);
    }

    let mut out = open_staging_writer(out_path)?;
    let mut ids: Vec<u32> = Vec::new();
    while let Some(Reverse((gram, first_idx))) = heap.pop() {
        ids.clear();
        readers[first_idx].consume_into_vec(&mut ids)?;
        if let Some((next_gram, _)) = readers[first_idx].current_gram {
            heap.push(Reverse((next_gram, first_idx)));
        }
        while let Some(&Reverse((peek_gram, _))) = heap.peek() {
            if peek_gram != gram {
                break;
            }
            let Reverse((_, idx)) = heap.pop().unwrap();
            readers[idx].consume_into_vec(&mut ids)?;
            if let Some((next_gram, _)) = readers[idx].current_gram {
                heap.push(Reverse((next_gram, idx)));
            }
        }
        ids.sort_unstable();
        ids.dedup();
        out.write_all(&gram.to_le_bytes())?;
        out.write_all(&(ids.len() as u32).to_le_bytes())?;
        for &doc_id in &ids {
            out.write_all(&doc_id.to_le_bytes())?;
        }
    }
    out.flush()?;
    Ok(())
}

fn merge_runs_to_postings(
    run_paths: &[PathBuf],
    gram_dir_path: &Path,
    postings_path: &Path,
) -> Result<(u32, u64), FormatError> {
    let mut readers = Vec::with_capacity(run_paths.len());
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::new();
    for (idx, path) in run_paths.iter().enumerate() {
        let reader = RunReader::open(path)?;
        if let Some((gram, _)) = reader.current_gram {
            heap.push(Reverse((gram, idx)));
        }
        readers.push(reader);
    }

    let mut dir_w = open_staging_writer(gram_dir_path)?;
    let mut post_w = open_staging_writer(postings_path)?;
    let mut grams_count = 0u32;
    let mut posting_cursor = 0u64;
    let mut bitmap = RoaringBitmap::new();

    while let Some(Reverse((gram, first_idx))) = heap.pop() {
        bitmap.clear();
        readers[first_idx].consume_into_bitmap(&mut bitmap)?;
        if let Some((next_gram, _)) = readers[first_idx].current_gram {
            heap.push(Reverse((next_gram, first_idx)));
        }
        while let Some(&Reverse((peek_gram, _))) = heap.peek() {
            if peek_gram != gram {
                break;
            }
            let Reverse((_, idx)) = heap.pop().unwrap();
            readers[idx].consume_into_bitmap(&mut bitmap)?;
            if let Some((next_gram, _)) = readers[idx].current_gram {
                heap.push(Reverse((next_gram, idx)));
            }
        }
        let serialized_len = bitmap.serialized_size() as u32;
        let count = bitmap.len() as u32;
        dir_w.write_all(&gram.to_le_bytes())?;
        dir_w.write_all(&posting_cursor.to_le_bytes())?;
        dir_w.write_all(&serialized_len.to_le_bytes())?;
        dir_w.write_all(&count.to_le_bytes())?;
        bitmap.serialize_into(&mut post_w)?;
        posting_cursor += serialized_len as u64;
        grams_count += 1;
    }

    dir_w.flush()?;
    post_w.flush()?;
    Ok((grams_count, posting_cursor))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{write_database, InputEntry, MmapDatabase, ROOT_PARENT};
    use crate::query::{search_database, SearchRequest};
    use tempfile::tempdir;

    #[test]
    fn external_merge_sort_matches_in_memory_database_byte_for_byte() {
        let dir = tempdir().unwrap();
        let ref_db = dir.path().join("ref.lfdb");
        let ext_db = dir.path().join("ext.lfdb");
        let multi_db = dir.path().join("multi.lfdb");

        let mut entries = vec![InputEntry {
            parent_id: ROOT_PARENT,
            name: "/workspace".to_string(),
            is_dir: true,
            is_hidden: false,
            size: 0,
            mtime_secs: 100,
        }];
        for i in 0..400u32 {
            entries.push(InputEntry {
                parent_id: 0,
                name: if i % 3 == 0 {
                    format!("보안계획서_{i:04}.pdf")
                } else {
                    format!("quarterly-report-{i:04}.docx")
                },
                is_dir: false,
                is_hidden: i % 11 == 0,
                size: (i as u64) * 128,
                mtime_secs: 1_700_000_000 + i as i64,
            });
        }

        let roots = vec!["/workspace".to_string()];
        write_database(&ref_db, &roots, &entries).unwrap();

        let mut ext_builder = StreamingDatabaseBuilder::with_max_postings(&ext_db, 512).unwrap();
        for e in &entries {
            ext_builder
                .push_entry(e.parent_id, &e.name, e.is_dir, e.is_hidden, e.size, e.mtime_secs)
                .unwrap();
        }
        assert!(ext_builder.spill_count() >= 5, "expected multiple spill runs");
        ext_builder.finish(&ext_db, &roots).unwrap();

        let mut multi_builder = StreamingDatabaseBuilder::with_max_postings(&multi_db, 64).unwrap();
        for e in &entries {
            multi_builder
                .push_entry(e.parent_id, &e.name, e.is_dir, e.is_hidden, e.size, e.mtime_secs)
                .unwrap();
        }
        assert!(
            multi_builder.spill_count() > MAX_MERGE_FANIN,
            "expected multi-level compaction (>64 runs), got {}",
            multi_builder.spill_count()
        );
        multi_builder.finish(&multi_db, &roots).unwrap();

        let ref_bytes = fs::read(&ref_db).unwrap();
        let ext_bytes = fs::read(&ext_db).unwrap();
        let multi_bytes = fs::read(&multi_db).unwrap();
        assert_eq!(ref_bytes, ext_bytes);
        assert_eq!(ref_bytes, multi_bytes);

        let opened = MmapDatabase::open(&multi_db).unwrap();
        let hits = search_database(
            &opened,
            &SearchRequest {
                query: "ㅂㅇㄱㅎ 0099".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(hits.hits.len(), 1);
        assert_eq!(hits.hits[0].name, "보안계획서_0099.pdf");

        let leftover: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(STAGING_DIR_PREFIX))
            .collect();
        assert!(leftover.is_empty(), "staging directories should be cleaned up");
    }

    #[test]
    fn cleanup_orphan_staging_dirs_removes_dead_pid_and_keeps_live_pid() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("idx.lfdb");
        let dead_dir = dir.path().join(format!("{STAGING_DIR_PREFIX}99999999-0"));
        let live_dir = dir
            .path()
            .join(format!("{STAGING_DIR_PREFIX}{}-0", std::process::id()));
        fs::create_dir_all(&dead_dir).unwrap();
        fs::create_dir_all(&live_dir).unwrap();
        fs::write(dead_dir.join("run.bin"), "x").unwrap();
        fs::write(live_dir.join("run.bin"), "x").unwrap();

        cleanup_orphan_staging_dirs(&db);

        assert!(!dead_dir.exists());
        assert!(live_dir.exists());
    }
}
