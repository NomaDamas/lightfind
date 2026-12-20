use clap::{Parser, Subcommand};
use lightfind::daemon::{
    default_socket_path, query_daemon_idf, query_daemon_search, query_daemon_stats,
    run_watch_daemon_with_options, StatsResponse, WatchOptions, DEFAULT_COMPACT_COOLDOWN_SECS,
    DEFAULT_COMPACT_THRESHOLD, DEFAULT_LIVENESS_POLL_MS,
};
use lightfind::delta::{DeltaLayer, DEFAULT_MAX_DELTA_ENTRIES};
use lightfind::exclude::ExcludeRules;
use lightfind::format::MmapDatabase;
use lightfind::idf::{
    idf_search_with_delta, IdfSearchHit, IdfSearchRequest, IdfSearchResponse, DEFAULT_IDF_LIMIT,
    DEFAULT_MAX_DF_RATIO,
};
use lightfind::qos::{
    apply_background_qos, effective_concurrency_for, effective_memory_budget_mb,
};
use lightfind::query::{rank_search_hits, SearchHit, SearchRequest, SortKey};
use lightfind::refresh::{refresh_database_with_options, RefreshOptions};
use lightfind::scanner::{scan_roots_to_database, ScanOptions};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "lightfind", version, about = "Light-speed, lightweight mmap trigram file-name search engine")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Index {
        #[arg(short = 'd', long = "db")]
        db: PathBuf,
        #[arg(short = 'i', long = "include", required = true)]
        include: Vec<PathBuf>,
        #[arg(long = "exclude-path")]
        exclude_path: Vec<String>,
        #[arg(long = "exclude-name")]
        exclude_name: Vec<String>,
        #[arg(long = "exclude-from")]
        exclude_from: Option<PathBuf>,
        #[arg(long = "exclude-hidden")]
        exclude_hidden: bool,
        #[arg(long = "no-default-excludes")]
        no_default_excludes: bool,
        #[arg(long = "concurrency", default_value_t = 0)]
        concurrency: usize,
        #[arg(long = "memory-budget-mb", default_value_t = 0)]
        memory_budget_mb: usize,
        #[arg(long = "foreground")]
        foreground: bool,
        #[arg(long = "full")]
        full: bool,
    },
    Refresh {
        #[arg(short = 'd', long = "db")]
        db: PathBuf,
        #[arg(short = 'i', long = "include")]
        include: Vec<PathBuf>,
        #[arg(long = "exclude-path")]
        exclude_path: Vec<String>,
        #[arg(long = "exclude-name")]
        exclude_name: Vec<String>,
        #[arg(long = "exclude-from")]
        exclude_from: Option<PathBuf>,
        #[arg(long = "exclude-hidden")]
        exclude_hidden: bool,
        #[arg(long = "no-default-excludes")]
        no_default_excludes: bool,
        #[arg(long = "concurrency", default_value_t = 0)]
        concurrency: usize,
        #[arg(long = "memory-budget-mb", default_value_t = 0)]
        memory_budget_mb: usize,
        #[arg(long = "foreground")]
        foreground: bool,
        #[arg(long = "full")]
        full: bool,
        #[arg(long = "compact")]
        compact: bool,
        #[arg(short = 'j', long = "json")]
        json: bool,
    },
    Search {
        #[arg(short = 'd', long = "db", required = true)]
        db: Vec<PathBuf>,
        #[arg(short = 's', long = "socket")]
        socket: Option<PathBuf>,
        #[arg(long = "no-daemon")]
        no_daemon: bool,
        #[arg(short = 'n', long = "limit", default_value_t = 100)]
        limit: usize,
        #[arg(long = "sort")]
        sort: Option<String>,
        #[arg(long = "desc")]
        desc: bool,
        #[arg(short = 'r', long = "regex")]
        regex: bool,
        #[arg(short = 'c', long = "case")]
        match_case: bool,
        #[arg(short = 'p', long = "path")]
        match_path: bool,
        #[arg(short = 'f', long = "files")]
        files_only: bool,
        #[arg(short = 'F', long = "folders")]
        folders_only: bool,
        #[arg(long = "scope")]
        scope: Option<String>,
        #[arg(short = 'j', long = "json")]
        json: bool,
        #[arg(long = "count")]
        count: bool,
        query: Vec<String>,
    },
    Idf {
        #[arg(short = 'd', long = "db", required = true)]
        db: Vec<PathBuf>,
        #[arg(short = 's', long = "socket")]
        socket: Option<PathBuf>,
        #[arg(long = "no-daemon")]
        no_daemon: bool,
        #[arg(short = 'n', long = "limit", default_value_t = DEFAULT_IDF_LIMIT)]
        limit: usize,
        #[arg(short = 'p', long = "path")]
        match_path: bool,
        #[arg(short = 'f', long = "files")]
        files_only: bool,
        #[arg(short = 'F', long = "folders")]
        folders_only: bool,
        #[arg(long = "scope")]
        scope: Option<String>,
        #[arg(long = "max-df-ratio", default_value_t = DEFAULT_MAX_DF_RATIO)]
        max_df_ratio: f64,
        #[arg(short = 'j', long = "json")]
        json: bool,
        terms: Vec<String>,
    },
    Watch {
        #[arg(short = 'd', long = "db")]
        db: PathBuf,
        #[arg(short = 's', long = "socket")]
        socket: Option<PathBuf>,
        #[arg(long = "exclude-from")]
        exclude_from: Option<PathBuf>,
        #[arg(long = "exclude-hidden")]
        exclude_hidden: bool,
        #[arg(long = "compact-threshold", default_value_t = DEFAULT_COMPACT_THRESHOLD)]
        compact_threshold: usize,
        #[arg(long = "compact-cooldown-secs", default_value_t = DEFAULT_COMPACT_COOLDOWN_SECS)]
        compact_cooldown_secs: u64,
        #[arg(long = "max-delta-entries", default_value_t = DEFAULT_MAX_DELTA_ENTRIES)]
        max_delta_entries: usize,
        #[arg(long = "liveness-poll-ms", default_value_t = DEFAULT_LIVENESS_POLL_MS)]
        liveness_poll_ms: u64,
        #[arg(long = "parent-pid")]
        parent_pid: Option<u32>,
        #[arg(long = "quiet")]
        quiet: bool,
    },
    Stats {
        #[arg(short = 'd', long = "db")]
        db: PathBuf,
        #[arg(short = 's', long = "socket")]
        socket: Option<PathBuf>,
    },
}

fn parse_sort(raw: Option<String>) -> Option<SortKey> {
    match raw.as_deref() {
        Some("name") => Some(SortKey::Name),
        Some("path") => Some(SortKey::Path),
        Some("size") => Some(SortKey::Size),
        Some("mtime") => Some(SortKey::Mtime),
        _ => None,
    }
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::Index {
            db,
            include,
            exclude_path,
            exclude_name,
            exclude_from,
            exclude_hidden,
            no_default_excludes,
            concurrency,
            memory_budget_mb,
            foreground,
            full,
        } => {
            if !foreground {
                apply_background_qos();
            }
            let t0 = Instant::now();
            let mut excludes = if no_default_excludes {
                ExcludeRules::default()
            } else {
                ExcludeRules::with_defaults()
            };
            excludes.exclude_hidden = exclude_hidden;
            for p in &exclude_path {
                excludes.add_full_path(p);
            }
            for n in &exclude_name {
                excludes.add_basename(n);
            }
            if let Some(ref file) = exclude_from
                && let Err(e) = excludes.load_exclude_from_file(file)
            {
                eprintln!("lightfind index: failed to read --exclude-from: {e}");
                std::process::exit(1);
            }
            let threads = effective_concurrency_for(concurrency, foreground);
            let mem_mb = effective_memory_budget_mb(memory_budget_mb);
            if !full && db.exists() {
                let inc_opts = RefreshOptions {
                    include_override: Some(include.clone()),
                    concurrency: threads,
                    force_full: false,
                    memory_budget_mb: mem_mb,
                    background: !foreground,
                    ..Default::default()
                };
                if let Ok(stats) = refresh_database_with_options(&db, &excludes, &inc_opts) {
                    println!(
                        "indexed {} files, {} folders (reused {}/{} dirs; rescanned {} dirs; rewritten={}) in {:.2}s -> {}",
                        stats.files,
                        stats.folders,
                        stats.reused_dirs,
                        stats.reused_dirs + stats.rescanned_dirs,
                        stats.rescanned_dirs,
                        stats.rewritten,
                        stats.elapsed_secs,
                        db.display()
                    );
                    return;
                }
            }

            let scan_opts = ScanOptions {
                concurrency: threads,
                memory_budget_mb: mem_mb,
                background: !foreground,
            };
            match scan_roots_to_database(&db, &include, &excludes, &scan_opts) {
                Ok(hdr) => {
                    let elapsed = t0.elapsed().as_secs_f64();
                    println!(
                        "indexed {} files, {} folders ({} grams) in {:.2}s -> {}",
                        hdr.file_count,
                        hdr.folder_count,
                        hdr.grams_count,
                        elapsed,
                        db.display()
                    );
                }
                Err(e) => {
                    eprintln!("lightfind index: {e}");
                    std::process::exit(1);
                }
            }
        }
        Commands::Refresh {
            db,
            include,
            exclude_path,
            exclude_name,
            exclude_from,
            exclude_hidden,
            no_default_excludes,
            concurrency,
            memory_budget_mb,
            foreground,
            full,
            compact,
            json,
        } => {
            if !foreground {
                apply_background_qos();
            }
            let mut excludes = if no_default_excludes {
                ExcludeRules::default()
            } else {
                ExcludeRules::with_defaults()
            };
            excludes.exclude_hidden = exclude_hidden;
            for p in &exclude_path {
                excludes.add_full_path(p);
            }
            for n in &exclude_name {
                excludes.add_basename(n);
            }
            if let Some(ref file) = exclude_from
                && let Err(e) = excludes.load_exclude_from_file(file)
            {
                eprintln!("lightfind refresh: failed to read --exclude-from: {e}");
                std::process::exit(1);
            }
            let opts = RefreshOptions {
                include_override: if include.is_empty() { None } else { Some(include) },
                concurrency: effective_concurrency_for(concurrency, foreground),
                force_full: full,
                compact,
                memory_budget_mb: effective_memory_budget_mb(memory_budget_mb),
                background: !foreground,
                ..Default::default()
            };
            match refresh_database_with_options(&db, &excludes, &opts) {
                Ok(stats) => {
                    if json {
                        println!("{}", serde_json::to_string(&stats).unwrap());
                    } else {
                        println!(
                            "refreshed {} files, {} folders (reused {}/{} dirs, {} files; rescanned {} dirs, {} files; rewritten={}) in {:.2}s -> {}",
                            stats.files,
                            stats.folders,
                            stats.reused_dirs,
                            stats.reused_dirs + stats.rescanned_dirs,
                            stats.reused_files,
                            stats.rescanned_dirs,
                            stats.scanned_files,
                            stats.rewritten,
                            stats.elapsed_secs,
                            db.display()
                        );
                    }
                }
                Err(e) => {
                    eprintln!("lightfind refresh: {e}");
                    std::process::exit(1);
                }
            }
        }
        Commands::Search {
            db,
            socket,
            no_daemon,
            limit,
            sort,
            desc,
            regex,
            match_case,
            match_path,
            files_only,
            folders_only,
            scope,
            json,
            count,
            query,
        } => {
            let req = SearchRequest {
                query: query.join(" "),
                regex,
                match_case,
                match_path,
                files_only,
                folders_only,
                limit: if count { 0 } else { limit },
                sort: parse_sort(sort),
                descending: desc,
                scope,
            };

            let responses: Vec<(Vec<SearchHit>, usize)> = db
                .par_iter()
                .filter_map(|db_path| {
                    if !no_daemon && db.len() == 1 {
                        let sock = socket.clone().unwrap_or_else(|| default_socket_path(db_path));
                        if sock.exists()
                            && let Ok(resp) = query_daemon_search(&sock, &req)
                        {
                            return Some((resp.hits, resp.total));
                        }
                    }
                    let opened = MmapDatabase::open(db_path).ok()?;
                    let delta = DeltaLayer::load_for_database(&opened, DEFAULT_MAX_DELTA_ENTRIES);
                    let resp = delta.search_merged(&opened, &req);
                    Some((resp.hits, resp.total))
                })
                .collect();

            let multi_shard = responses.len() > 1;
            let mut seen = HashSet::new();
            let mut merged = Vec::new();
            let mut total = 0usize;
            for (hits, t) in responses {
                total += t;
                for h in hits {
                    if seen.insert(h.path.clone()) {
                        merged.push(h);
                    }
                }
            }
            if multi_shard {
                rank_search_hits(&mut merged, &req);
            }
            if !count && limit > 0 && merged.len() > limit {
                merged.truncate(limit);
            }

            if count {
                println!("{total}");
            } else if json {
                for h in &merged {
                    if let Ok(line) = serde_json::to_string(h) {
                        println!("{line}");
                    }
                }
                println!("{{\"done\":true,\"total\":{total}}}");
            } else {
                for h in &merged {
                    println!("{}", h.path);
                }
            }
        }
        Commands::Idf {
            db,
            socket,
            no_daemon,
            limit,
            match_path,
            files_only,
            folders_only,
            scope,
            max_df_ratio,
            json,
            terms,
        } => {
            let req = IdfSearchRequest {
                terms,
                files_only,
                folders_only,
                match_path,
                limit,
                scope,
                max_df_ratio,
            };

            let responses: Vec<IdfSearchResponse> = db
                .par_iter()
                .filter_map(|db_path| {
                    if !no_daemon && db.len() == 1 {
                        let sock = socket.clone().unwrap_or_else(|| default_socket_path(db_path));
                        if sock.exists()
                            && let Ok(resp) = query_daemon_idf(&sock, &req)
                        {
                            return Some(resp);
                        }
                    }
                    let opened = MmapDatabase::open(db_path).ok()?;
                    let delta = DeltaLayer::load_for_database(&opened, DEFAULT_MAX_DELTA_ENTRIES);
                    Some(idf_search_with_delta(
                        &opened,
                        if delta.is_empty() { None } else { Some(&delta) },
                        &req,
                    ))
                })
                .collect();

            let mut seen = HashSet::new();
            let mut merged: Vec<IdfSearchHit> = Vec::new();
            let mut total = 0usize;
            let mut corpus_files = 0usize;
            let mut term_df: BTreeMap<String, usize> = BTreeMap::new();
            for resp in responses {
                total += resp.total;
                corpus_files += resp.corpus_files;
                for (k, v) in resp.term_df {
                    *term_df.entry(k).or_insert(0) += v;
                }
                for h in resp.hits {
                    if seen.insert(h.path.clone()) {
                        merged.push(h);
                    }
                }
            }
            merged.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| b.matched.len().cmp(&a.matched.len()))
                    .then_with(|| b.mtime.cmp(&a.mtime))
                    .then_with(|| a.path.cmp(&b.path))
            });
            if limit > 0 && merged.len() > limit {
                merged.truncate(limit);
            }

            if json {
                for h in &merged {
                    if let Ok(line) = serde_json::to_string(h) {
                        println!("{line}");
                    }
                }
                let done = serde_json::json!({
                    "done": true,
                    "total": total,
                    "corpus_files": corpus_files,
                    "term_df": term_df,
                });
                println!("{done}");
            } else {
                for h in &merged {
                    println!("{}", h.path);
                }
            }
        }
        Commands::Watch {
            db,
            socket,
            exclude_from,
            exclude_hidden,
            compact_threshold,
            compact_cooldown_secs,
            max_delta_entries,
            liveness_poll_ms,
            parent_pid,
            quiet,
        } => {
            let sock = socket.unwrap_or_else(|| default_socket_path(&db));
            let mut excludes = ExcludeRules::with_defaults();
            excludes.exclude_hidden = exclude_hidden;
            if let Some(ref file) = exclude_from {
                let _ = excludes.load_exclude_from_file(file);
            }
            let options = WatchOptions {
                db_path: db,
                socket_path: sock,
                excludes,
                exclude_from,
                exclude_hidden,
                quiet,
                compact_threshold,
                compact_cooldown: Duration::from_secs(compact_cooldown_secs),
                max_delta_entries,
                liveness_poll: Duration::from_millis(liveness_poll_ms),
                parent_pid,
            };
            if let Err(e) = run_watch_daemon_with_options(options) {
                eprintln!("lightfind watch: {e}");
                std::process::exit(1);
            }
        }
        Commands::Stats { db, socket } => {
            let sock = socket.unwrap_or_else(|| default_socket_path(&db));
            if sock.exists()
                && let Ok(stats) = query_daemon_stats(&sock)
            {
                println!("{}", serde_json::to_string(&stats).unwrap());
                return;
            }
            match MmapDatabase::open(&db) {
                Ok(opened) => {
                    let h = opened.header();
                    let delta = DeltaLayer::load_for_database(&opened, DEFAULT_MAX_DELTA_ENTRIES);
                    let resp = StatsResponse {
                        db: db.display().to_string(),
                        live: false,
                        files: h.file_count,
                        folders: h.folder_count,
                        delta: delta.len(),
                        includes: opened.roots().to_vec(),
                    };
                    println!("{}", serde_json::to_string(&resp).unwrap());
                }
                Err(e) => {
                    eprintln!("lightfind stats: {e}");
                    std::process::exit(1);
                }
            }
        }
    }
}
