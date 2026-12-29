mod common;

use std::path::Path;
use common::*;
use oss_corpus::clone::SyncAction;
use oss_corpus::{AdmissionGate, Blake3Hash, CloneCoordinator, CorpusIngestor, Rejection};

#[test]
fn two_repos_sharing_vendored_file_dedup_to_one_blob() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_a = tmp.path().join("alpha");
    let repo_b = tmp.path().join("beta");
    let vendored = "function sharedLibrary(x) { return x * 2 + 1; }\n".repeat(64);
    let main_a = "fn main() { println!(\"alpha\"); }\n".repeat(32);
    let main_b = "console.log('beta entry point');\n".repeat(32);
    fixture_repo(
        &repo_a,
        &[
            ("src/main.rs", main_a.as_str()),
            ("vendor/lib.js", vendored.as_str()),
            ("LICENSE", include_str!("../src/license-data/MIT.txt")),
        ],
    );
    fixture_repo(
        &repo_b,
        &[
            ("index.js", main_b.as_str()),
            ("vendor/lib.js", vendored.as_str()),
        ],
    );

    let cas_root = tmp.path().join("cas");
    let mut ingestor = CorpusIngestor::open(&cas_root).unwrap();
    let report_a = ingestor.ingest_worktree("alpha", &repo_a).unwrap();
    let report_b = ingestor.ingest_worktree("beta", &repo_b).unwrap();

    assert_eq!(report_a.files_accepted, 3);
    assert_eq!(report_b.files_accepted, 2);
    assert!(report_a.rejections.is_empty());
    assert!(report_b.rejections.is_empty());

    let stats = ingestor.cas.stats().unwrap();
    assert_eq!(stats.blobs, 4, "vendored file must collapse: {stats:?}");
    let vendored_hash = Blake3Hash::of(vendored.as_bytes());
    assert!(ingestor.cas.contains(&vendored_hash).unwrap());
    let alpha_row = ingestor
        .cas
        .repo_files("alpha")
        .unwrap()
        .into_iter()
        .find(|row| row.path == "vendor/lib.js")
        .unwrap();
    let beta_row = ingestor
        .cas
        .repo_files("beta")
        .unwrap()
        .into_iter()
        .find(|row| row.path == "vendor/lib.js")
        .unwrap();
    assert_eq!(alpha_row.hash, vendored_hash);
    assert_eq!(beta_row.hash, vendored_hash);
    assert_eq!(beta_row.hash, alpha_row.hash);

    let total_offered = report_a.bytes_offered + report_b.bytes_offered;
    assert!(stats.dedup_ratio > 1.0, "expected savings, got {stats:?}");
    assert_eq!(stats.bytes_offered, total_offered);
    let recovered = ingestor.cas.get(&vendored_hash).unwrap();
    assert_eq!(recovered, vendored.as_bytes());

    let license = report_a.license.as_ref().unwrap();
    assert_eq!(license.spdx, "MIT");
    assert_eq!(license.file, "LICENSE");
    assert!(report_b.license.is_none());
}

#[test]
fn admission_gates_reject_oversized_and_binary_with_named_reasons() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("gated");
    let oversized = "x".repeat(2 * 1024 * 1024);
    let binary: Vec<u8> = b"MH payload text \x00\x00\x00 more text \x00 trailing"
        .repeat(93);
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/ok.rs"), b"fn main() {}\n").unwrap();
    std::fs::write(repo.join("big.txt"), &oversized).unwrap();
    std::fs::write(repo.join("blob.bin"), &binary).unwrap();

    let mut ingestor = CorpusIngestor::open(tmp.path().join("cas")).unwrap();
    let report = ingestor.ingest_worktree("gated", &repo).unwrap();

    assert_eq!(report.files_total, 3);
    assert_eq!(report.files_accepted, 1);
    assert_eq!(report.rejections.len(), 2);
    let reasons: Vec<&Rejection> = report.rejections.iter().map(|r| &r.reason).collect();
    assert!(reasons.iter().any(|r| matches!(
        r,
        Rejection::TooLarge { size, cap } if *size == 2 * 1024 * 1024 && *cap == 1024 * 1024
    )));
    assert!(reasons.iter().any(|r| matches!(r, Rejection::BinaryNul { .. })));
    let paths: Vec<&str> = report.rejections.iter().map(|r| r.path.as_str()).collect();
    assert!(paths.contains(&"big.txt"));
    assert!(paths.contains(&"blob.bin"));
}

#[test]
fn minhash_flags_near_duplicate_pair_and_exact_verifies() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("neardup");
    let base = source_lines(200);
    let variant = modified_lines(200);
    let unrelated = (0..200)
        .map(|i| format!("struct Item{i} {{ field{i}: String, other{i}: u64 }}\n"))
        .collect::<String>();
    fixture_repo(
        &repo,
        &[
            ("src/base.rs", &base),
            ("src/variant.rs", &variant),
            ("src/other.rs", &unrelated),
        ],
    );

    let mut ingestor = CorpusIngestor::open(tmp.path().join("cas")).unwrap();
    let report = ingestor.ingest_worktree("neardup", &repo).unwrap();
    assert_eq!(report.files_accepted, 3);
    assert_eq!(report.dup.unique, 2);
    assert_eq!(report.dup.near, 1);
    assert_eq!(report.near_dups.len(), 1);
    let pair = &report.near_dups[0];
    assert_eq!(pair.path, "src/variant.rs");
    assert_eq!(pair.duplicate_of, "src/base.rs");
    assert!(
        pair.jaccard >= 0.85 && pair.jaccard <= 0.97,
        "jaccard {}",
        pair.jaccard
    );
    assert!(pair.estimated > 0.0);
}

#[test]
fn token_tier_collapses_whitespace_variants() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("tokendup");
    let original = "fn alpha() {\n    let beta = compute(gamma) + delta;\n}\n".repeat(20);
    let reformatted = "fn alpha() {\n\tlet  beta=compute( gamma )+delta;\n}\n".repeat(20);
    fixture_repo(
        &repo,
        &[("src/a.rs", &original), ("src/b.rs", &reformatted)],
    );
    let mut ingestor = CorpusIngestor::open(tmp.path().join("cas")).unwrap();
    let report = ingestor.ingest_worktree("tokendup", &repo).unwrap();
    assert_eq!(report.dup.unique, 1);
    assert_eq!(report.dup.token, 1);
    assert_eq!(report.dup.near, 0);
    assert_eq!(ingestor.cas.stats().unwrap().blobs, 2);
}

#[test]
fn spdx_tags_recorded_per_file() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("tags");
    let tagged = "// SPDX-License-Identifier: Apache-2.0\npub fn api() -> u32 { 7 }\n";
    let untagged = "pub fn plain() -> u32 { 8 }\n";
    fixture_repo(&repo, &[("src/api.rs", tagged), ("src/plain.rs", untagged)]);
    let mut ingestor = CorpusIngestor::open(tmp.path().join("cas")).unwrap();
    let report = ingestor.ingest_worktree("tags", &repo).unwrap();
    assert_eq!(report.spdx_tags.len(), 1);
    assert_eq!(report.spdx_tags[0].path, "src/api.rs");
    assert_eq!(report.spdx_tags[0].expression, "Apache-2.0");
}

#[test]
fn fork_map_stored_as_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("fork");
    fixture_repo(&repo, &[("README.md", "fork of alpha\n")]);
    let mut ingestor = CorpusIngestor::open(tmp.path().join("cas")).unwrap();
    ingestor.set_fork_map(&[("fork", "alpha")]).unwrap();
    let report = ingestor.ingest_worktree("fork", &repo).unwrap();
    assert_eq!(report.canonical.as_deref(), Some("alpha"));
    assert_eq!(ingestor.cas.canonical_for("fork").unwrap().as_deref(), Some("alpha"));
    assert_eq!(ingestor.cas.canonical_for("alpha").unwrap(), None);
}

#[tokio::test]
async fn clone_materializes_and_update_path_logs_decisions() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    let gate = AdmissionGate {
        max_bytes: 64,
        ..Default::default()
    };
    let root = tmp.path().join("corpus");
    fixture_repo(
        &origin,
        &[
            ("main.rs", "fn main() { println!(\"one\"); }\n"),
            ("src/lib.rs", "pub fn lib_one() -> u8 { 1 }\n"),
            ("big.dat", "0123456789012345678901234567890123456789012345678901234567890123456789"),
        ],
    );
    let coordinator = CloneCoordinator::new(&root).with_gate(gate).with_concurrency(2);
    let url = file_url(&origin);
    let reports = coordinator.clone_all(&[url.as_str()]).await;
    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert!(report.error.is_none(), "clone error: {:?}", report.error);
    assert_eq!(report.repo, "origin");
    assert_eq!(report.action, Some(SyncAction::Cloned));
    assert!(report.accepted.contains(&"main.rs".to_string()));
    assert!(report.accepted.contains(&"src/lib.rs".to_string()));
    assert_eq!(report.rejected.len(), 1);
    assert_eq!(report.rejected[0].path, "big.dat");
    assert!(matches!(
        report.rejected[0].reason,
        Rejection::TooLarge { .. }
    ));
    let work = root.join("work/origin");
    assert!(work.join("main.rs").exists());
    assert!(work.join("src/lib.rs").exists());
    assert!(!work.join("big.dat").exists());

    let reports = coordinator.clone_all(&[url.as_str()]).await;
    let report = &reports[0];
    assert!(report.error.is_none(), "sync error: {:?}", report.error);
    match &report.action {
        Some(SyncAction::Unchanged { tip }) => assert_eq!(tip.len(), 40),
        other => panic!("expected Unchanged, got {other:?}"),
    }
    assert!(report.accepted.is_empty(), "unchanged tip must not re-materialize");

    commit_files(
        &origin,
        &[("added.rs", "pub fn added() -> bool { true }\n")],
        "second commit moves tip",
    );
    let reports = coordinator.clone_all(&[url.as_str()]).await;
    let report = &reports[0];
    assert!(report.error.is_none(), "update error: {:?}", report.error);
    match &report.action {
        Some(SyncAction::Updated { old_tip, new_tip }) => {
            assert_ne!(old_tip, new_tip);
            assert!(new_tip.len() == 40);
        }
        other => panic!("expected Updated, got {other:?}"),
    }
    assert!(report.accepted.contains(&"added.rs".to_string()));
    let work = root.join("work/origin");
    assert!(work.join("added.rs").exists());
    assert!(work.join("main.rs").exists());
}

/// One download each: a clone or a fetch that leaves files out goes back to the
/// server for every one of them, and each of those answers is a pack.
#[tokio::test]
async fn files_come_with_the_clone_and_not_one_by_one() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    let texts: Vec<(String, String)> =
        (0..12).map(|i| (format!("src/f{i}.rs"), format!("pub fn f{i}() {{}}\n"))).collect();
    let files: Vec<(&str, &str)> = texts.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    fixture_repo(&origin, &files);
    let root = tmp.path().join("corpus");
    let coordinator = CloneCoordinator::new(&root);
    let url = file_url(&origin);
    let clone = root.join("repos/origin");
    let downloads = || {
        let pack = std::fs::read_dir(clone.join(".git/objects/pack")).unwrap().flatten();
        pack.filter(|e| e.path().extension().is_some_and(|x| x == "pack")).count()
    };

    let report = coordinator.sync_repo(&url).await;
    assert_eq!((report.error, report.accepted.len()), (None, 12));
    assert_eq!(downloads(), 1);

    // As versions before 0.9.0 left it.
    std::fs::remove_dir_all(&clone).unwrap();
    let to = clone.display().to_string();
    git(tmp.path(), &["clone", "-q", "--depth", "1", "--no-checkout", "--filter=blob:none", &url, &to]);
    commit_files(&origin, &[("src/new.rs", "pub fn new() {}\n"), ("src/f1.rs", "pub fn changed() {}\n")], "c2");
    let report = coordinator.sync_repo(&url).await;
    assert_eq!((report.error, report.accepted.len()), (None, 13));
    assert!(matches!(report.action, Some(SyncAction::Updated { .. })), "{:?}", report.action);
    assert_eq!(downloads(), 1);
    assert_eq!(std::fs::read_dir(root.join("repos")).unwrap().count(), 1);
    assert_eq!(std::fs::read_to_string(root.join("work/origin/src/f1.rs")).unwrap(), "pub fn changed() {}\n");
}

/// A clone as versions before 0.9.0 made it: files come one by one.
fn old_clone(url: &str, to: &Path) {
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    git(to.parent().unwrap(), &["clone", "-q", "--depth", "1", "--no-checkout", "--filter=blob:none", url, to.to_str().unwrap()]);
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

#[tokio::test]
async fn an_old_clone_that_has_to_be_read_again_is_made_anew_too() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    fixture_repo(&origin, &[("a.rs", "a\n"), ("b.rs", "b\n")]);
    let (url, root) = (file_url(&origin), tmp.path().join("corpus"));
    old_clone(&url, &root.join("repos/origin"));
    let report = CloneCoordinator::new(&root).sync_repo(&url).await;
    assert_eq!((report.error, report.accepted.len()), (None, 2));
    assert!(matches!(report.action, Some(SyncAction::Unchanged { .. })), "{:?}", report.action);
    let packs = names_in(&root.join("repos/origin/.git/objects/pack"));
    assert_eq!(packs.iter().filter(|n| n.ends_with(".pack")).count(), 1, "{packs:?}");
}

#[tokio::test]
async fn a_replacement_that_was_stopped_is_put_right() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    fixture_repo(&origin, &[("a.rs", "a\n")]);
    let (url, root) = (file_url(&origin), tmp.path().join("corpus"));
    let repos = root.join("repos");
    let sync = || async { CloneCoordinator::new(&root).sync_repo(&url).await };

    // Stopped between the two renames.
    old_clone(&url, &repos.join("origin.old-clone"));
    std::fs::create_dir_all(repos.join("origin.new-clone/.git")).unwrap();
    let report = sync().await;
    assert_eq!((report.error, report.accepted.len()), (None, 1));
    assert!(matches!(report.action, Some(SyncAction::Unchanged { .. })), "{:?}", report.action);
    assert_eq!(names_in(&repos), ["origin"]);

    // Stopped while the files were written.
    std::fs::remove_dir_all(root.join("work/origin")).unwrap();
    std::fs::create_dir_all(root.join("work/origin.new-files")).unwrap();
    std::fs::write(root.join("work/origin.new-files/half.rs"), "half").unwrap();
    assert_eq!(sync().await.accepted, ["a.rs"]);
    assert_eq!(names_in(&root.join("work")), ["origin"]);
    assert_eq!(names_in(&root.join("work/origin")), ["a.rs"]);

    // Stopped while the old one was deleted.
    std::fs::create_dir_all(repos.join("origin.old-clone/.git")).unwrap();
    assert_eq!(sync().await.error, None);
    assert_eq!(names_in(&repos), ["origin"]);
}

/// Files of the old commit must not pass for those of the new one, wherever a
/// sync that moves the clone stops.
#[tokio::test]
async fn a_sync_that_fails_after_the_move_leaves_no_old_files() {
    // The clone that is there: a new one, one made the old way, none.
    for clone in ["new", "old", "none"] {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        fixture_repo(&origin, &[("a.rs", "one\n")]);
        let (url, root) = (file_url(&origin), tmp.path().join("corpus"));
        let sync = || async { CloneCoordinator::new(&root).sync_repo(&url).await };
        assert_eq!(sync().await.error, None);
        if clone != "new" {
            std::fs::remove_dir_all(root.join("repos/origin")).unwrap();
        }
        if clone == "old" {
            old_clone(&url, &root.join("repos/origin"));
        }
        std::fs::write(origin.join("a.rs"), "two\n").unwrap();
        git(&origin, &["commit", "-qam", "two"]);

        // The files cannot be written: a file is where their folder goes.
        let block = root.join("work/origin.new-files");
        std::fs::write(&block, "x").unwrap();
        assert!(sync().await.error.is_some());
        std::fs::remove_file(&block).unwrap();
        assert_eq!(sync().await.error, None);
        assert_eq!(std::fs::read_to_string(root.join("work/origin/a.rs")).unwrap(), "two\n", "clone {clone}");
    }
}

#[tokio::test]
async fn an_old_clone_is_not_replaced_by_another_project_of_that_name() {
    let tmp = tempfile::tempdir().unwrap();
    let (one, two) = (tmp.path().join("one/tool"), tmp.path().join("two/tool"));
    fixture_repo(&one, &[("one.rs", "1\n")]);
    fixture_repo(&two, &[("two.rs", "2\n")]);
    let root = tmp.path().join("corpus");
    let clone = root.join("repos/tool");
    old_clone(&file_url(&one), &clone);
    let report = CloneCoordinator::new(&root).sync_repo(&file_url(&two)).await;
    assert!(report.error.is_some_and(|e| e.contains("another commit")));
    let from = std::process::Command::new("git")
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(&clone)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(from.stdout).unwrap().trim(), file_url(&one));
    assert_eq!(names_in(&root.join("repos")), ["tool"]);
}

#[tokio::test]
async fn parallel_clone_eight_way() {
    let tmp = tempfile::tempdir().unwrap();
    let mut urls = Vec::new();
    for i in 0..8 {
        let origin = tmp.path().join(format!("repo{i}"));
        fixture_repo(
            &origin,
            &[("lib.rs", format!("pub fn f{i}() -> u8 {{ {i} }}\n").as_str())],
        );
        urls.push(file_url(&origin));
    }
    let url_refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let coordinator = CloneCoordinator::new(tmp.path().join("corpus")).with_concurrency(8);
    let reports = coordinator.clone_all(&url_refs).await;
    assert_eq!(reports.len(), 8);
    for (i, report) in reports.iter().enumerate() {
        assert!(report.error.is_none(), "repo {i} error: {:?}", report.error);
        assert_eq!(report.accepted, vec!["lib.rs".to_string()]);
    }
}

#[test]
fn ingest_worktree_walks_nested_tree_in_sorted_order() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("walk");
    fixture_repo(
        &repo,
        &[
            ("z.txt", "zed\n"),
            ("a/b.txt", "deep\n"),
            ("a/b2.txt", "shallow\n"),
        ],
    );
    let mut ingestor = CorpusIngestor::open(tmp.path().join("cas")).unwrap();
    let report = ingestor.ingest_worktree("walk", &repo).unwrap();
    assert_eq!(report.files_accepted, 3);
    let rows = ingestor.cas.repo_files("walk").unwrap();
    let paths: Vec<&str> = rows.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["a/b.txt", "a/b2.txt", "z.txt"]);
}

#[tokio::test]
async fn an_address_without_a_name_touches_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    fixture_repo(&origin, &[("a.rs", "one\n")]);
    let root = tmp.path().join("corpus");
    let coordinator = CloneCoordinator::new(&root);
    assert_eq!(coordinator.sync_repo(&file_url(&origin)).await.error, None);
    for end in ["..", ".", ".git", "...git", "../", "x.new-files", "x.New-Clone", "x.old-clone.git"] {
        let report = coordinator.sync_repo(&format!("file:///{end}")).await;
        assert!(report.error.is_some_and(|e| e.contains("name of a repository")), "{end:?}");
        assert!(root.join("work/origin/a.rs").is_file(), "{end:?}");
        assert!(root.join("repos/origin/.git").is_dir(), "{end:?}");
    }
}

#[tokio::test]
async fn a_checkout_of_someone_else_is_left_alone() {
    // With all files, without them, and with a `.git` that is a file.
    for more in [&[][..], &["--filter=blob:none"], &["--filter=blob:none", "--separate-git-dir", "../elsewhere"]] {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        fixture_repo(&origin, &[("a.rs", "one\n")]);
        let (url, root) = (file_url(&origin), tmp.path().join("home"));
        let theirs = root.join("repos/origin");
        std::fs::create_dir_all(root.join("repos")).unwrap();
        std::fs::create_dir_all(root.join("work/origin")).unwrap();
        std::fs::write(root.join("work/origin/note"), "mine").unwrap();
        let mut args = vec!["clone", "-q"];
        args.extend(more);
        args.extend([url.as_str(), theirs.to_str().unwrap()]);
        git(&root, &args);
        assert_eq!(theirs.join(".git").is_file(), more.len() == 3);
        std::fs::write(theirs.join("new.rs"), "mine").unwrap();
        std::fs::write(origin.join("a.rs"), "two\n").unwrap();
        git(&origin, &["commit", "-qam", "two"]);

        let report = CloneCoordinator::new(&root).sync_repo(&url).await;
        assert!(report.error.is_some_and(|e| e.contains("left alone")));
        assert!(theirs.join("new.rs").is_file() && theirs.join("a.rs").is_file());
        assert!(root.join("work/origin/note").is_file());
    }
}

#[tokio::test]
async fn a_sync_that_gets_nothing_deletes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let (one, two) = (tmp.path().join("one/tool"), tmp.path().join("two/tool"));
    fixture_repo(&one, &[("one.rs", "1\n")]);
    fixture_repo(&two, &[("two.rs", "2\n")]);
    let root = tmp.path().join("corpus");
    let sync = |url: String| {
        let root = root.clone();
        async move { CloneCoordinator::new(&root).sync_repo(&url).await.error }
    };
    assert_eq!(sync(file_url(&one)).await, None);
    // Another project of that name.
    assert!(sync(file_url(&two)).await.is_some_and(|e| e.contains("another commit")));
    assert!(root.join("work/tool/one.rs").is_file());
    // No clone yet, and none to be had.
    std::fs::remove_dir_all(root.join("repos/tool")).unwrap();
    assert!(sync(format!("{}/none/tool", file_url(tmp.path()))).await.is_some());
    assert!(root.join("work/tool/one.rs").is_file());
    assert_eq!(names_in(&root.join("repos")), Vec::<String>::new());
}
