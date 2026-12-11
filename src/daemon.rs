use crate::delta::DeltaLayer;
use crate::exclude::ExcludeRules;
use crate::format::{write_database, MmapDatabase};
use crate::query::{SearchHit, SearchRequest, SearchResponse};
use crate::rank::NodeClassTable;
use crate::scanner::{clean_path_string, scan_roots};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
use std::net::{TcpListener, TcpStream};

const COMPACT_THRESHOLD: usize = 10_000;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum DaemonRequest {
    Search(SearchRequest),
    Stats,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StatsResponse {
    pub db: String,
    pub live: bool,
    pub files: u32,
    pub folders: u32,
    pub delta: usize,
    pub includes: Vec<String>,
}

struct DaemonState {
    db: MmapDatabase,
    classes: NodeClassTable,
    delta: DeltaLayer,
}

pub fn default_socket_path(db_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.sock", db_path.display()))
}

#[cfg(unix)]
fn connect_daemon(socket_path: &Path, timeout: Duration) -> std::io::Result<UnixStream> {
    let stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(timeout))?;
    Ok(stream)
}

#[cfg(windows)]
fn connect_daemon(socket_path: &Path, timeout: Duration) -> std::io::Result<TcpStream> {
    let addr = fs::read_to_string(socket_path)?;
    let stream = TcpStream::connect(addr.trim())?;
    stream.set_read_timeout(Some(timeout))?;
    Ok(stream)
}

pub fn query_daemon_search(socket_path: &Path, req: &SearchRequest) -> std::io::Result<SearchResponse> {
    let mut stream = connect_daemon(socket_path, Duration::from_secs(30))?;
    let payload = serde_json::to_string(&DaemonRequest::Search(req.clone()))?;
    writeln!(stream, "{payload}")?;
    stream.flush()?;

    let reader = BufReader::new(stream);
    let mut hits = Vec::new();
    let mut total = 0usize;
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let val: serde_json::Value = serde_json::from_str(&line)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if val.get("done").and_then(|v| v.as_bool()) == Some(true) {
            total = val.get("total").and_then(|v| v.as_u64()).unwrap_or(hits.len() as u64) as usize;
            break;
        }
        let hit: SearchHit = serde_json::from_value(val)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        hits.push(hit);
    }
    Ok(SearchResponse { hits, total })
}

pub fn query_daemon_stats(socket_path: &Path) -> std::io::Result<StatsResponse> {
    let mut stream = connect_daemon(socket_path, Duration::from_secs(5))?;
    let payload = serde_json::to_string(&DaemonRequest::Stats)?;
    writeln!(stream, "{payload}")?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    serde_json::from_str(&line).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn handle_fs_event(state: &Arc<RwLock<DaemonState>>, event: Event, excludes: &ExcludeRules, db_path: &Path) {
    let mut needs_compact = false;
    {
        let mut guard = state.write().unwrap();
        for path in &event.paths {
            let full = clean_path_string(path);
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if excludes.is_excluded(&full, &name) {
                continue;
            }
            match fs::symlink_metadata(path) {
                Ok(meta) => {
                    let is_dir = !meta.file_type().is_symlink() && meta.is_dir();
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    guard.delta.upsert(SearchHit {
                        path: full,
                        name,
                        kind: if is_dir {
                            "folder".to_string()
                        } else {
                            "file".to_string()
                        },
                        size: if is_dir { 0 } else { meta.len() },
                        mtime,
                    });
                }
                Err(_) => {
                    guard.delta.remove(&full);
                }
            }
        }
        if guard.delta.len() >= COMPACT_THRESHOLD {
            needs_compact = true;
        }
    }

    if needs_compact {
        let roots: Vec<PathBuf> = {
            let guard = state.read().unwrap();
            guard.db.roots().iter().map(PathBuf::from).collect()
        };
        let scanned = scan_roots(&roots, excludes);
        if write_database(db_path, &scanned.roots, &scanned.entries).is_ok()
            && let Ok(new_db) = MmapDatabase::open(db_path)
        {
            let new_classes = NodeClassTable::build(&new_db);
            let mut guard = state.write().unwrap();
            guard.db = new_db;
            guard.classes = new_classes;
            guard.delta.clear();
        }
    }
}

fn handle_connection<S: Read + Write>(mut stream: S, state: Arc<RwLock<DaemonState>>) {
    let mut line = String::new();
    {
        let mut reader = BufReader::new(&mut stream);
        if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
            return;
        }
    }
    let Ok(req) = serde_json::from_str::<DaemonRequest>(&line) else {
        return;
    };
    match req {
        DaemonRequest::Search(search_req) => {
            let res = {
                let guard = state.read().unwrap();
                guard
                    .delta
                    .search_merged_with_classes(&guard.db, &search_req, Some(&guard.classes))
            };
            for hit in &res.hits {
                if let Ok(j) = serde_json::to_string(hit) {
                    let _ = writeln!(stream, "{j}");
                }
            }
            let _ = writeln!(stream, "{{\"done\":true,\"total\":{}}}", res.total);
            let _ = stream.flush();
        }
        DaemonRequest::Stats => {
            let resp = {
                let guard = state.read().unwrap();
                let h = guard.db.header();
                StatsResponse {
                    db: guard.db.path().display().to_string(),
                    live: true,
                    files: h.file_count,
                    folders: h.folder_count,
                    delta: guard.delta.len(),
                    includes: guard.db.roots().to_vec(),
                }
            };
            if let Ok(j) = serde_json::to_string(&resp) {
                let _ = writeln!(stream, "{j}");
                let _ = stream.flush();
            }
        }
    }
}

pub fn run_watch_daemon(
    db_path: PathBuf,
    socket_path: PathBuf,
    excludes: ExcludeRules,
    quiet: bool,
) -> std::io::Result<()> {
    let db = MmapDatabase::open(&db_path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let classes = NodeClassTable::build(&db);
    let roots: Vec<PathBuf> = db.roots().iter().map(PathBuf::from).collect();
    let state = Arc::new(RwLock::new(DaemonState {
        db,
        classes,
        delta: DeltaLayer::default(),
    }));

    if socket_path.exists() {
        let _ = fs::remove_file(&socket_path);
    }
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let watch_state = Arc::clone(&state);
    let watch_db_path = db_path.clone();
    let watch_excludes = excludes.clone();
    let mut watcher: RecommendedWatcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(event) = res {
            handle_fs_event(&watch_state, event, &watch_excludes, &watch_db_path);
        }
    })
    .map_err(|e| std::io::Error::other(e.to_string()))?;

    for root in &roots {
        let _ = watcher.watch(root, RecursiveMode::Recursive);
    }

    #[cfg(unix)]
    {
        let listener = UnixListener::bind(&socket_path)?;
        if !quiet {
            eprintln!(
                "lightfind watch serving {} on {}",
                db_path.display(),
                socket_path.display()
            );
        }
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let state = Arc::clone(&state);
            std::thread::spawn(move || handle_connection(stream, state));
        }
    }

    #[cfg(windows)]
    {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        fs::write(&socket_path, addr.to_string())?;
        if !quiet {
            eprintln!(
                "lightfind watch serving {} on {} ({})",
                db_path.display(),
                socket_path.display(),
                addr
            );
        }
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let state = Arc::clone(&state);
            std::thread::spawn(move || handle_connection(stream, state));
        }
    }

    drop(watcher);
    Ok(())
}
