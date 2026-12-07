# fastfind

`fastfind` is a standalone, zero-copy `mmap`-backed file-name search engine written in Rust.

## Why fastfind?

- **Minimal RSS**: Keeps the index immutable on disk (`FFDB0001`) and `mmap`s it instead of allocating millions of heap objects. Hot node records (12 bytes/entry) are separated from cold metadata (`size`, `mtime`, 16 bytes/entry).
- **Sub-millisecond search**: Uses a `RoaringBitmap` inverted index of collision-free 64-bit trigrams and 2-character CJK/Hangul bigrams sorted by posting count, intersecting rarest grams first.
- **Zero-cost cold start**: Opening an index is a single `mmap()` call with no deserialization.
- **NFC/NFD Hangul transparency**: Indexes normalized NFC lowercase keys while preserving exact on-disk paths, so macOS NFD filenames match NFC queries without regex fallbacks.
- **Volume sharding**: Search across multiple per-volume `.ffdb` shards in one query (`--db a.ffdb --db b.ffdb`).
- **Live watch daemon with LSM delta**: Watches folders via FSEvents (macOS) / inotify (Linux), recording live changes in a small in-memory delta + tombstone layer and compacting atomically when the delta reaches threshold.

## Benchmark (`fsearch-cli` vs `fastfind`, 468,691 real entries)

Measured on Apple M4 Max against `/Volumes/SSD1/7` (410,513 files + 58,178 folders):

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
