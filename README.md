# fastfind

`fastfind` is a standalone, zero-copy `mmap`-backed file-name search engine written in Rust.

## Why fastfind?

- **Minimal RSS**: Keeps the index immutable on disk (`FFDB0001`) and `mmap`s it instead of allocating millions of heap objects. Hot node records (12 bytes/entry) are separated from cold metadata (`size`, `mtime`, 16 bytes/entry).
- **Sub-millisecond search**: Uses a `RoaringBitmap` inverted index of collision-free 64-bit trigrams and 2-character CJK/Hangul bigrams sorted by posting count, intersecting rarest grams first.
- **Zero-cost cold start**: Opening an index is a single `mmap()` call with no deserialization.
- **NFC/NFD Hangul transparency**: Indexes normalized NFC lowercase keys while preserving exact on-disk paths, so macOS NFD filenames match NFC queries without regex fallbacks.
- **Volume sharding**: Search across multiple per-volume `.ffdb` shards in one query (`--db a.ffdb --db b.ffdb`).
- **Live watch daemon with LSM delta**: Watches folders via FSEvents (macOS) / inotify (Linux), recording live changes in a small in-memory delta + tombstone layer and compacting atomically when the delta reaches threshold.

## Benchmark (`fsearch-cli` vs `fastfind`)

### 1. Full 4-Volume Benchmark (`$HOME` + `/Volumes/SSD1` + `/Volumes/SSD2` + `/Volumes/HDD1`, 19,457,393 entries)

Measured on Apple M4 Max (16,985,358 files + 2,472,035 folders, identical hit counts across all queries):

| Metric | `fsearch-cli` (Before) | `fastfind` (After) | Improvement |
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

### 2. Single-Slot Benchmark (`/Volumes/SSD1/7`, 468,691 entries)

Measured on Apple M4 Max (410,513 files + 58,178 folders):

| Metric | `fsearch-cli` (Before) | `fastfind` (After) | Improvement |
|---|---|---|---|
| Indexing wall time | `9.73 s` | `3.95 s` | **2.5x faster** |
| Watch daemon idle RSS | `102 MB` | `7 MB` | **13.6x less RAM** |
| Watch daemon post-query RSS | `110 MB` | `9 MB` | **11.3x less RAM** |
| Cold search (`--no-daemon`) | `68.0–71.7 ms` | `6.3–7.1 ms` | **10.1x faster** |
| Cold search peak RSS | `98.5–99.6 MB` | `7.6–8.3 MB` | **12.0x less RAM** |
| Warm daemon search (incl. CLI spawn) | `11.2–11.9 ms` | `4.3–4.4 ms` | **2.7x faster** |

## Quickstart

```sh
cargo build --release

fastfind index --db home.ffdb --include "$HOME" --exclude-name node_modules --exclude-name .git
fastfind watch --db home.ffdb --quiet &
fastfind search --db home.ffdb --json --limit 100 -- "report ext:pdf;docx !draft"
fastfind search --db home.ffdb --db ssd1.ffdb --json -- "보안"
fastfind stats --db home.ffdb
```

## License

MIT
