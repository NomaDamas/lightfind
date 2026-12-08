# lightfind

`lightfind` (light-speed + lightweight find) is a standalone, cross-platform (macOS, Windows, Linux), zero-copy `mmap`-backed file-name search engine written in Rust.

## Why lightfind?

- **Minimal RSS**: Keeps the index immutable on disk (`LFDB0001`) and `mmap`s it instead of allocating millions of heap objects. Hot node records (12 bytes/entry) are separated from cold metadata (`size`, `mtime`, 16 bytes/entry).
- **Sub-millisecond search**: Uses a `RoaringBitmap` inverted index of collision-free 64-bit trigrams and 2-character CJK/Hangul bigrams sorted by posting count, intersecting rarest grams first.
- **Zero-cost cold start**: Opening an index is a single `mmap()` call with no deserialization.
- **Cross-platform**: Works natively on macOS (FSEvents + Unix socket), Linux (inotify + Unix socket), and Windows (ReadDirectoryChangesW + loopback TCP socket, verbatim `\\?\` stripping, reparse-point loop prevention, and Windows hidden/system exclusions).
- **NFC/NFD Hangul transparency**: Indexes normalized NFC lowercase keys while preserving exact on-disk paths, so macOS NFD filenames match NFC queries without regex fallbacks.
- **Volume sharding**: Search across multiple per-volume `.lfdb` shards in one query (`--db a.lfdb --db b.lfdb`).
- **Live watch daemon with LSM delta**: Records live create/modify/delete events in a small in-memory delta + tombstone layer and auto-compacts atomically via `.tmp` + `rename`.

## Benchmarks

### 1. macOS — `fsearch-cli` vs `lightfind` (4 Full Volumes: `$HOME` + `SSD1` + `SSD2` + `HDD1`, 19,457,393 entries)

Measured on Apple M4 Max (16,985,358 files + 2,472,035 folders, identical hit counts across all queries):

| Metric | `fsearch-cli` (Before) | `lightfind` (After) | Improvement |
|---|---|---|---|
| Full indexing time | `417.70 s` | `150.14 s` | **2.8x faster** |
| DB disk size | `963 MB` | `1.7 GB` | +740 MB (inverted index) |
| Watch daemon idle RSS | `3,858 MB` | `8 MB` | **482x less RAM** |
| Watch daemon post-query RSS | `6,973 MB` | `25 MB` | **279x less RAM** |
| Cold search (`fs-service`, 38 hits) | `2,666.7 ms` / `3,851 MB` RSS | `8.5 ms` / `14.7 MB` RSS | **314x faster / 262x less RAM** |
| Cold search (`보안`, 29 hits) | `2,850.6 ms` / `4,456 MB` RSS | `6.7 ms` / `9.8 MB` RSS | **425x faster / 455x less RAM** |
| Cold search (`zzz_nonexistent_xyz`, 0 hits) | `2,509.1 ms` / `3,851 MB` RSS | `6.9 ms` / `8.0 MB` RSS | **364x faster / 481x less RAM** |
| Warm daemon search (`fs-service`, 38 hits) | `108.0 ms` | `4.8 ms` | **22.5x faster** |
| Warm daemon search (`보안`, 29 hits) | `441.1 ms` | `4.0 ms` | **110x faster** |
| Warm daemon search (`zzz_nonexistent_xyz`, 0 hits) | `75.9 ms` | `3.8 ms` | **20x faster** |

### 2. Windows 11 — `Everything 1.4.1.1032` (`es.exe`) vs `lightfind.exe` (100,546 entries)

Measured on Windows x64 (`DESKTOP-LNC6SH0`, 100,045 files + 501 folders, 100% exact path-set parity across all queries):

| Metric | `Everything` + `es.exe` | `lightfind.exe` | Comparison |
|---|---|---|---|
| Accuracy parity | 100% baseline | **100% exact path match** (`8/8`, `12/12`, `25/25`, `0/0`) | Exact match |
| Indexing time | `0.55 s` (in-memory) | `1.84 s` (scan + inverted index + `6.88 MB` `.lfdb`) | +1.29 s |
| Daemon idle RAM (WorkingSet) | `23.78 MB` | **`5.21 MB`** | **4.6x less RAM** |
| Daemon post-query RAM (WorkingSet) | `23.86 MB` | **`5.98 MB`** | **4.0x less RAM** |
| Search (`needle_exact_alpha`, 8 hits) | `51.6 ms` | **`12.0 ms`** daemon / **`9.8 ms`** cold | **4.3x–5.3x faster** |
| Search (`quarterly_budget`, 12 hits) | `50.4 ms` | **`11.8 ms`** daemon / **`9.5 ms`** cold | **4.3x–5.3x faster** |
| Search (`보안계획서`, 25 hits) | `52.1 ms` | **`12.1 ms`** daemon / **`10.3 ms`** cold | **4.3x–5.1x faster** |
| Search (`zzz_nonexistent_xyz`, 0 hits) | `50.0 ms` | **`11.3 ms`** daemon / **`9.8 ms`** cold | **4.4x–5.1x faster** |

### 3. Linux — Ubuntu 24.04 x86_64 NVMe (`gpu01`, 338,729 entries)

Measured on Linux 7.0 (`/usr` + `/opt` + `/etc` + `/var/lib` + `/home_local`, 305,387 files + 33,342 folders):

| Metric | `lightfind` (Linux NVMe) |
|---|---|
| Full indexing time | `0.72 s` (scan `0.26 s` + save `0.43 s`, `24 MB` `.lfdb`) |
| Cold search (`--no-daemon`) | `8.2 – 8.9 ms` (peak RSS `6.0 – 20.6 MB`) |
| Warm daemon search (`inotify` + Unix socket) | `9.2 – 10.6 ms` |
| `cargo test` (11 unit + 2 live `inotify` E2E) | 13/13 passed (`0.05 s`) |

### 4. Cloud & Network Drives — Cold Index vs Directory-Mtime Incremental Refresh (7 Real Cloud Mounts, 214,355 entries, Zero Hydration)

Measured read-only on macOS across iCloud Drive, 3 Google Drive mounts, 2 OneDrive mounts, and Dropbox (`--concurrency 4`, `readdir` + `symlink_metadata` only — never opens/hydrates evicted cloud files):

| Cloud Mount | Entries (Files / Folders) | Cold Index | Incremental Refresh (`lightfind refresh`) | Speedup | DB Size |
|---|---|---|---|---|---|
| `OneDrive-경희대학교` | 211,692 / 1,789 | `3.19 s` | **`52.0 ms`** (`1,789/1,789` dirs reused, `0` file stats) | **61.3x faster** | `14 MB` |
| `GoogleDrive (gmail)` | 465 / 90 | `0.20 s` | **`0.51 ms`** (`90/90` dirs reused) | **392x faster** | `270 KB` |
| `GoogleDrive (edai)` | 117 / 98 | `0.13 s` | **`0.37 ms`** (`98/98` dirs reused) | **351x faster** | `49 KB` |
| `GoogleDrive (markr)` | 66 / 13 | `0.13 s` | **`0.22 ms`** (`13/13` dirs reused) | **591x faster** | `68 KB` |
| `iCloud Drive` | 18 / 3 | `0.52 s` | **`0.13 ms`** (`3/3` dirs reused) | **4,000x faster** | `18 KB` |
| **Multi-shard cold search (all 7 `.lfdb`)** | 214,355 total | — | **`7.1 – 11.2 ms`** (`7.6 – 8.1 MB` peak RSS) | — | — |

## Quickstart

```sh
cargo build --release

lightfind index --db home.lfdb --include "$HOME" --exclude-name node_modules --exclude-name .git
lightfind refresh --db home.lfdb --concurrency 4
lightfind watch --db home.lfdb --quiet &
lightfind search --db home.lfdb --json --limit 100 -- "report ext:pdf;docx !draft"
lightfind search --db home.lfdb --db ssd1.lfdb --db onedrive.lfdb --json -- "보안"
lightfind stats --db home.lfdb
```

## License

MIT
