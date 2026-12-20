# lightfind

- Do not write code comments (`//`, `/* */`, `#`, docblocks, inline explanations, or `TODO` notes), except compiler/safety directives (`// SAFETY:` for `unsafe`, `#[allow(...)]`).
- Never add a global wall-clock timeout to indexing, refresh, or compaction operations; large disks and external volumes legitimately take longer than fixed 10–30 minute limits, and killing a build mid-flight leaves orphaned staging directories. Keep bounded timeouts only for interactive queries (`search`, `idf`, `stats`).
- Work on feature branches from `main` and open PRs.
- Run `cargo test` and `cargo clippy --all-targets` before pushing.
