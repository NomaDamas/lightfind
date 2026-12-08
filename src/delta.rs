use crate::format::MmapDatabase;
use crate::query::{matches_raw_entry, search_database, SearchHit, SearchRequest, SearchResponse};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Default)]
pub struct DeltaLayer {
    upserts: HashMap<String, SearchHit>,
    tombstones: HashSet<String>,
}

impl DeltaLayer {
    pub fn upsert(&mut self, hit: SearchHit) {
        self.tombstones.remove(&hit.path);
        self.upserts.insert(hit.path.clone(), hit);
    }

    pub fn remove(&mut self, path: &str) {
        self.upserts.remove(path);
        self.tombstones.insert(path.to_string());
    }

    pub fn len(&self) -> usize {
        self.upserts.len() + self.tombstones.len()
    }

    pub fn is_empty(&self) -> bool {
        self.upserts.is_empty() && self.tombstones.is_empty()
    }

    pub fn clear(&mut self) {
        self.upserts.clear();
        self.tombstones.clear();
    }

    pub fn search_merged(&self, db: &MmapDatabase, req: &SearchRequest) -> SearchResponse {
        let base = search_database(db, req);
        if self.is_empty() {
            return base;
        }
        let limit = if req.limit == 0 { usize::MAX } else { req.limit };
        let mut seen: HashSet<String> = HashSet::new();
        let mut merged: Vec<SearchHit> = Vec::new();

        for hit in self.upserts.values() {
            let is_dir = hit.kind == "folder";
            if matches_raw_entry(req, &hit.path, &hit.name, is_dir, hit.size)
                && seen.insert(hit.path.clone())
            {
                merged.push(hit.clone());
            }
        }
        for hit in base.hits {
            if self.tombstones.contains(&hit.path) {
                continue;
            }
            if seen.insert(hit.path.clone()) {
                merged.push(hit);
            }
        }
        let total = merged.len();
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
}
