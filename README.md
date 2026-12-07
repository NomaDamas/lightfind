# fastfind

`fastfind` is a standalone, zero-copy `mmap`-backed file-name search engine written in Rust.

## Why fastfind?

- **Minimal RSS**: Keeps the index immutable on disk and `mmap`s it instead of allocating millions of heap objects. Hot node records (12 bytes/entry) are separated from cold metadata (`size`, `mtime`).
- **Sub-millisecond search**: Uses a `RoaringBitmap` inverted index of 3-character trigrams and 2-character CJK/Hangul bigrams sorted by posting frequency, intersecting rarest grams first.
- **Zero-cost cold start**: Opening an index is a single `mmap()` call with no deserialization.
- **NFC/NFD Hangul transparency**: Indexes normalized NFC lowercase keys while preserving exact on-disk paths, so macOS NFD filenames match NFC queries without regex fallbacks.
- **Volume sharding**: Search across multiple per-volume `.ffdb` shards in one query (`--db a.ffdb --db b.ffdb`).
- **Live watch daemon with LSM delta**: Watches folders via FSEvents (macOS) / inotify (Linux), recording live changes in a small in-memory delta + tombstone layer without duplicating the main index.

## License

MIT
