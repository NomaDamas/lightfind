use serde_json::Value;
use std::fs;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::tempdir;
use unicode_normalization::UnicodeNormalization;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_lightfind")
}

fn parse_jsonl(stdout: &str) -> (Vec<Value>, Value) {
    let mut hits = Vec::new();
    let mut done = Value::Null;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed).unwrap();
        if val.get("done").and_then(Value::as_bool) == Some(true) {
            done = val;
        } else {
            hits.push(val);
        }
    }
    (hits, done)
}

#[test]
fn cli_idf_ranks_rare_and_multi_term_hits_with_hangul_nfd_and_noise_suppression() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("corpus");
    let finance = root.join("finance");
    let archive = root.join("archive");
    fs::create_dir_all(&finance).unwrap();
    fs::create_dir_all(&archive).unwrap();

    for i in 0..24 {
        fs::write(archive.join(format!("report-2026-{i:02}.txt")), "x").unwrap();
    }
    let nfd_target: String = "2026_벤더_에스크로_계약서.pdf".nfd().collect();
    fs::write(finance.join(&nfd_target), "x").unwrap();
    fs::write(finance.join("vendor-escrow-notes.md"), "x").unwrap();
    fs::write(finance.join("refund-policy.docx"), "x").unwrap();

    let db = dir.path().join("corpus.lfdb");
    let idx = Command::new(bin())
        .args(["index", "--db", db.to_str().unwrap(), "--include", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(idx.status.success(), "{}", String::from_utf8_lossy(&idx.stderr));

    let out = Command::new(bin())
        .args([
            "idf",
            "--db",
            db.to_str().unwrap(),
            "--no-daemon",
            "-f",
            "-n",
            "5",
            "--json",
            "--",
            "report",
            "2026",
            "에스크로",
            "계약서",
            "없는단어",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (hits, done) = parse_jsonl(&String::from_utf8_lossy(&out.stdout));

    assert!(!hits.is_empty(), "expected hits");
    assert!(hits.len() <= 5);
    assert_eq!(
        hits[0]["name"].as_str().unwrap().nfc().collect::<String>(),
        "2026_벤더_에스크로_계약서.pdf"
    );
    let matched: Vec<&str> = hits[0]["matched"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(matched.contains(&"에스크로"), "matched={matched:?}");
    assert!(matched.contains(&"계약서"), "matched={matched:?}");
    assert!(hits[0]["score"].as_f64().unwrap() > 0.0);

    assert_eq!(done["done"].as_bool(), Some(true));
    assert!(done["corpus_files"].as_u64().unwrap() >= 27);
    let term_df = done["term_df"].as_object().unwrap();
    assert_eq!(term_df["에스크로"].as_u64(), Some(1));
    assert_eq!(term_df["계약서"].as_u64(), Some(1));
    assert_eq!(term_df["없는단어"].as_u64(), Some(0));
    assert_eq!(term_df["report"].as_u64(), Some(24));

    let scoped = Command::new(bin())
        .args([
            "idf",
            "--db",
            db.to_str().unwrap(),
            "--no-daemon",
            "-f",
            "--scope",
            finance.to_str().unwrap(),
            "--json",
            "--",
            "escrow",
            "refund",
        ])
        .output()
        .unwrap();
    assert!(scoped.status.success());
    let (scoped_hits, _) = parse_jsonl(&String::from_utf8_lossy(&scoped.stdout));
    assert_eq!(scoped_hits.len(), 2);
    assert!(scoped_hits
        .iter()
        .all(|h| h["path"].as_str().unwrap().contains("finance")));
}

#[test]
fn cli_idf_works_through_watch_daemon_and_reflects_delta() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("live");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("baseline-doc.txt"), "init").unwrap();

    let db = dir.path().join("live.lfdb");
    let sock = dir.path().join("live.sock");

    let idx = Command::new(bin())
        .args(["index", "--db", db.to_str().unwrap(), "--include", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(idx.status.success());

    let mut child = Command::new(bin())
        .args([
            "watch",
            "--db",
            db.to_str().unwrap(),
            "--socket",
            sock.to_str().unwrap(),
            "--quiet",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(sock.exists(), "daemon socket did not appear");

    fs::write(root.join("fresh-escrow-addendum.pdf"), "new").unwrap();

    let mut found_fresh = false;
    let poll_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < poll_deadline {
        let out = Command::new(bin())
            .args([
                "idf",
                "--db",
                db.to_str().unwrap(),
                "--socket",
                sock.to_str().unwrap(),
                "-f",
                "--json",
                "--",
                "escrow",
                "addendum",
            ])
            .output()
            .unwrap();
        if out.status.success() {
            let (hits, _) = parse_jsonl(&String::from_utf8_lossy(&out.stdout));
            if hits
                .iter()
                .any(|h| h["name"].as_str() == Some("fresh-escrow-addendum.pdf"))
            {
                found_fresh = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let _ = child.kill();
    let _ = child.wait();
    assert!(found_fresh, "daemon idf search did not return newly created file");
}
