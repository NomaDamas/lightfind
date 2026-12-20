use crate::builder::{cleanup_orphan_staging_dirs, STAGING_DIR_PREFIX};
use crate::delta::{delta_path_for, delta_tmp_path_for, DeltaLayer, DEFAULT_MAX_DELTA_ENTRIES};
use crate::exclude::ExcludeRules;
use crate::format::MmapDatabase;
use crate::idf::{idf_search_with_delta, IdfSearchHit, IdfSearchRequest, IdfSearchResponse};
use crate::qos::{is_pid_alive, release_allocator_memory};
use crate::query::{SearchHit, SearchRequest, SearchResponse};
use crate::rank::NodeClassTable;
use crate::scanner::clean_path_string;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(unix)]
use std::sync::atomic::AtomicI32;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
use std::net::{SocketAddr, TcpListener, TcpStream};

pub const DEFAULT_COMPACT_THRESHOLD: usize = 10_000;
pub const DEFAULT_COMPACT_COOLDOWN_SECS: u64 = 1_800;
pub const DEFAULT_LIVENESS_POLL_MS: u64 = 5_000;
pub const DEFAULT_DELTA_FLUSH_MS: u64 = 1_000;
pub const EAGER_CLASS_TABLE_MAX_NODES: u32 = 250_000;
const COMPACT_REFRESH_CONCURRENCY: &str = "0";
const COMPACT_SETTLE_WAIT: Duration = Duration::from_millis(250);
const MIN_FAILURE_BACKOFF: Duration = Duration::from_secs(5);
const MAX_FAILURE_BACKOFF: Duration = Duration::from_secs(3_600);

pub fn effective_compact_threshold(
    configured: usize,
    base_nodes: u32,
    max_delta_entries: usize,
) -> usize {
    if configured == 0 {
        return 0;
    }
    if configured != DEFAULT_COMPACT_THRESHOLD {
        return configured;
    }
    let proportional = (base_nodes as usize) / 20;
    let cap = max_delta_entries.saturating_mul(4) / 5;
    let scaled = configured.max(proportional);
    if cap > 0 {
        scaled.min(cap).max(configured.min(max_delta_entries))
    } else {
        scaled
    }
}

#[derive(Debug, Clone)]
pub struct WatchOptions {
    pub db_path: PathBuf,
    pub socket_path: PathBuf,
    pub excludes: ExcludeRules,
    pub exclude_from: Option<PathBuf>,
    pub exclude_hidden: bool,
    pub quiet: bool,
    pub compact_threshold: usize,
    pub compact_cooldown: Duration,
    pub max_delta_entries: usize,
    pub liveness_poll: Duration,
    pub parent_pid: Option<u32>,
}

impl WatchOptions {
    pub fn new(db_path: PathBuf, socket_path: PathBuf, excludes: ExcludeRules, quiet: bool) -> Self {
        Self {
            db_path,
            socket_path,
            excludes,
            exclude_from: None,
            exclude_hidden: false,
            quiet,
            compact_threshold: DEFAULT_COMPACT_THRESHOLD,
            compact_cooldown: Duration::from_secs(DEFAULT_COMPACT_COOLDOWN_SECS),
            max_delta_entries: DEFAULT_MAX_DELTA_ENTRIES,
            liveness_poll: Duration::from_millis(DEFAULT_LIVENESS_POLL_MS),
            parent_pid: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum DaemonRequest {
    Search(SearchRequest),
    Idf(IdfSearchRequest),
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
    classes: Option<NodeClassTable>,
    delta: DeltaLayer,
}

struct CompactionSignal {
    mutex: Mutex<bool>,
    condvar: Condvar,
}

impl CompactionSignal {
    fn new() -> Self {
        Self {
            mutex: Mutex::new(false),
            condvar: Condvar::new(),
        }
    }

    fn notify(&self) {
        if let Ok(mut pending) = self.mutex.lock() {
            *pending = true;
            self.condvar.notify_all();
        }
    }

    fn wait_for_trigger(&self, shutdown: &AtomicBool, timeout: Option<Duration>) {
        let Ok(mut pending) = self.mutex.lock() else {
            return;
        };
        if shutdown.load(Ordering::SeqCst) {
            return;
        }
        if *pending {
            *pending = false;
            return;
        }
        match timeout {
            Some(dur) => {
                let (mut guard, _) = self.condvar.wait_timeout(pending, dur).unwrap();
                *guard = false;
            }
            None => {
                let mut guard = self.condvar.wait(pending).unwrap();
                *guard = false;
            }
        }
    }
}

fn build_classes_if_small(db: &MmapDatabase) -> Option<NodeClassTable> {
    if db.node_count() <= EAGER_CLASS_TABLE_MAX_NODES {
        Some(NodeClassTable::build(db))
    } else {
        None
    }
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canon_parent) = fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    path.to_path_buf()
}

fn collect_internal_paths(
    db_path: &Path,
    socket_path: &Path,
    exclude_from: Option<&Path>,
) -> HashSet<String> {
    let mut set = HashSet::new();
    let tmp_path = db_path.with_extension("lfdb.tmp");
    let delta_path = delta_path_for(db_path);
    let delta_tmp_path = delta_tmp_path_for(db_path);
    for p in [
        db_path,
        tmp_path.as_path(),
        delta_path.as_path(),
        delta_tmp_path.as_path(),
        socket_path,
    ] {
        set.insert(clean_path_string(p));
        set.insert(clean_path_string(&canonicalize_best_effort(p)));
    }
    if let Some(ex) = exclude_from {
        set.insert(clean_path_string(ex));
        set.insert(clean_path_string(&canonicalize_best_effort(ex)));
    }
    set
}

fn collect_root_variants(roots: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(roots.len() * 2);
    for r in roots {
        out.push(r.clone());
        let canon = clean_path_string(&canonicalize_best_effort(Path::new(r)));
        if canon != *r {
            out.push(canon);
        }
    }
    out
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

pub fn query_daemon_idf(
    socket_path: &Path,
    req: &IdfSearchRequest,
) -> std::io::Result<IdfSearchResponse> {
    let mut stream = connect_daemon(socket_path, Duration::from_secs(30))?;
    let payload = serde_json::to_string(&DaemonRequest::Idf(req.clone()))?;
    writeln!(stream, "{payload}")?;
    stream.flush()?;

    let reader = BufReader::new(stream);
    let mut hits = Vec::new();
    let mut total = 0usize;
    let mut corpus_files = 0usize;
    let mut term_df = std::collections::BTreeMap::new();
    let mut saw_done = false;
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let val: serde_json::Value = serde_json::from_str(&line)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if val.get("done").and_then(|v| v.as_bool()) == Some(true) {
            total = val
                .get("total")
                .and_then(|v| v.as_u64())
                .unwrap_or(hits.len() as u64) as usize;
            corpus_files = val
                .get("corpus_files")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            if let Some(obj) = val.get("term_df").and_then(|v| v.as_object()) {
                for (k, v) in obj {
                    if let Some(n) = v.as_u64() {
                        term_df.insert(k.clone(), n as usize);
                    }
                }
            }
            saw_done = true;
            break;
        }
        let hit: IdfSearchHit = serde_json::from_value(val)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        hits.push(hit);
    }
    if !saw_done {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "daemon closed connection before completing idf response",
        ));
    }
    Ok(IdfSearchResponse {
        hits,
        total,
        corpus_files,
        term_df,
    })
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

fn handle_fs_event(
    state: &Arc<RwLock<DaemonState>>,
    event: Event,
    excludes: &ExcludeRules,
    root_variants: &[String],
    internal_paths: &HashSet<String>,
    compact_threshold: usize,
    compaction_signal: &CompactionSignal,
) {
    let mut should_notify = false;
    {
        let mut guard = state.write().unwrap();
        for path in &event.paths {
            let full = clean_path_string(path);
            if internal_paths.contains(&full)
                || full.split(['/', '\\']).any(|seg| seg.starts_with(STAGING_DIR_PREFIX))
            {
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if excludes.is_excluded_with_roots(&full, &name, root_variants) {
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
        if compact_threshold > 0 && guard.delta.len() >= compact_threshold {
            should_notify = true;
        }
    }

    if should_notify {
        compaction_signal.notify();
    }
}

fn spawn_refresh_subprocess(
    exe_path: &Path,
    db_path: &Path,
    exclude_from: Option<&Path>,
    exclude_hidden: bool,
    shutdown: &AtomicBool,
) -> bool {
    let mut cmd = Command::new(exe_path);
    cmd.arg("refresh")
        .arg("--db")
        .arg(db_path)
        .arg("--concurrency")
        .arg(COMPACT_REFRESH_CONCURRENCY)
        .arg("--compact")
        .arg("--json")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if exclude_hidden {
        cmd.arg("--exclude-hidden");
    }
    if let Some(ex) = exclude_from
        && ex.exists()
    {
        cmd.arg("--exclude-from").arg(ex);
    }

    let Ok(mut child) = cmd.spawn() else {
        return false;
    };

    loop {
        if shutdown.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn failure_backoff(base_cooldown: Duration, consecutive_failures: u32) -> Duration {
    let base = base_cooldown.max(MIN_FAILURE_BACKOFF);
    let shift = consecutive_failures.saturating_sub(1).min(4);
    let mult = 1u32 << shift;
    base.saturating_mul(mult).min(MAX_FAILURE_BACKOFF)
}

fn flush_delta_if_dirty(state: &Arc<RwLock<DaemonState>>, flushed_seq: &AtomicU64) {
    let guard = state.read().unwrap();
    let seq = guard.delta.current_seq();
    if seq == flushed_seq.load(Ordering::Relaxed) {
        return;
    }
    if guard.delta.save_for_database(&guard.db).is_ok() {
        flushed_seq.store(seq, Ordering::Relaxed);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_compaction_worker(
    state: Arc<RwLock<DaemonState>>,
    signal: Arc<CompactionSignal>,
    shutdown: Arc<AtomicBool>,
    compacting: Arc<AtomicBool>,
    flushed_seq: Arc<AtomicU64>,
    db_path: PathBuf,
    exclude_from: Option<PathBuf>,
    exclude_hidden: bool,
    compact_threshold: usize,
    compact_cooldown: Duration,
) {
    let exe_path = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return,
    };
    let mut last_attempt: Option<Instant> = None;
    let mut consecutive_failures: u32 = 0;

    while !shutdown.load(Ordering::SeqCst) {
        let delta_len = state.read().unwrap().delta.len();
        if compact_threshold == 0 || delta_len < compact_threshold {
            signal.wait_for_trigger(&shutdown, None);
            continue;
        }

        let required_wait = if consecutive_failures > 0 {
            failure_backoff(compact_cooldown, consecutive_failures)
        } else {
            compact_cooldown
        };

        if let Some(prev) = last_attempt {
            let elapsed = prev.elapsed();
            if elapsed < required_wait {
                signal.wait_for_trigger(&shutdown, Some(required_wait - elapsed));
                continue;
            }
        }

        std::thread::sleep(COMPACT_SETTLE_WAIT);
        if shutdown.load(Ordering::SeqCst) {
            break;
        }

        let start_seq = state.read().unwrap().delta.current_seq();
        compacting.store(true, Ordering::SeqCst);
        let ok = spawn_refresh_subprocess(
            &exe_path,
            &db_path,
            exclude_from.as_deref(),
            exclude_hidden,
            &shutdown,
        );
        compacting.store(false, Ordering::SeqCst);
        last_attempt = Some(Instant::now());

        if shutdown.load(Ordering::SeqCst) {
            break;
        }

        if ok && let Ok(new_db) = MmapDatabase::open(&db_path) {
            let new_classes = build_classes_if_small(&new_db);
            {
                let mut guard = state.write().unwrap();
                guard.db = new_db;
                guard.classes = new_classes;
                guard.delta.prune_up_to(start_seq);
                let seq = guard.delta.current_seq();
                if guard.delta.save_for_database(&guard.db).is_ok() {
                    flushed_seq.store(seq, Ordering::Relaxed);
                }
            }
            release_allocator_memory();
            consecutive_failures = 0;
        } else {
            consecutive_failures = consecutive_failures.saturating_add(1);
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
                    .search_merged_with_classes(&guard.db, &search_req, guard.classes.as_ref())
            };
            for hit in &res.hits {
                if let Ok(j) = serde_json::to_string(hit) {
                    let _ = writeln!(stream, "{j}");
                }
            }
            let _ = writeln!(stream, "{{\"done\":true,\"total\":{}}}", res.total);
            let _ = stream.flush();
        }
        DaemonRequest::Idf(idf_req) => {
            let res = {
                let guard = state.read().unwrap();
                idf_search_with_delta(&guard.db, Some(&guard.delta), &idf_req)
            };
            for hit in &res.hits {
                if let Ok(j) = serde_json::to_string(hit) {
                    let _ = writeln!(stream, "{j}");
                }
            }
            let done = serde_json::json!({
                "done": true,
                "total": res.total,
                "corpus_files": res.corpus_files,
                "term_df": res.term_df,
            });
            let _ = writeln!(stream, "{done}");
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

#[cfg(unix)]
const SIGINT: i32 = 2;
#[cfg(unix)]
const SIGTERM: i32 = 15;

#[cfg(unix)]
unsafe extern "C" {
    fn pipe(fds: *mut i32) -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
}

#[cfg(unix)]
static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn handle_termination_signal(_sig: i32) {
    let fd = SIGNAL_WAKE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = b's';
        // SAFETY: POSIX write on a valid pipe fd is async-signal-safe.
        unsafe {
            let _ = write(fd, (&byte as *const u8).cast(), 1);
        }
    }
}

#[cfg(unix)]
struct UnixSignalWatcher {
    write_fd: i32,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl UnixSignalWatcher {
    fn install(
        shutdown: Arc<AtomicBool>,
        flush_signal: Arc<CompactionSignal>,
        compaction_signal: Arc<CompactionSignal>,
        socket_path: PathBuf,
    ) -> Option<Self> {
        let mut fds = [0i32; 2];
        // SAFETY: fds is a valid 2-element array for POSIX pipe.
        if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        let read_fd = fds[0];
        let write_fd = fds[1];
        SIGNAL_WAKE_FD.store(write_fd, Ordering::SeqCst);
        let handler_addr = handle_termination_signal as *const () as usize;
        // SAFETY: handle_termination_signal is an async-signal-safe C function pointer.
        unsafe {
            signal(SIGTERM, handler_addr);
            signal(SIGINT, handler_addr);
        }
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 1];
            loop {
                // SAFETY: read_fd is owned exclusively by this thread and buf is valid for 1 byte.
                let n = unsafe { read(read_fd, buf.as_mut_ptr().cast(), 1) };
                if n > 0 {
                    if buf[0] == b's' {
                        shutdown.store(true, Ordering::SeqCst);
                        flush_signal.notify();
                        compaction_signal.notify();
                        wake_listener(&socket_path);
                    }
                    break;
                }
                if n == 0 {
                    break;
                }
                if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    break;
                }
            }
            // SAFETY: read_fd is closed once before thread exit.
            unsafe {
                let _ = close(read_fd);
            }
        });
        Some(Self {
            write_fd,
            handle: Some(handle),
        })
    }
}

#[cfg(unix)]
impl Drop for UnixSignalWatcher {
    fn drop(&mut self) {
        let _ = SIGNAL_WAKE_FD.compare_exchange(
            self.write_fd,
            -1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        let byte: u8 = b'q';
        // SAFETY: write_fd is owned by Self until closed below.
        unsafe {
            let _ = write(self.write_fd, (&byte as *const u8).cast(), 1);
            let _ = close(self.write_fd);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
fn socket_identity(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(unix)]
fn wake_listener(socket_path: &Path) {
    let _ = UnixStream::connect(socket_path);
}

#[cfg(windows)]
fn wake_listener(addr: SocketAddr) {
    let _ = TcpStream::connect(addr);
}

pub fn run_watch_daemon(
    db_path: PathBuf,
    socket_path: PathBuf,
    excludes: ExcludeRules,
    quiet: bool,
) -> std::io::Result<()> {
    run_watch_daemon_with_options(WatchOptions::new(db_path, socket_path, excludes, quiet))
}

pub fn run_watch_daemon_with_options(options: WatchOptions) -> std::io::Result<()> {
    cleanup_orphan_staging_dirs(&options.db_path);
    let db = MmapDatabase::open(&options.db_path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let classes = build_classes_if_small(&db);
    let base_nodes = db.node_count();
    let compact_threshold = effective_compact_threshold(
        options.compact_threshold,
        base_nodes,
        options.max_delta_entries,
    );
    let loaded_delta = DeltaLayer::load_for_database(&db, options.max_delta_entries);
    let initial_seq = loaded_delta.current_seq();
    let raw_roots: Vec<String> = db.roots().to_vec();
    let root_paths: Vec<PathBuf> = raw_roots.iter().map(PathBuf::from).collect();
    let root_variants = Arc::new(collect_root_variants(&raw_roots));
    let internal_paths = Arc::new(collect_internal_paths(
        &options.db_path,
        &options.socket_path,
        options.exclude_from.as_deref(),
    ));

    let state = Arc::new(RwLock::new(DaemonState {
        db,
        classes,
        delta: loaded_delta,
    }));
    let flushed_seq = Arc::new(AtomicU64::new(initial_seq));
    release_allocator_memory();

    if options.socket_path.exists() {
        let _ = fs::remove_file(&options.socket_path);
    }
    if let Some(parent) = options.socket_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let shutdown = Arc::new(AtomicBool::new(false));
    let exited = Arc::new(AtomicBool::new(false));
    let compacting = Arc::new(AtomicBool::new(false));
    let flush_signal = Arc::new(CompactionSignal::new());
    let compaction_signal = Arc::new(CompactionSignal::new());

    let flush_handle = std::thread::spawn({
        let state = Arc::clone(&state);
        let flushed_seq = Arc::clone(&flushed_seq);
        let shutdown = Arc::clone(&shutdown);
        let flush_signal = Arc::clone(&flush_signal);
        move || {
            let interval = Duration::from_millis(DEFAULT_DELTA_FLUSH_MS);
            while !shutdown.load(Ordering::SeqCst) {
                flush_signal.wait_for_trigger(&shutdown, Some(interval));
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                flush_delta_if_dirty(&state, &flushed_seq);
            }
        }
    });

    let worker_handle = std::thread::spawn({
        let state = Arc::clone(&state);
        let signal = Arc::clone(&compaction_signal);
        let shutdown = Arc::clone(&shutdown);
        let compacting = Arc::clone(&compacting);
        let flushed_seq = Arc::clone(&flushed_seq);
        let db_path = options.db_path.clone();
        let exclude_from = options.exclude_from.clone();
        let exclude_hidden = options.exclude_hidden;
        let compact_cooldown = options.compact_cooldown;
        move || {
            run_compaction_worker(
                state,
                signal,
                shutdown,
                compacting,
                flushed_seq,
                db_path,
                exclude_from,
                exclude_hidden,
                compact_threshold,
                compact_cooldown,
            );
        }
    });

    let watch_state = Arc::clone(&state);
    let watch_excludes = options.excludes.clone();
    let watch_roots = Arc::clone(&root_variants);
    let watch_internals = Arc::clone(&internal_paths);
    let watch_signal = Arc::clone(&compaction_signal);
    let watch_threshold = compact_threshold;
    let mut watcher: RecommendedWatcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(event) = res {
            handle_fs_event(
                &watch_state,
                event,
                &watch_excludes,
                &watch_roots,
                &watch_internals,
                watch_threshold,
                &watch_signal,
            );
        }
    })
    .map_err(|e| std::io::Error::other(e.to_string()))?;

    for root in &root_paths {
        let _ = watcher.watch(root, RecursiveMode::Recursive);
    }

    #[cfg(unix)]
    {
        let listener = UnixListener::bind(&options.socket_path)?;
        let expected_socket_id = socket_identity(&options.socket_path);
        let _signal_watcher = UnixSignalWatcher::install(
            Arc::clone(&shutdown),
            Arc::clone(&flush_signal),
            Arc::clone(&compaction_signal),
            options.socket_path.clone(),
        );

        let watchdog_shutdown = Arc::clone(&shutdown);
        let watchdog_exited = Arc::clone(&exited);
        let watchdog_compacting = Arc::clone(&compacting);
        let watchdog_flush_signal = Arc::clone(&flush_signal);
        let watchdog_signal = Arc::clone(&compaction_signal);
        let watchdog_db = options.db_path.clone();
        let watchdog_sock = options.socket_path.clone();
        let poll_interval = options.liveness_poll.max(Duration::from_millis(50));
        let parent_pid = options.parent_pid;
        std::thread::spawn(move || {
            let mut missing_db_ticks = 0u8;
            while !watchdog_shutdown.load(Ordering::SeqCst) {
                std::thread::sleep(poll_interval);
                if watchdog_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                if !watchdog_db.exists() {
                    if watchdog_compacting.load(Ordering::SeqCst) {
                        missing_db_ticks = missing_db_ticks.saturating_add(1);
                    } else {
                        missing_db_ticks = 2;
                    }
                } else {
                    missing_db_ticks = 0;
                }
                let sock_lost = expected_socket_id.is_some()
                    && socket_identity(&watchdog_sock) != expected_socket_id;
                let parent_dead = parent_pid.is_some_and(|pid| !is_pid_alive(pid));

                if missing_db_ticks >= 2 || sock_lost || parent_dead {
                    watchdog_shutdown.store(true, Ordering::SeqCst);
                    watchdog_flush_signal.notify();
                    watchdog_signal.notify();
                    if !sock_lost {
                        wake_listener(&watchdog_sock);
                    }
                    std::thread::sleep(Duration::from_millis(2_000));
                    if !watchdog_exited.load(Ordering::SeqCst) {
                        std::process::exit(0);
                    }
                    break;
                }
            }
        });

        if !options.quiet {
            eprintln!(
                "lightfind watch serving {} on {}",
                options.db_path.display(),
                options.socket_path.display()
            );
        }
        for stream in listener.incoming() {
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = stream else { continue };
            let state = Arc::clone(&state);
            std::thread::spawn(move || handle_connection(stream, state));
        }

        shutdown.store(true, Ordering::SeqCst);
        flush_signal.notify();
        compaction_signal.notify();
        drop(watcher);
        flush_delta_if_dirty(&state, &flushed_seq);
        drop(listener);
        if expected_socket_id.is_some()
            && socket_identity(&options.socket_path) == expected_socket_id
        {
            let _ = fs::remove_file(&options.socket_path);
        }
    }

    #[cfg(windows)]
    {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let addr_str = addr.to_string();
        fs::write(&options.socket_path, &addr_str)?;

        let watchdog_shutdown = Arc::clone(&shutdown);
        let watchdog_exited = Arc::clone(&exited);
        let watchdog_compacting = Arc::clone(&compacting);
        let watchdog_flush_signal = Arc::clone(&flush_signal);
        let watchdog_signal = Arc::clone(&compaction_signal);
        let watchdog_db = options.db_path.clone();
        let watchdog_sock = options.socket_path.clone();
        let expected_addr = addr_str.clone();
        let poll_interval = options.liveness_poll.max(Duration::from_millis(50));
        let parent_pid = options.parent_pid;
        std::thread::spawn(move || {
            let mut missing_db_ticks = 0u8;
            while !watchdog_shutdown.load(Ordering::SeqCst) {
                std::thread::sleep(poll_interval);
                if watchdog_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                if !watchdog_db.exists() {
                    if watchdog_compacting.load(Ordering::SeqCst) {
                        missing_db_ticks = missing_db_ticks.saturating_add(1);
                    } else {
                        missing_db_ticks = 2;
                    }
                } else {
                    missing_db_ticks = 0;
                }
                let sock_lost = fs::read_to_string(&watchdog_sock)
                    .map(|s| s.trim() != expected_addr)
                    .unwrap_or(true);
                let parent_dead = parent_pid.is_some_and(|pid| !is_pid_alive(pid));

                if missing_db_ticks >= 2 || sock_lost || parent_dead {
                    watchdog_shutdown.store(true, Ordering::SeqCst);
                    watchdog_flush_signal.notify();
                    watchdog_signal.notify();
                    wake_listener(addr);
                    std::thread::sleep(Duration::from_millis(2_000));
                    if !watchdog_exited.load(Ordering::SeqCst) {
                        std::process::exit(0);
                    }
                    break;
                }
            }
        });

        if !options.quiet {
            eprintln!(
                "lightfind watch serving {} on {} ({})",
                options.db_path.display(),
                options.socket_path.display(),
                addr
            );
        }
        for stream in listener.incoming() {
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = stream else { continue };
            let state = Arc::clone(&state);
            std::thread::spawn(move || handle_connection(stream, state));
        }

        shutdown.store(true, Ordering::SeqCst);
        flush_signal.notify();
        compaction_signal.notify();
        drop(watcher);
        flush_delta_if_dirty(&state, &flushed_seq);
        drop(listener);
        if fs::read_to_string(&options.socket_path)
            .map(|s| s.trim() == addr_str)
            .unwrap_or(false)
        {
            let _ = fs::remove_file(&options.socket_path);
        }
    }

    let _ = flush_handle.join();
    let _ = worker_handle.join();
    exited.store(true, Ordering::SeqCst);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{write_database, InputEntry, ROOT_PARENT};
    use tempfile::tempdir;

    #[test]
    fn internal_paths_filter_ignores_db_tmp_socket_and_exclude_file() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("idx.lfdb");
        let tmp = db.with_extension("lfdb.tmp");
        let sock = dir.path().join("idx.sock");
        let ex = dir.path().join("excludes.txt");
        fs::write(&db, "x").unwrap();
        fs::write(&ex, "node_modules\n").unwrap();

        let internal = collect_internal_paths(&db, &sock, Some(&ex));
        assert!(internal.contains(&clean_path_string(&db)));
        assert!(internal.contains(&clean_path_string(&tmp)));
        assert!(internal.contains(&clean_path_string(&sock)));
        assert!(internal.contains(&clean_path_string(&ex)));
        assert!(internal.contains(&clean_path_string(&canonicalize_best_effort(&tmp))));
        assert!(internal.contains(&clean_path_string(&crate::delta::delta_path_for(&db))));
        assert!(internal.contains(&clean_path_string(&crate::delta::delta_tmp_path_for(&db))));
    }

    #[test]
    fn effective_compact_threshold_scales_for_large_dbs_and_respects_explicit_overrides() {
        assert_eq!(effective_compact_threshold(0, 25_000_000, 100_000), 0);
        assert_eq!(effective_compact_threshold(4, 25_000_000, 100_000), 4);
        assert_eq!(
            effective_compact_threshold(DEFAULT_COMPACT_THRESHOLD, 10_000, 100_000),
            DEFAULT_COMPACT_THRESHOLD
        );
        assert_eq!(
            effective_compact_threshold(DEFAULT_COMPACT_THRESHOLD, 500_000, 100_000),
            25_000
        );
        assert_eq!(
            effective_compact_threshold(DEFAULT_COMPACT_THRESHOLD, 25_000_000, 100_000),
            80_000
        );
    }

    #[test]
    fn failure_backoff_grows_exponentially_and_caps() {
        assert_eq!(failure_backoff(Duration::from_secs(10), 1), Duration::from_secs(10));
        assert_eq!(failure_backoff(Duration::from_secs(10), 2), Duration::from_secs(20));
        assert_eq!(failure_backoff(Duration::from_secs(10), 3), Duration::from_secs(40));
        assert_eq!(failure_backoff(Duration::from_secs(1800), 10), MAX_FAILURE_BACKOFF);
        assert_eq!(failure_backoff(Duration::from_secs(0), 1), MIN_FAILURE_BACKOFF);
    }

    #[test]
    fn build_classes_is_eager_only_for_small_databases() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("small.lfdb");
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
                name: "a.txt".to_string(),
                is_dir: false,
                is_hidden: false,
                size: 1,
                mtime_secs: 1,
            },
        ];
        write_database(&db_path, &["/root".to_string()], &entries).unwrap();
        let db = MmapDatabase::open(&db_path).unwrap();
        assert!(build_classes_if_small(&db).is_some());
    }
}
