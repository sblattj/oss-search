//! Integration test for `oss-cli hotset build`: a tiny hot-set built from
//! local git fixture repos over file:// origins (no network, no model
//! downloads), then a second run proving resumability via skip output and
//! an untouched state file.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use oss_index::{Filters, TrigramIndex};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_oss-cli");

fn git(dir: &Path, args: &[&str]) {
    // Ignore the developer's global/system git config (templates, hooks).
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_TEMPLATE_DIR")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.com")
        .output()
        .expect("git spawns");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn fixture_repo(dir: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main", "."]);
    git(dir, &["config", "uploadpack.allowFilter", "true"]);
    git(dir, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    for (path, contents) in files {
        let target = dir.join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(target, contents).unwrap();
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", "fixture c1"]);
}

fn file_url(dir: &Path) -> String {
    format!("file://{}", dir.canonicalize().unwrap().display())
}

struct RunOutcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

fn build(home: &Path, repos: &str, extra: &[&str]) -> RunOutcome {
    let mut cmd = Command::new(BIN);
    cmd.args([
        "hotset", "build", "--repos", repos, "--home",
        home.to_str().unwrap(), "--concurrency", "2",
    ])
    .args(extra)
    .env_remove("OSS_SEARCH_HOME")
    .env_remove("GITHUB_TOKEN");
    let t = Instant::now();
    let out = cmd.output().expect("run oss-cli hotset build");
    RunOutcome {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        elapsed: t.elapsed(),
    }
}

fn fixtures(tmp: &Path) -> (String, String) {
    let alpha = tmp.join("fx-alpha");
    let beta = tmp.join("fx-beta");
    fixture_repo(
        &alpha,
        &[
            ("src/lib.rs", "pub fn hotset_alpha_marker() -> u32 {\n    41\n}\n"),
            ("README.md", "# alpha\n\nFixture repo alpha.\n"),
        ],
    );
    fixture_repo(
        &beta,
        &[
            ("app/main.py", "def hotset_beta_marker():\n    return 'beta'\n"),
            ("README.md", "# beta\n\nFixture repo beta.\n"),
        ],
    );
    (file_url(&alpha), file_url(&beta))
}

#[test]
fn hotset_build_indexes_fixtures_and_resumes() {
    let tmp = tempfile::tempdir().unwrap();
    let (url_a, url_b) = fixtures(tmp.path());
    let home = tmp.path().join("home");
    let repos = format!("{url_a},{url_b}");
    let state_path = home.join("hotset-state.json");

    // ---- run 1: cold build ----
    let run1 = build(&home, &repos, &["--no-semantic"]);
    assert_eq!(run1.code, Some(0), "run 1 failed:\n{}", run1.stderr);
    assert!(
        home.join("index").join("manifest.json").is_file(),
        "index manifest missing"
    );
    assert!(run1.stdout.contains("index docs"), "summary missing:\n{}", run1.stdout);
    // semantic loud skip note (default auto, no fastembed in test builds)
    assert!(
        run1.stderr.contains("[semantic]") && run1.stderr.to_lowercase().contains("skip"),
        "semantic skip note missing:\n{}",
        run1.stderr
    );

    // state file marks stages complete
    let state: Value = serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    for repo in ["fx-alpha", "fx-beta"] {
        assert_eq!(state["repos"][repo]["clone_done"], true, "{repo} not clone_done");
        assert!(
            state["repos"][repo]["ingest"]["files_accepted"].as_u64().unwrap() >= 2,
            "{repo} not ingested"
        );
    }
    assert!(state["index"]["docs"].as_u64().unwrap() >= 4, "index docs missing");
    assert_eq!(state["semantic"]["status"], "skipped");

    // index exists and answers a known-identifier query from the fixture
    let idx = TrigramIndex::load(&home.join("index")).expect("load index");
    let out = idx
        .search_literal("hotset_alpha_marker", &Filters::default(), 10)
        .expect("search");
    assert!(
        out.results.iter().any(|r| r.repo == "fx-alpha" && r.path == "src/lib.rs"),
        "no hit for the alpha marker: {:?}",
        out.results.iter().map(|r| (&r.repo, &r.path)).collect::<Vec<_>>()
    );

    // ---- run 2: everything cached ----
    let mtime1 = std::fs::metadata(&state_path).unwrap().modified().unwrap();
    let run2 = build(&home, &repos, &["--no-semantic"]);
    assert_eq!(run2.code, Some(0), "run 2 failed:\n{}", run2.stderr);
    for stage in ["[clone]", "[ingest]", "[index]"] {
        assert!(
            run2.stderr.contains(stage) && run2.stderr.contains("skipping"),
            "run 2 {stage} skip line missing:\n{}",
            run2.stderr
        );
    }
    let mtime2 = std::fs::metadata(&state_path).unwrap().modified().unwrap();
    assert_eq!(mtime1, mtime2, "state file rewritten on a fully-cached run");
    assert!(
        run2.elapsed < run1.elapsed,
        "second run ({:.2?}) not faster than first ({:.2?})",
        run2.elapsed,
        run1.elapsed
    );

    // ---- run 3: an index in the format of versions before 0.9.0 ----
    let manifest = home.join("index/manifest.json");
    std::fs::write(&manifest, r#"{"docs":4,"version":1}"#).unwrap();
    let run3 = build(&home, &repos, &["--no-semantic"]);
    assert_eq!(run3.code, Some(0), "run 3 failed:\n{}", run3.stderr);
    let lines = run3.stderr.lines().filter(|l| l.contains("old format 1")).count();
    assert_eq!(lines, 1, "{}", run3.stderr);
    assert!(run3.stderr.contains("[clone] 2/2 up to date"), "{}", run3.stderr);
    assert_eq!(oss_index::saved_version(&home.join("index")), Some(oss_index::INDEX_VERSION));
    assert_eq!(TrigramIndex::load(&home.join("index")).unwrap().docs().count(), 4);
}

/// The index has whole names, so `--repo-filter owner/name` finds them. An
/// index from before 0.6.0 gets them from the clones it has.
#[test]
fn index_has_the_owner_of_a_github_repo() {
    let tmp = tempfile::tempdir().unwrap();
    fixtures(tmp.path());
    let home = tmp.path().join("home");
    let run = |args: &[&str]| {
        let out = Command::new(BIN)
            .args(args)
            .env("OSS_SEARCH_HOME", &home)
            .env_remove("GITHUB_TOKEN")
            // The made-up GitHub owner is the folder of the fixtures.
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", format!("url.{}/.insteadOf", file_url(tmp.path())))
            .env("GIT_CONFIG_VALUE_0", "https://github.com/acme/")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let build = ["hotset", "build", "--repos", "acme/fx-alpha,acme/fx-beta", "--no-semantic"];
    let names = || -> std::collections::BTreeSet<String> {
        let index = TrigramIndex::load(&home.join("index")).unwrap();
        index.docs().map(|d| d.repo.clone()).collect()
    };
    let whole = ["acme/fx-alpha", "acme/fx-beta"].map(String::from).into();
    run(&build);
    assert_eq!(names(), whole);
    for (filter, found) in [("acme/fx-alpha", true), ("acme/", true), ("acme/fx-beta", false), ("other/fx-alpha", false)] {
        let (out, _) = run(&["--engine", "hotset", "search-code", "--probe", "hotset_alpha_marker", "--repo-filter", filter]);
        assert_eq!(out.contains("src/lib.rs"), found, "{filter}: {out}");
    }

    // As 0.5.3 left it.
    let state_path = home.join("hotset-state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    state["index"]["repos"] = serde_json::json!(["fx-alpha", "fx-beta"]);
    std::fs::write(&state_path, state.to_string()).unwrap();
    let old = TrigramIndex::build(vec![("fx-alpha".to_string(), "src/lib.rs".to_string(), b"old".to_vec())]).unwrap();
    old.save(&home.join("index")).unwrap();
    let search = ["--engine", "hotset", "search-code", "--probe", "old", "--repo-filter", "acme/fx-alpha"];
    let (out, _) = run(&search);
    let out: Value = serde_json::from_str(&out).unwrap();
    assert!(out["partial"] == true && out.to_string().contains("hotset build"), "{out}");
    let (_, log) = run(&build);
    assert!(log.contains("[clone] 2/2 up to date"), "{log}");
    assert!(!log.contains("not added"), "{log}");
    assert_eq!(names(), whole);

    // The folder of a clone is its name without the owner: one per name.
    for repos in ["other/fx-alpha", "acme/fx-alpha,other/fx-alpha"] {
        let (_, log) = run(&["hotset", "build", "--repos", repos, "--no-semantic"]);
        assert!(log.contains("warning: other/fx-alpha is not added"), "{repos}: {log}");
    }
}

#[test]
fn hotset_build_honors_oss_search_home_env() {
    let tmp = tempfile::tempdir().unwrap();
    let gamma = tmp.path().join("fx-gamma");
    fixture_repo(
        &gamma,
        &[("src/lib.rs", "pub fn hotset_gamma_marker() -> u8 {\n    7\n}\n")],
    );
    let home = tmp.path().join("env-home");
    let t = Instant::now();
    let out = Command::new(BIN)
        .args([
            "hotset", "build", "--repos", &file_url(&gamma), "--no-semantic",
        ])
        .env("OSS_SEARCH_HOME", &home)
        .env_remove("GITHUB_TOKEN")
        .output()
        .expect("run oss-cli hotset build");
    assert_eq!(
        out.status.code(),
        Some(0),
        "env build failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(home.join("hotset-state.json").is_file(), "OSS_SEARCH_HOME ignored");
    assert!(home.join("index").join("manifest.json").is_file());
    assert!(t.elapsed() < Duration::from_secs(60));
}

#[test]
fn hotset_build_forced_semantic_uses_stub_offline() {
    // --semantic without the fastembed feature must still complete offline
    // via the deterministic stub embedder (no model downloads in tests).
    let tmp = tempfile::tempdir().unwrap();
    let (url_a, _url_b) = fixtures(tmp.path());
    let home = tmp.path().join("stub-home");
    let run = build(&home, &url_a, &["--semantic"]);
    assert_eq!(run.code, Some(0), "forced semantic run failed:\n{}", run.stderr);
    assert!(
        run.stderr.contains("StubEmbedder"),
        "stub fallback warning missing:\n{}",
        run.stderr
    );
    let sem = home.join("semantic");
    for f in ["vectors.ossv", "chunks.db", "meta.json"] {
        assert!(sem.join(f).is_file(), "semantic artifact {f} missing");
    }
    let meta: Value =
        serde_json::from_str(&std::fs::read_to_string(sem.join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["embedder"], "stub");
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("hotset-state.json")).unwrap())
            .unwrap();
    assert_eq!(state["semantic"]["status"], "done");
    assert!(state["semantic"]["chunks"].as_u64().unwrap() >= 1);
}

#[test]
fn hotset_build_rejects_repoless_invocation() {
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new(BIN)
        .args(["hotset", "build", "--home"])
        .arg(tmp.path())
        .env_remove("OSS_SEARCH_HOME")
        .output()
        .expect("run oss-cli hotset build");
    assert_eq!(out.status.code(), Some(2), "clap should reject missing --repos");
}

#[test]
fn an_address_without_a_name_leaves_the_home_as_it_is() {
    let tmp = tempfile::tempdir().unwrap();
    let (url_a, _) = fixtures(tmp.path());
    let home = tmp.path().join("home");
    assert_eq!(build(&home, &url_a, &["--no-semantic"]).code, Some(0));
    for repos in ["..", ".", "./", "a/.."] {
        let run = build(&home, repos, &["--no-semantic"]);
        assert_ne!(run.code, Some(0), "{repos}");
        assert!(run.stderr.contains("cannot derive a repo name"), "{repos}: {}", run.stderr);
        for left in ["work/fx-alpha/src/lib.rs", "repos/fx-alpha/.git", "index/manifest.json", "hotset-state.json"] {
            assert!(home.join(left).exists(), "{repos}: {left} is gone");
        }
    }
}
