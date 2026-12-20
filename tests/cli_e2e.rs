use std::fs;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::tempdir;
use unicode_normalization::UnicodeNormalization;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_lightfind")
}

#[test]
fn cli_indexes_searches_multi_shard_and_handles_hangul_nfd_and_excludes() {
    let dir = tempdir().unwrap();
    let vol1 = dir.path().join("vol1");
    let vol2 = dir.path().join("vol2");
    fs::create_dir_all(vol1.join("docs")).unwrap();
    fs::create_dir_all(vol1.join("node_modules")).unwrap();
    fs::create_dir_all(vol2.join("archive")).unwrap();

    let nfd_file: String = "보안계획서.pdf".nfd().collect();
    fs::write(vol1.join("docs").join(&nfd_file), "hello").unwrap();
    fs::write(vol1.join("docs").join("quarterly-report.docx"), "0123456789").unwrap();
    fs::write(vol1.join("node_modules").join("report-ignored.js"), "x").unwrap();
    fs::write(vol2.join("archive").join("external-report.pdf"), "external").unwrap();

    let exclude_file = dir.path().join("excludes.txt");
    fs::write(&exclude_file, "node_modules\n").unwrap();

    let db1 = dir.path().join("vol1.lfdb");
    let db2 = dir.path().join("vol2.lfdb");

    let out1 = Command::new(bin())
        .args([
            "index",
            "--db",
            db1.to_str().unwrap(),
            "--include",
            vol1.to_str().unwrap(),
            "--exclude-from",
            exclude_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out1.status.success(), "{}", String::from_utf8_lossy(&out1.stderr));

    let out2 = Command::new(bin())
        .args([
            "index",
            "--db",
            db2.to_str().unwrap(),
            "--include",
            vol2.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));

    let hangul_search = Command::new(bin())
        .args(["search", "--db", db1.to_str().unwrap(), "--json", "--", "보안"])
        .output()
        .unwrap();
    assert!(hangul_search.status.success());
    let stdout = String::from_utf8_lossy(&hangul_search.stdout);
    assert!(stdout.contains(&nfd_file), "stdout={stdout}");

    let choseong_search = Command::new(bin())
        .args(["search", "--db", db1.to_str().unwrap(), "--json", "--", "ㅂㅇㄱㅎ"])
        .output()
        .unwrap();
    assert!(choseong_search.status.success());
    let ch_out = String::from_utf8_lossy(&choseong_search.stdout);
    assert!(ch_out.contains(&nfd_file), "choseong={ch_out}");

    let multi_search = Command::new(bin())
        .args([
            "search",
            "--db",
            db1.to_str().unwrap(),
            "--db",
            db2.to_str().unwrap(),
            "--json",
            "--",
            "report",
        ])
        .output()
        .unwrap();
    assert!(multi_search.status.success());
    let multi_out = String::from_utf8_lossy(&multi_search.stdout);
    assert!(multi_out.contains("quarterly-report.docx"), "multi={multi_out}");
    assert!(multi_out.contains("external-report.pdf"), "multi={multi_out}");
    assert!(!multi_out.contains("report-ignored.js"), "multi={multi_out}");
}

#[test]
fn watch_daemon_reflects_live_create_and_delete_via_lsm_delta() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("live");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("initial-alpha.txt"), "init").unwrap();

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

    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "daemon socket did not appear");

    let stats = Command::new(bin())
        .args(["stats", "--db", db.to_str().unwrap(), "--socket", sock.to_str().unwrap()])
        .output()
        .unwrap();
    let stats_str = String::from_utf8_lossy(&stats.stdout);
    assert!(stats_str.contains("\"live\":true"), "stats={stats_str}");

    let created = root.join("created-bravo.txt");
    fs::write(&created, "live").unwrap();
    fs::remove_file(root.join("initial-alpha.txt")).unwrap();

    let mut found_created = false;
    let mut removed_initial = false;
    let event_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < event_deadline && !(found_created && removed_initial) {
        let s1 = Command::new(bin())
            .args([
                "search",
                "--db",
                db.to_str().unwrap(),
                "--socket",
                sock.to_str().unwrap(),
                "--",
                "bravo",
            ])
            .output()
            .unwrap();
        found_created = String::from_utf8_lossy(&s1.stdout).contains("created-bravo.txt");

        let s2 = Command::new(bin())
            .args([
                "search",
                "--db",
                db.to_str().unwrap(),
                "--socket",
                sock.to_str().unwrap(),
                "--",
                "alpha",
            ])
            .output()
            .unwrap();
        removed_initial = !String::from_utf8_lossy(&s2.stdout).contains("initial-alpha.txt");

        if !(found_created && removed_initial) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    let _ = child.kill();
    let _ = child.wait();

    assert!(found_created, "live created file was not observed in watch delta");
    assert!(removed_initial, "live deleted file was not tombstoned in watch delta");
}

#[test]
fn cli_refresh_incrementally_updates_mutated_folders_and_indexes_icloud_stubs() {
    let dir = tempdir().unwrap();
    let cloud = dir.path().join("CloudDrive");
    let stable = cloud.join("Stable");
    let changing = cloud.join("Changing");
    fs::create_dir_all(&stable).unwrap();
    fs::create_dir_all(&changing).unwrap();
    fs::write(stable.join(".Quarterly Plan.pdf.icloud"), "stub").unwrap();
    fs::write(changing.join("old-draft.txt"), "old").unwrap();

    let db = dir.path().join("cloud.lfdb");
    let idx = Command::new(bin())
        .args([
            "index",
            "--db",
            db.to_str().unwrap(),
            "--include",
            cloud.to_str().unwrap(),
            "--concurrency",
            "4",
        ])
        .output()
        .unwrap();
    assert!(idx.status.success());

    let stub_search = Command::new(bin())
        .args(["search", "--db", db.to_str().unwrap(), "--json", "--", "Quarterly ext:pdf"])
        .output()
        .unwrap();
    assert!(stub_search.status.success());
    let stub_out = String::from_utf8_lossy(&stub_search.stdout);
    assert!(stub_out.contains(".Quarterly Plan.pdf.icloud"), "stub={stub_out}");

    let noop = Command::new(bin())
        .args(["refresh", "--db", db.to_str().unwrap(), "--concurrency", "4", "--json"])
        .output()
        .unwrap();
    assert!(noop.status.success());
    let noop_out = String::from_utf8_lossy(&noop.stdout);
    assert!(noop_out.contains("\"rewritten\":false"), "noop={noop_out}");

    std::thread::sleep(Duration::from_millis(1100));
    fs::write(changing.join("new-cloud-file.docx"), "new").unwrap();
    fs::remove_file(changing.join("old-draft.txt")).unwrap();

    let inc = Command::new(bin())
        .args(["refresh", "--db", db.to_str().unwrap(), "--concurrency", "4", "--json"])
        .output()
        .unwrap();
    assert!(inc.status.success());
    let inc_out = String::from_utf8_lossy(&inc.stdout);
    assert!(inc_out.contains("\"rewritten\":true"), "inc={inc_out}");
    assert!(inc_out.contains("\"rescanned_dirs\":1"), "inc={inc_out}");

    let found_new = Command::new(bin())
        .args(["search", "--db", db.to_str().unwrap(), "--", "new-cloud-file"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&found_new.stdout).contains("new-cloud-file.docx"));
}

#[test]
fn live_watch_and_cli_rank_meaningful_files_above_random_and_cache_noise() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("workspace");
    let caches = root.join("Caches");
    let docs = root.join("docs");
    let external = root.join("external_archive");
    fs::create_dir_all(&caches).unwrap();
    fs::create_dir_all(&docs).unwrap();
    fs::create_dir_all(&external).unwrap();

    for i in 0..30 {
        fs::write(caches.join(format!("app_cache_{i}.json")), "{}").unwrap();
    }
    fs::write(docs.join("sdfegdsappefasdx.json"), "{}").unwrap();
    fs::write(external.join("apple.pdf"), "content").unwrap();

    let db = dir.path().join("rank-live.lfdb");
    let sock = dir.path().join("rank-live.sock");

    let idx = Command::new(bin())
        .args([
            "index",
            "--db",
            db.to_str().unwrap(),
            "--include",
            root.to_str().unwrap(),
            "--no-default-excludes",
        ])
        .output()
        .unwrap();
    assert!(idx.status.success(), "{}", String::from_utf8_lossy(&idx.stderr));

    let cold = Command::new(bin())
        .args(["search", "--db", db.to_str().unwrap(), "--limit", "5", "--", "app"])
        .output()
        .unwrap();
    assert!(cold.status.success());
    let cold_lines: Vec<String> = String::from_utf8_lossy(&cold.stdout)
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(cold_lines.len(), 5);
    assert!(cold_lines[0].ends_with("apple.pdf"), "cold={cold_lines:?}");
    let random_pos = cold_lines
        .iter()
        .position(|line| line.ends_with("sdfegdsappefasdx.json"))
        .unwrap_or(usize::MAX);
    let first_cache_pos = cold_lines
        .iter()
        .position(|line| line.contains("app_cache_"))
        .unwrap_or(usize::MAX);
    assert!(
        random_pos < first_cache_pos,
        "expected random user file above cache noise: cold={cold_lines:?}"
    );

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

    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "daemon socket did not appear");

    fs::write(docs.join("app.md"), "exact match").unwrap();

    let mut exact_promoted = false;
    let event_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < event_deadline && !exact_promoted {
        let live = Command::new(bin())
            .args([
                "search",
                "--db",
                db.to_str().unwrap(),
                "--socket",
                sock.to_str().unwrap(),
                "--limit",
                "5",
                "--",
                "app",
            ])
            .output()
            .unwrap();
        let lines: Vec<String> = String::from_utf8_lossy(&live.stdout)
            .lines()
            .map(String::from)
            .collect();
        if lines.len() >= 2 && lines[0].ends_with("app.md") && lines[1].ends_with("apple.pdf") {
            exact_promoted = true;
        } else {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    let _ = child.kill();
    let _ = child.wait();

    assert!(exact_promoted, "live exact match app.md was not promoted above apple.pdf");
}

#[test]
fn cli_supports_multilingual_space_insensitive_and_multiterm_proximity_ranking() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("multi");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("짜장면_탕수육.pdf"), "1").unwrap();
    fs::write(root.join("탕수육_2026_메뉴_정리_짜장면.pdf"), "2").unwrap();
    fs::write(root.join("탕수육김치짜장면.pdf"), "3").unwrap();
    fs::write(root.join("탕수육 짜장면.pdf"), "4").unwrap();
    fs::write(root.join("ラーメン_メニュー.pdf"), "5").unwrap();
    fs::write(root.join("北京年度报告.pdf"), "6").unwrap();

    let db = dir.path().join("multi.lfdb");
    let idx = Command::new(bin())
        .args(["index", "--db", db.to_str().unwrap(), "--include", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(idx.status.success(), "{}", String::from_utf8_lossy(&idx.stderr));

    let q1 = Command::new(bin())
        .args(["search", "--db", db.to_str().unwrap(), "--", "탕수육", "짜장면"])
        .output()
        .unwrap();
    let lines1: Vec<String> = String::from_utf8_lossy(&q1.stdout).lines().map(String::from).collect();
    assert_eq!(lines1.len(), 4, "lines1={lines1:?}");
    assert!(lines1[0].ends_with("탕수육 짜장면.pdf"));
    assert!(lines1[1].ends_with("탕수육김치짜장면.pdf"));
    assert!(lines1[2].ends_with("탕수육_2026_메뉴_정리_짜장면.pdf"));
    assert!(lines1[3].ends_with("짜장면_탕수육.pdf"));

    let q2 = Command::new(bin())
        .args(["search", "--db", db.to_str().unwrap(), "--", "탕수육짜장면"])
        .output()
        .unwrap();
    let out2 = String::from_utf8_lossy(&q2.stdout);
    assert!(out2.contains("탕수육 짜장면.pdf"), "out2={out2}");

    let q3 = Command::new(bin())
        .args(["search", "--db", db.to_str().unwrap(), "--", "らーめん"])
        .output()
        .unwrap();
    let out3 = String::from_utf8_lossy(&q3.stdout);
    assert!(out3.contains("ラーメン_メニュー.pdf"), "out3={out3}");

    let q4 = Command::new(bin())
        .args(["search", "--db", db.to_str().unwrap(), "--", "北京", "报告"])
        .output()
        .unwrap();
    let out4 = String::from_utf8_lossy(&q4.stdout);
    assert!(out4.contains("北京年度报告.pdf"), "out4={out4}");
}

#[test]
fn watch_compacts_out_of_process_clears_delta_and_enforces_cooldown() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("watched");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("seed.txt"), "seed").unwrap();

    let db = dir.path().join("compact.lfdb");
    let sock = dir.path().join("compact.sock");
    let excludes = dir.path().join("excludes.txt");
    fs::write(&excludes, "ignored_dir\n").unwrap();

    let idx = Command::new(bin())
        .args([
            "index",
            "--db",
            db.to_str().unwrap(),
            "--include",
            root.to_str().unwrap(),
            "--exclude-from",
            excludes.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(idx.status.success(), "{}", String::from_utf8_lossy(&idx.stderr));

    let mut child = Command::new(bin())
        .args([
            "watch",
            "--db",
            db.to_str().unwrap(),
            "--socket",
            sock.to_str().unwrap(),
            "--exclude-from",
            excludes.to_str().unwrap(),
            "--compact-threshold",
            "4",
            "--compact-cooldown-secs",
            "60",
            "--quiet",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "daemon socket did not appear");

    fs::create_dir_all(root.join("ignored_dir")).unwrap();
    for i in 0..6 {
        fs::write(root.join("ignored_dir").join(format!("skip-{i}.txt")), "x").unwrap();
    }
    std::thread::sleep(Duration::from_millis(400));
    let stats_ignored = Command::new(bin())
        .args(["stats", "--db", db.to_str().unwrap(), "--socket", sock.to_str().unwrap()])
        .output()
        .unwrap();
    let stats_ignored_json: serde_json::Value = serde_json::from_slice(&stats_ignored.stdout).unwrap();
    assert_eq!(stats_ignored_json["delta"].as_u64(), Some(0), "stats={stats_ignored_json}");

    std::thread::sleep(Duration::from_millis(1100));
    for i in 0..6 {
        fs::write(root.join(format!("wave1-{i}.txt")), "w1").unwrap();
    }

    let mut compacted = false;
    let mut files_after_wave1 = 0u64;
    let compact_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < compact_deadline {
        let st = Command::new(bin())
            .args(["stats", "--db", db.to_str().unwrap(), "--socket", sock.to_str().unwrap()])
            .output()
            .unwrap();
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&st.stdout)
            && v["files"].as_u64().unwrap_or(0) >= 7
            && v["delta"].as_u64().unwrap_or(99) < 4
        {
            files_after_wave1 = v["files"].as_u64().unwrap_or(0);
            compacted = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(compacted, "out-of-process compaction did not update db and drain delta");

    std::thread::sleep(Duration::from_millis(1100));
    for i in 0..6 {
        fs::write(root.join(format!("wave2-{i}.txt")), "w2").unwrap();
    }
    let mut wave2_in_delta = false;
    let wave2_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wave2_deadline {
        let st = Command::new(bin())
            .args(["stats", "--db", db.to_str().unwrap(), "--socket", sock.to_str().unwrap()])
            .output()
            .unwrap();
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&st.stdout)
            && v["delta"].as_u64().unwrap_or(0) >= 6
        {
            wave2_in_delta = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(wave2_in_delta, "wave2 should stay in delta during cooldown");
    std::thread::sleep(Duration::from_millis(600));
    let st_after = Command::new(bin())
        .args(["stats", "--db", db.to_str().unwrap(), "--socket", sock.to_str().unwrap()])
        .output()
        .unwrap();
    let v_after: serde_json::Value = serde_json::from_slice(&st_after.stdout).unwrap();
    assert_eq!(
        v_after["files"].as_u64(),
        Some(files_after_wave1),
        "cooldown should prevent immediate second compaction: {v_after}"
    );
    assert!(
        v_after["delta"].as_u64().unwrap_or(0) >= 6,
        "cooldown should keep wave2 in delta: {v_after}"
    );

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn watch_self_exits_when_db_is_removed() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("orphan-check");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("a.txt"), "a").unwrap();

    let db = dir.path().join("orphan.lfdb");
    let sock = dir.path().join("orphan.sock");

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
            "--liveness-poll-ms",
            "100",
            "--quiet",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "daemon socket did not appear");

    fs::remove_file(&db).unwrap();

    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let mut exited = false;
    while Instant::now() < exit_deadline {
        if child.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !exited {
        let _ = child.kill();
    }
    let _ = child.wait();
    assert!(exited, "watch daemon did not self-exit after db removal");
}

#[test]
fn watch_self_exits_when_socket_is_removed_or_parent_dies() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("sock-parent");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("a.txt"), "a").unwrap();

    let db = dir.path().join("sp.lfdb");
    let sock1 = dir.path().join("sp1.sock");

    let idx = Command::new(bin())
        .args(["index", "--db", db.to_str().unwrap(), "--include", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(idx.status.success());

    let mut child1 = Command::new(bin())
        .args([
            "watch",
            "--db",
            db.to_str().unwrap(),
            "--socket",
            sock1.to_str().unwrap(),
            "--liveness-poll-ms",
            "100",
            "--quiet",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock1.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock1.exists(), "daemon socket did not appear");
    fs::remove_file(&sock1).unwrap();

    let mut exited1 = false;
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < exit_deadline {
        if child1.try_wait().unwrap().is_some() {
            exited1 = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !exited1 {
        let _ = child1.kill();
    }
    let _ = child1.wait();
    assert!(exited1, "watch daemon did not self-exit after socket removal");

    let mut short_parent = Command::new(bin())
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let dead_pid = short_parent.id();
    let _ = short_parent.wait();

    let sock2 = dir.path().join("sp2.sock");
    let mut child2 = Command::new(bin())
        .args([
            "watch",
            "--db",
            db.to_str().unwrap(),
            "--socket",
            sock2.to_str().unwrap(),
            "--liveness-poll-ms",
            "100",
            "--parent-pid",
            &dead_pid.to_string(),
            "--quiet",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let mut exited2 = false;
    let exit_deadline2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < exit_deadline2 {
        if child2.try_wait().unwrap().is_some() {
            exited2 = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !exited2 {
        let _ = child2.kill();
    }
    let _ = child2.wait();
    assert!(exited2, "watch daemon did not self-exit when parent pid was gone");
}

#[test]
fn cli_index_reuses_existing_db_incrementally_and_refresh_supports_root_updates() {
    let dir = tempdir().unwrap();
    let drive = dir.path().join("drive");
    let sub_a = drive.join("sub_a");
    let sub_b = drive.join("sub_b");
    fs::create_dir_all(&sub_a).unwrap();
    fs::create_dir_all(&sub_b).unwrap();
    fs::write(sub_a.join("alpha-memo.md"), "a").unwrap();
    fs::write(sub_b.join("beta-plan.pdf"), "b").unwrap();

    let db = dir.path().join("inc-roots.lfdb");

    let first = Command::new(bin())
        .args([
            "index",
            "--db",
            db.to_str().unwrap(),
            "--include",
            sub_a.to_str().unwrap(),
            "--memory-budget-mb",
            "16",
        ])
        .output()
        .unwrap();
    assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));

    let second = Command::new(bin())
        .args([
            "index",
            "--db",
            db.to_str().unwrap(),
            "--include",
            sub_a.to_str().unwrap(),
            "--memory-budget-mb",
            "16",
        ])
        .output()
        .unwrap();
    assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
    let second_out = String::from_utf8_lossy(&second.stdout);
    assert!(second_out.contains("rewritten=false"), "second={second_out}");

    let expanded = Command::new(bin())
        .args([
            "refresh",
            "--db",
            db.to_str().unwrap(),
            "--include",
            drive.to_str().unwrap(),
            "--memory-budget-mb",
            "16",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(expanded.status.success(), "{}", String::from_utf8_lossy(&expanded.stderr));
    let expanded_json: serde_json::Value = serde_json::from_slice(&expanded.stdout).unwrap();
    assert_eq!(expanded_json["rewritten"].as_bool(), Some(true));
    assert!(expanded_json["reused_dirs"].as_u64().unwrap_or(0) >= 1, "expanded={expanded_json}");
    assert_eq!(expanded_json["reused_files"].as_u64(), Some(1), "expanded={expanded_json}");
    assert_eq!(expanded_json["files"].as_u64(), Some(2), "expanded={expanded_json}");

    let search = Command::new(bin())
        .args(["search", "--db", db.to_str().unwrap(), "--", "beta-plan"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&search.stdout).contains("beta-plan.pdf"));
}

#[test]
fn watch_persists_delta_across_restart_and_cli_no_daemon_reads_persisted_delta() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("durable");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("keep-base.txt"), "keep").unwrap();
    fs::write(root.join("delete-me.txt"), "gone").unwrap();

    let db = dir.path().join("durable.lfdb");
    let delta_file = dir.path().join("durable.lfdelta");
    let sock = dir.path().join("durable.sock");

    let idx = Command::new(bin())
        .args(["index", "--db", db.to_str().unwrap(), "--include", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(idx.status.success(), "{}", String::from_utf8_lossy(&idx.stderr));

    let mut child1 = Command::new(bin())
        .args([
            "watch",
            "--db",
            db.to_str().unwrap(),
            "--socket",
            sock.to_str().unwrap(),
            "--compact-threshold",
            "0",
            "--quiet",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "daemon socket did not appear");

    fs::write(root.join("live-persisted-report.pdf"), "new").unwrap();
    fs::remove_file(root.join("delete-me.txt")).unwrap();

    let flush_deadline = Instant::now() + Duration::from_secs(8);
    let mut persisted = false;
    while Instant::now() < flush_deadline {
        if delta_file.exists() {
            let content = fs::read_to_string(&delta_file).unwrap_or_default();
            if content.contains("live-persisted-report.pdf") && content.contains("delete-me.txt") {
                persisted = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child1.kill();
    let _ = child1.wait();
    let _ = fs::remove_file(&sock);
    assert!(persisted, "watch daemon did not persist delta mutations to .lfdelta");

    let cold_search_new = Command::new(bin())
        .args(["search", "--db", db.to_str().unwrap(), "--no-daemon", "--", "live-persisted-report"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&cold_search_new.stdout).contains("live-persisted-report.pdf"),
        "stdout={}",
        String::from_utf8_lossy(&cold_search_new.stdout)
    );

    let cold_search_del = Command::new(bin())
        .args(["search", "--db", db.to_str().unwrap(), "--no-daemon", "--", "delete-me"])
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&cold_search_del.stdout).contains("delete-me.txt"),
        "stdout={}",
        String::from_utf8_lossy(&cold_search_del.stdout)
    );

    let cold_idf = Command::new(bin())
        .args(["idf", "--db", db.to_str().unwrap(), "--no-daemon", "--json", "--", "persisted", "report"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&cold_idf.stdout).contains("live-persisted-report.pdf"),
        "idf={}",
        String::from_utf8_lossy(&cold_idf.stdout)
    );

    let cold_stats = Command::new(bin())
        .args(["stats", "--db", db.to_str().unwrap(), "--socket", sock.to_str().unwrap()])
        .output()
        .unwrap();
    let cold_stats_json: serde_json::Value = serde_json::from_slice(&cold_stats.stdout).unwrap();
    assert_eq!(cold_stats_json["live"].as_bool(), Some(false));
    assert!(cold_stats_json["delta"].as_u64().unwrap_or(0) >= 2, "stats={cold_stats_json}");

    let mut child2 = Command::new(bin())
        .args([
            "watch",
            "--db",
            db.to_str().unwrap(),
            "--socket",
            sock.to_str().unwrap(),
            "--compact-threshold",
            "0",
            "--quiet",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline2 = Instant::now() + Duration::from_secs(5);
    while !sock.exists() && Instant::now() < deadline2 {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "restarted daemon socket did not appear");

    let live_stats = Command::new(bin())
        .args(["stats", "--db", db.to_str().unwrap(), "--socket", sock.to_str().unwrap()])
        .output()
        .unwrap();
    let live_stats_json: serde_json::Value = serde_json::from_slice(&live_stats.stdout).unwrap();
    assert_eq!(live_stats_json["live"].as_bool(), Some(true));
    assert!(live_stats_json["delta"].as_u64().unwrap_or(0) >= 2, "live_stats={live_stats_json}");

    let live_search = Command::new(bin())
        .args(["search", "--db", db.to_str().unwrap(), "--socket", sock.to_str().unwrap(), "--", "live-persisted-report"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&live_search.stdout).contains("live-persisted-report.pdf"));

    let _ = child2.kill();
    let _ = child2.wait();

    let compact = Command::new(bin())
        .args(["refresh", "--db", db.to_str().unwrap(), "--compact", "--json"])
        .output()
        .unwrap();
    assert!(compact.status.success(), "{}", String::from_utf8_lossy(&compact.stderr));
    let compact_json: serde_json::Value = serde_json::from_slice(&compact.stdout).unwrap();
    assert_eq!(compact_json["rewritten"].as_bool(), Some(true), "compact={compact_json}");
    assert!(!delta_file.exists(), ".lfdelta must be removed after compaction");
}

#[cfg(unix)]
#[test]
fn watch_sigterm_flushes_recent_delta_before_exit() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("sigterm-flush");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("base.txt"), "base").unwrap();

    let db = dir.path().join("sigterm.lfdb");
    let sock = dir.path().join("sigterm.sock");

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
            "--compact-threshold",
            "0",
            "--quiet",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "daemon socket did not appear");

    fs::write(root.join("sigterm-flushed.txt"), "hello").unwrap();

    let seen_deadline = Instant::now() + Duration::from_secs(5);
    let mut seen_live = false;
    while Instant::now() < seen_deadline {
        let out = Command::new(bin())
            .args([
                "search",
                "--db",
                db.to_str().unwrap(),
                "--socket",
                sock.to_str().unwrap(),
                "--",
                "sigterm-flushed",
            ])
            .output()
            .unwrap();
        if String::from_utf8_lossy(&out.stdout).contains("sigterm-flushed.txt") {
            seen_live = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(seen_live, "daemon never observed newly created file");

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: child.id() is a live child PID owned by this test; 15 is SIGTERM.
    unsafe {
        kill(child.id() as i32, 15);
    }

    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let mut exit_status = None;
    while Instant::now() < exit_deadline {
        if let Some(status) = child.try_wait().unwrap() {
            exit_status = Some(status);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if exit_status.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let status = exit_status.expect("watch daemon did not exit promptly after SIGTERM");
    assert!(status.success(), "watch daemon should exit cleanly on SIGTERM: {status}");
    assert!(!sock.exists(), "socket should be removed on clean SIGTERM shutdown");

    let cold = Command::new(bin())
        .args([
            "search",
            "--db",
            db.to_str().unwrap(),
            "--no-daemon",
            "--",
            "sigterm-flushed",
        ])
        .output()
        .unwrap();
    assert!(cold.status.success());
    assert!(
        String::from_utf8_lossy(&cold.stdout).contains("sigterm-flushed.txt"),
        "cold search after SIGTERM missed flushed delta: {}",
        String::from_utf8_lossy(&cold.stdout)
    );
}
