use crate::format::MmapDatabase;
use crate::query::{
    matches_raw_entry, rank_search_hits_with_roots, search_database_with_classes, SearchHit,
    SearchRequest, SearchResponse,
};
use crate::rank::NodeClassTable;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const DEFAULT_MAX_DELTA_ENTRIES: usize = 100_000;
pub const DELTA_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct PersistedDelta {
    version: u32,
    base_fingerprint: String,
    upserts: Vec<SearchHit>,
    tombstones: Vec<String>,
}

pub fn delta_path_for(db_path: &Path) -> PathBuf {
    db_path.with_extension("lfdelta")
}

pub fn delta_tmp_path_for(db_path: &Path) -> PathBuf {
    db_path.with_extension("lfdelta.tmp")
}

pub fn base_fingerprint(db: &MmapDatabase) -> String {
    let h = db.header();
    let (file_len, mtime_nanos) = fs::metadata(db.path())
        .ok()
        .map(|m| {
            let ns = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (m.len(), ns)
        })
        .unwrap_or((0, 0));
    format!(
        "v1:{}:{}:{}:{}:{}:{}:{}:{}:{}",
        h.node_count,
        h.file_count,
        h.folder_count,
        h.names_len,
        h.grams_count,
        h.postings_offset,
        h.roots_offset,
        file_len,
        mtime_nanos
    )
}

#[derive(Debug, Clone)]
struct SeqHit {
    seq: u64,
    hit: SearchHit,
}

#[derive(Debug)]
pub struct DeltaLayer {
    upserts: HashMap<String, SeqHit>,
    tombstones: HashMap<String, u64>,
    next_seq: u64,
    max_entries: usize,
}

impl Default for DeltaLayer {
    fn default() -> Self {
        Self::with_max_entries(DEFAULT_MAX_DELTA_ENTRIES)
    }
}

impl DeltaLayer {
    pub fn with_max_entries(max_entries: usize) -> Self {
        Self {
            upserts: HashMap::new(),
            tombstones: HashMap::new(),
            next_seq: 0,
            max_entries: max_entries.max(1),
        }
    }

    pub fn current_seq(&self) -> u64 {
        self.next_seq
    }

    pub fn upsert(&mut self, hit: SearchHit) {
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        self.tombstones.remove(&hit.path);
        self.upserts.insert(hit.path.clone(), SeqHit { seq, hit });
        self.enforce_cap();
    }

    pub fn remove(&mut self, path: &str) {
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        self.upserts.remove(path);
        self.tombstones.insert(path.to_string(), seq);
        self.enforce_cap();
    }

    pub fn len(&self) -> usize {
        self.upserts.len() + self.tombstones.len()
    }

    pub fn is_empty(&self) -> bool {
        self.upserts.is_empty() && self.tombstones.is_empty()
    }

    pub fn prune_up_to(&mut self, seq: u64) {
        self.upserts.retain(|_, entry| entry.seq > seq);
        self.tombstones.retain(|_, &mut s| s > seq);
        self.upserts.shrink_to_fit();
        self.tombstones.shrink_to_fit();
    }

    pub fn clear(&mut self) {
        self.upserts.clear();
        self.tombstones.clear();
        self.upserts.shrink_to_fit();
        self.tombstones.shrink_to_fit();
    }

    pub fn load_for_database(db: &MmapDatabase, max_entries: usize) -> Self {
        let mut layer = Self::with_max_entries(max_entries);
        let path = delta_path_for(db.path());
        let Ok(bytes) = fs::read(&path) else {
            return layer;
        };
        let Ok(persisted) = serde_json::from_slice::<PersistedDelta>(&bytes) else {
            return layer;
        };
        if persisted.version != DELTA_FORMAT_VERSION
            || persisted.base_fingerprint != base_fingerprint(db)
        {
            return layer;
        }
        for path in persisted.tombstones {
            layer.remove(&path);
        }
        for hit in persisted.upserts {
            layer.upsert(hit);
        }
        layer
    }

    pub fn save_for_database(&self, db: &MmapDatabase) -> io::Result<()> {
        let path = delta_path_for(db.path());
        if self.is_empty() {
            Self::remove_for_path(db.path());
            return Ok(());
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let persisted = PersistedDelta {
            version: DELTA_FORMAT_VERSION,
            base_fingerprint: base_fingerprint(db),
            upserts: self.upserts.values().map(|e| e.hit.clone()).collect(),
            tombstones: self.tombstones.keys().cloned().collect(),
        };
        let tmp = delta_tmp_path_for(db.path());
        {
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)?;
            let mut w = BufWriter::new(file);
            serde_json::to_writer(&mut w, &persisted)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            w.flush()?;
        }
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn remove_for_path(db_path: &Path) {
        let _ = fs::remove_file(delta_path_for(db_path));
        let _ = fs::remove_file(delta_tmp_path_for(db_path));
    }

    pub(crate) fn is_tombstoned(&self, path: &str) -> bool {
        self.tombstones.contains_key(path)
    }

    pub(crate) fn is_upserted(&self, path: &str) -> bool {
        self.upserts.contains_key(path)
    }

    pub(crate) fn upserted_hits(&self) -> impl Iterator<Item = &SearchHit> {
        self.upserts.values().map(|entry| &entry.hit)
    }

    fn enforce_cap(&mut self) {
        let total = self.len();
        if total <= self.max_entries {
            return;
        }
        let target = if self.max_entries >= 64 {
            self.max_entries - (self.max_entries / 8)
        } else {
            self.max_entries
        };
        let to_remove = total.saturating_sub(target);
        if to_remove == 0 {
            return;
        }
        let mut seqs: Vec<u64> = Vec::with_capacity(total);
        seqs.extend(self.upserts.values().map(|e| e.seq));
        seqs.extend(self.tombstones.values().copied());
        let nth = (to_remove - 1).min(seqs.len().saturating_sub(1));
        let (_, cutoff, _) = seqs.select_nth_unstable(nth);
        let cutoff_seq = *cutoff;
        self.prune_up_to(cutoff_seq);
    }

    pub fn search_merged(&self, db: &MmapDatabase, req: &SearchRequest) -> SearchResponse {
        self.search_merged_with_classes(db, req, None)
    }

    pub fn search_merged_with_classes(
        &self,
        db: &MmapDatabase,
        req: &SearchRequest,
        classes: Option<&NodeClassTable>,
    ) -> SearchResponse {
        let base = search_database_with_classes(db, req, classes);
        if self.is_empty() {
            return base;
        }
        let limit = if req.limit == 0 { usize::MAX } else { req.limit };
        let mut seen: HashSet<String> = HashSet::new();
        let mut merged: Vec<SearchHit> = Vec::new();
        let mut added_new = 0usize;
        let mut removed_from_base = 0usize;

        for entry in self.upserts.values() {
            let hit = &entry.hit;
            let is_dir = hit.kind == "folder";
            if matches_raw_entry(req, &hit.path, &hit.name, is_dir, hit.size)
                && seen.insert(hit.path.clone())
            {
                merged.push(hit.clone());
                added_new += 1;
            }
        }
        for hit in base.hits {
            if self.tombstones.contains_key(&hit.path) {
                removed_from_base += 1;
                continue;
            }
            if seen.insert(hit.path.clone()) {
                merged.push(hit);
            } else {
                added_new = added_new.saturating_sub(1);
            }
        }
        rank_search_hits_with_roots(&mut merged, req, db.roots());
        let total = base
            .total
            .saturating_sub(removed_from_base)
            .saturating_add(added_new)
            .max(merged.len());
        if merged.len() > limit {
            merged.truncate(limit);
        }
        SearchResponse {
            hits: merged,
            total,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{write_database, InputEntry, ROOT_PARENT};
    use tempfile::tempdir;

    #[test]
    fn delta_overrides_deleted_and_adds_created_files() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("delta.ffdb");
        let entries = vec![
            InputEntry {
                parent_id: ROOT_PARENT,
                name: "/root".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 0,
                name: "old-note.txt".to_string(),
                is_dir: false,
                is_hidden: false,
                size: 10,
                mtime_secs: 2,
            },
        ];
        write_database(&db_path, &["/root".to_string()], &entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let mut delta = DeltaLayer::default();
        delta.remove("/root/old-note.txt");
        delta.upsert(SearchHit {
            path: "/root/new-note.txt".to_string(),
            name: "new-note.txt".to_string(),
            kind: "file".to_string(),
            size: 42,
            mtime: 99,
        });

        let res = delta.search_merged(
            &db,
            &SearchRequest {
                query: "note".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].name, "new-note.txt");
    }

    #[test]
    fn delta_ranks_live_prefix_hit_above_existing_random_and_noise_hits() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("delta-rank.lfdb");
        let entries = vec![
            InputEntry { parent_id: ROOT_PARENT, name: "/work".to_string(), is_dir: true, is_hidden: false, size: 0, mtime_secs: 1 },
            InputEntry { parent_id: 0, name: "sdfegdsappefasdx.json".to_string(), is_dir: false, is_hidden: false, size: 500, mtime_secs: 100 },
        ];
        write_database(&db_path, &["/work".to_string()], &entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let mut delta = DeltaLayer::default();
        delta.upsert(SearchHit {
            path: "/work/apple.md".to_string(),
            name: "apple.md".to_string(),
            kind: "file".to_string(),
            size: 128,
            mtime: 200,
        });

        let res = delta.search_merged(
            &db,
            &SearchRequest {
                query: "app".to_string(),
                limit: 5,
                ..Default::default()
            },
        );
        assert_eq!(res.hits.len(), 2);
        assert_eq!(res.hits[0].name, "apple.md");
        assert_eq!(res.hits[1].name, "sdfegdsappefasdx.json");
    }

    #[test]
    fn delta_prunes_only_entries_up_to_compaction_seq() {
        let mut delta = DeltaLayer::default();
        delta.upsert(SearchHit {
            path: "/work/old.txt".to_string(),
            name: "old.txt".to_string(),
            kind: "file".to_string(),
            size: 1,
            mtime: 1,
        });
        delta.remove("/work/deleted-old.txt");
        let seq_at_start = delta.current_seq();

        delta.upsert(SearchHit {
            path: "/work/new.txt".to_string(),
            name: "new.txt".to_string(),
            kind: "file".to_string(),
            size: 2,
            mtime: 2,
        });
        delta.remove("/work/deleted-new.txt");

        delta.prune_up_to(seq_at_start);
        assert_eq!(delta.len(), 2);

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("prune.lfdb");
        let entries = vec![
            InputEntry {
                parent_id: ROOT_PARENT,
                name: "/work".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 0,
                name: "deleted-new.txt".to_string(),
                is_dir: false,
                is_hidden: false,
                size: 1,
                mtime_secs: 1,
            },
        ];
        write_database(&db_path, &["/work".to_string()], &entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let res_new = delta.search_merged(
            &db,
            &SearchRequest {
                query: "new".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(res_new.hits.len(), 1);
        assert_eq!(res_new.hits[0].name, "new.txt");

        let res_old = delta.search_merged(
            &db,
            &SearchRequest {
                query: "old".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(res_old.hits.len(), 0);
    }

    #[test]
    fn delta_caps_entries_at_max_limit_evicting_oldest() {
        let mut delta = DeltaLayer::with_max_entries(5);
        for i in 0..12 {
            delta.upsert(SearchHit {
                path: format!("/work/file-{i}.txt"),
                name: format!("file-{i}.txt"),
                kind: "file".to_string(),
                size: i as u64,
                mtime: i as i64,
            });
        }
        assert!(delta.len() <= 5, "len={}", delta.len());

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("cap.lfdb");
        let entries = vec![InputEntry {
            parent_id: ROOT_PARENT,
            name: "/work".to_string(),
            is_dir: true,
            is_hidden: false,
            size: 0,
            mtime_secs: 1,
        }];
        write_database(&db_path, &["/work".to_string()], &entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let latest = delta.search_merged(
            &db,
            &SearchRequest {
                query: "file-11".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(latest.hits.len(), 1);
        let oldest = delta.search_merged(
            &db,
            &SearchRequest {
                query: "file-0".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(oldest.hits.len(), 0);
    }

    #[test]
    fn delta_persists_to_disk_and_reloads_for_matching_base_db() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("persist.lfdb");
        let entries = vec![
            InputEntry {
                parent_id: ROOT_PARENT,
                name: "/work".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 0,
                name: "old-doc.txt".to_string(),
                is_dir: false,
                is_hidden: false,
                size: 10,
                mtime_secs: 2,
            },
        ];
        write_database(&db_path, &["/work".to_string()], &entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();

        let mut delta = DeltaLayer::default();
        delta.upsert(SearchHit {
            path: "/work/new-doc.pdf".to_string(),
            name: "new-doc.pdf".to_string(),
            kind: "file".to_string(),
            size: 120,
            mtime: 300,
        });
        delta.remove("/work/old-doc.txt");
        delta.save_for_database(&db).unwrap();
        assert!(delta_path_for(&db_path).exists());

        let reloaded = DeltaLayer::load_for_database(&db, DEFAULT_MAX_DELTA_ENTRIES);
        assert_eq!(reloaded.len(), 2);
        let res = reloaded.search_merged(
            &db,
            &SearchRequest {
                query: "doc".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].name, "new-doc.pdf");
    }

    #[test]
    fn delta_ignores_stale_persisted_file_after_base_db_rewrite_and_removes_when_empty() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("stale.lfdb");
        let entries_v1 = vec![
            InputEntry {
                parent_id: ROOT_PARENT,
                name: "/work".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 0,
                name: "a.txt".to_string(),
                is_dir: false,
                is_hidden: false,
                size: 1,
                mtime_secs: 1,
            },
        ];
        write_database(&db_path, &["/work".to_string()], &entries_v1).unwrap();
        let db1 = MmapDatabase::open(&db_path).unwrap();

        let mut delta = DeltaLayer::default();
        delta.upsert(SearchHit {
            path: "/work/ephemeral.txt".to_string(),
            name: "ephemeral.txt".to_string(),
            kind: "file".to_string(),
            size: 5,
            mtime: 2,
        });
        delta.save_for_database(&db1).unwrap();
        assert!(delta_path_for(&db_path).exists());

        delta.clear();
        delta.save_for_database(&db1).unwrap();
        assert!(!delta_path_for(&db_path).exists());

        delta.upsert(SearchHit {
            path: "/work/stale-entry.txt".to_string(),
            name: "stale-entry.txt".to_string(),
            kind: "file".to_string(),
            size: 5,
            mtime: 2,
        });
        delta.save_for_database(&db1).unwrap();
        drop(db1);

        let entries_v2 = vec![
            InputEntry {
                parent_id: ROOT_PARENT,
                name: "/work".to_string(),
                is_dir: true,
                is_hidden: false,
                size: 0,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 0,
                name: "a.txt".to_string(),
                is_dir: false,
                is_hidden: false,
                size: 1,
                mtime_secs: 1,
            },
            InputEntry {
                parent_id: 0,
                name: "b.txt".to_string(),
                is_dir: false,
                is_hidden: false,
                size: 2,
                mtime_secs: 3,
            },
        ];
        let delta_bytes = std::fs::read(delta_path_for(&db_path)).unwrap();
        write_database(&db_path, &["/work".to_string()], &entries_v2).unwrap();
        std::fs::write(delta_path_for(&db_path), delta_bytes).unwrap();
        let db2 = MmapDatabase::open(&db_path).unwrap();
        let reloaded = DeltaLayer::load_for_database(&db2, DEFAULT_MAX_DELTA_ENTRIES);
        assert!(reloaded.is_empty());
    }
}
