use crate::admission::{AdmissionGate, Rejection};
use crate::Result;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use std::process::Stdio;
use tokio::process::Command;
use tokio::task::JoinSet;

pub const DEFAULT_CONCURRENCY: usize = 8;
const CAT_FILE_CHUNK: usize = 128;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SyncAction {
    Cloned,
    Updated { old_tip: String, new_tip: String },
    Unchanged { tip: String },
}

#[derive(Debug, Clone, Serialize)]
pub struct FileRejection {
    pub path: String,
    pub reason: Rejection,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RepoCloneReport {
    pub url: String,
    pub repo: String,
    pub action: Option<SyncAction>,
    pub error: Option<String>,
    pub accepted: Vec<String>,
    pub rejected: Vec<FileRejection>,
    pub errors: Vec<String>,
}

#[derive(Clone)]
pub struct CloneCoordinator {
    root: PathBuf,
    gate: AdmissionGate,
    concurrency: usize,
}

impl CloneCoordinator {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            // git runs in other folders, where a relative path means something else.
            root: absolute(root.into()),
            gate: AdmissionGate::default(),
            concurrency: DEFAULT_CONCURRENCY,
        }
    }

    pub fn with_gate(mut self, gate: AdmissionGate) -> Self {
        self.gate = gate;
        self
    }

    pub fn with_concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency.max(1);
        self
    }

    pub fn repo_root(&self, repo: &str) -> PathBuf {
        self.root.join("repos").join(repo)
    }

    pub fn work_root(&self, repo: &str) -> PathBuf {
        self.root.join("work").join(repo)
    }

    pub async fn clone_all(&self, urls: &[&str]) -> Vec<RepoCloneReport> {
        let mut results = Vec::with_capacity(urls.len());
        let mut set: JoinSet<RepoCloneReport> = JoinSet::new();
        for url in urls {
            while set.len() >= self.concurrency {
                if let Some(done) = set.join_next().await {
                    results.push(done.unwrap_or_else(|e| RepoCloneReport {
                        url: String::new(),
                        repo: String::new(),
                        action: None,
                        error: Some(format!("clone task failed: {e}")),
                        accepted: Vec::new(),
                        rejected: Vec::new(),
                        errors: Vec::new(),
                    }));
                }
            }
            set.spawn(sync_repo(
                self.root.clone(),
                self.gate.clone(),
                (*url).to_string(),
            ));
        }
        while let Some(done) = set.join_next().await {
            if let Ok(report) = done {
                results.push(report);
            }
        }
        results
    }

    pub async fn sync_repo(&self, url: &str) -> RepoCloneReport {
        sync_repo(self.root.clone(), self.gate.clone(), url.to_string()).await
    }
}

fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

fn repo_name_from_url(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    let last = trimmed.rsplit('/').next().unwrap_or(trimmed);
    last.strip_suffix(".git").unwrap_or(last).to_string()
}

fn safe_rel_path(path: &str) -> bool {
    !path.starts_with('/')
        && !path.contains('\\')
        && path
            .split('/')
            .all(|component| component != ".." && !component.is_empty())
}

/// Keeps git from taking a repository further up for a broken clone.
fn ceiling(dir: &Path) -> &Path {
    dir.parent().unwrap_or(dir)
}

async fn run_git(dir: Option<&Path>, context: &str, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.current_dir(d).env("GIT_CEILING_DIRECTORIES", ceiling(d));
    }
    let out = cmd
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .await?;
    if !out.status.success() {
        return Err(crate::Error::Git {
            context: context.to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `..`, `.` and nothing would name the folder with everything in it, and the
/// endings are those of folders that a sync deletes.
fn names_one_folder(name: &str) -> bool {
    let lower = name.to_lowercase();
    if [NEW, OLD, NEW_FILES].iter().any(|end| lower.ends_with(end)) {
        return false;
    }
    let mut parts = Path::new(name).components();
    matches!((parts.next(), parts.next()), (Some(std::path::Component::Normal(_)), None))
}

async fn sync_repo(root: PathBuf, gate: AdmissionGate, url: String) -> RepoCloneReport {
    let repo = repo_name_from_url(&url);
    let mut report = RepoCloneReport {
        url: url.clone(),
        repo: repo.clone(),
        ..Default::default()
    };
    if !names_one_folder(&repo) {
        report.error = Some(format!("the address does not end in the name of a repository, or in one that cannot be used here: {repo:?}"));
        return report;
    }
    let repo_dir = root.join("repos").join(&repo);
    let work_dir = root.join("work").join(&repo);
    let result = sync_repo_inner(&repo_dir, &work_dir, &url, &gate, &mut report).await;
    if let Err(e) = result {
        report.error = Some(e.to_string());
    }
    report
}

async fn sync_repo_inner(
    repo_dir: &Path,
    work_dir: &Path,
    url: &str,
    gate: &AdmissionGate,
    report: &mut RepoCloneReport,
) -> Result<()> {
    // No version of this program has checked out files in its clones, and their
    // `.git` is a folder. That of a worktree is a file.
    let git = repo_dir.join(".git");
    if git.join("index").exists() || git.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
        let what = format!("{} has a checkout that was not made here, it is left alone", repo_dir.display());
        return Err(std::io::Error::other(what).into());
    }
    tidy(repo_dir).await?;
    if repo_dir.join(".git").exists() {
        update_existing(repo_dir, work_dir, url, gate, report).await
    } else {
        if let Some(parent) = repo_dir.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if repo_dir.exists() {
            // Only when it is empty.
            tokio::fs::remove_dir(repo_dir).await?;
        }
        let new = beside(repo_dir, NEW);
        clone(url, &new, &[]).await?;
        // Files of an earlier clone that is gone.
        drop_files(work_dir).await?;
        tokio::fs::rename(&new, repo_dir).await?;
        report.action = Some(SyncAction::Cloned);
        materialize(repo_dir, work_dir, gate, report).await
    }
}

/// Beside a clone, while a new one takes its place.
const NEW: &str = ".new-clone";
const OLD: &str = ".old-clone";
/// Beside the files of a repository, while they are written.
const NEW_FILES: &str = ".new-files";

/// Fetches the newest commit with all its files. A clone without them
/// (`--filter=blob:none`) goes back to the server for every single file.
async fn clone(url: &str, repo_dir: &Path, more: &[&str]) -> Result<()> {
    let mut args = vec!["clone", "--depth", "1", "--single-branch", "--no-checkout"];
    args.extend(more);
    args.extend([url, repo_dir.to_str().unwrap_or("repo")]);
    run_git(parent_of(repo_dir), "clone", &args).await?;
    Ok(())
}

/// Versions before 0.9.0 cloned without the files. A fetch into such a clone
/// leaves them out again. Which setting names the filter depends on git's version.
async fn has_all_files(repo_dir: &Path) -> bool {
    run_git(Some(repo_dir), "config", &["config", "--local", "--get-regexp", "partialclone"]).await.is_err()
}

fn beside(repo_dir: &Path, end: &str) -> PathBuf {
    let mut name = repo_dir.file_name().unwrap_or_default().to_os_string();
    name.push(end);
    repo_dir.with_file_name(name)
}

/// Another project of the same name, or a commit that came in between.
fn another_commit(tip: &str) -> crate::Error {
    crate::Error::Git {
        // Without the address: it can hold a password.
        context: format!("the address of the clone is at another commit than expected, {tip}"),
        stderr: String::new(),
    }
}

/// Clones again from where the clone that is there came from. The old one is
/// moved away whole, so that a stop at any point leaves one that works.
async fn clone_again(repo_dir: &Path, work_dir: &Path, branch: &str, tip: &str) -> Result<()> {
    let (new, old) = (beside(repo_dir, NEW), beside(repo_dir, OLD));
    let url = run_git(Some(repo_dir), "config", &["config", "--get", "remote.origin.url"]).await?;
    clone(url.trim(), &new, &["--branch", branch]).await?;
    let got = run_git(Some(&new), "rev-parse", &["rev-parse", "HEAD"]).await?;
    if got.trim() != tip {
        tokio::fs::remove_dir_all(&new).await?;
        return Err(another_commit(tip));
    }
    drop_files(work_dir).await?;
    tokio::fs::rename(repo_dir, &old).await?;
    tokio::fs::rename(&new, repo_dir).await?;
    // What stays goes at the next sync.
    let _ = tokio::fs::remove_dir_all(&old).await;
    Ok(())
}

/// Before a clone moves to another commit: a sync that finds the clone current
/// takes the files that are there for the files of that commit.
async fn drop_files(work_dir: &Path) -> Result<()> {
    if work_dir.exists() {
        tokio::fs::remove_dir_all(work_dir).await?;
    }
    Ok(())
}

/// Ends what a stop in the middle of `clone_again` left.
async fn tidy(repo_dir: &Path) -> Result<()> {
    let (new, old) = (beside(repo_dir, NEW), beside(repo_dir, OLD));
    if old.exists() && !repo_dir.exists() {
        tokio::fs::rename(&old, repo_dir).await?;
    }
    for left in [new, old] {
        if left.exists() {
            tokio::fs::remove_dir_all(&left).await?;
        }
    }
    Ok(())
}

fn parent_of(path: &Path) -> Option<&Path> {
    path.parent().filter(|p| !p.as_os_str().is_empty())
}

async fn update_existing(
    repo_dir: &Path,
    work_dir: &Path,
    url: &str,
    gate: &AdmissionGate,
    report: &mut RepoCloneReport,
) -> Result<()> {
    let branch = run_git(Some(repo_dir), "symbolic-ref", &["symbolic-ref", "--short", "HEAD"])
        .await?
        .trim()
        .to_string();
    if branch.is_empty() {
        return Err(crate::Error::Git {
            context: "detached HEAD, cannot update".into(),
            stderr: String::new(),
        });
    }
    let local_tip = run_git(Some(repo_dir), "rev-parse", &["rev-parse", "HEAD"])
        .await?
        .trim()
        .to_string();
    let remote_ref = format!("refs/heads/{branch}");
    let ls = run_git(
        Some(repo_dir),
        "ls-remote",
        &["ls-remote", url, &remote_ref],
    )
    .await?;
    let remote_tip = ls
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
        .unwrap_or_default()
        .to_string();
    if remote_tip.is_empty() {
        return Err(crate::Error::Git {
            context: format!("ls-remote found no {remote_ref}"),
            stderr: ls.trim().to_string(),
        });
    }
    if remote_tip == local_tip {
        report.action = Some(SyncAction::Unchanged { tip: local_tip });
        if !work_dir.exists() || tokio::fs::read_dir(work_dir).await?.next_entry().await?.is_none() {
            if !has_all_files(repo_dir).await {
                clone_again(repo_dir, work_dir, &branch, &remote_tip).await?;
            }
            materialize(repo_dir, work_dir, gate, report).await?;
        }
        return Ok(());
    }
    if has_all_files(repo_dir).await {
        run_git(
            Some(repo_dir),
            "fetch",
            &["fetch", "--depth", "1", "origin", &remote_ref],
        )
        .await?;
        let got = run_git(Some(repo_dir), "rev-parse", &["rev-parse", "FETCH_HEAD"]).await?;
        if got.trim() != remote_tip {
            return Err(another_commit(&remote_tip));
        }
        drop_files(work_dir).await?;
        run_git(
            Some(repo_dir),
            "update-ref",
            &["update-ref", &remote_ref, &remote_tip],
        )
        .await?;
    } else {
        clone_again(repo_dir, work_dir, &branch, &remote_tip).await?;
    }
    report.action = Some(SyncAction::Updated {
        old_tip: local_tip,
        new_tip: remote_tip,
    });
    materialize(repo_dir, work_dir, gate, report).await
}

struct TreeEntry {
    oid: String,
    path: String,
}

async fn materialize(
    repo_dir: &Path,
    work_dir: &Path,
    gate: &AdmissionGate,
    report: &mut RepoCloneReport,
) -> Result<()> {
    let out = run_git(
        Some(repo_dir),
        "ls-tree",
        &["ls-tree", "-r", "-l", "-z", "HEAD"],
    )
    .await?;
    let text = out;
    let mut pending: Vec<TreeEntry> = Vec::new();
    for entry in text.split('\0').filter(|e| !e.is_empty()) {
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let fields: Vec<&str> = meta.split_whitespace().collect();
        if fields.len() < 4 {
            continue;
        }
        let (mode, kind, oid, size) = (fields[0], fields[1], fields[2], fields[3]);
        if kind != "blob" || mode == "120000" || mode == "160000" {
            continue;
        }
        let Ok(size) = size.parse::<u64>() else {
            continue;
        };
        if !safe_rel_path(path) {
            report.errors.push(format!("skipped unsafe path {path}"));
            continue;
        }
        if size > gate.max_bytes {
            report.rejected.push(FileRejection {
                path: path.to_string(),
                reason: Rejection::TooLarge {
                    size,
                    cap: gate.max_bytes,
                },
            });
            continue;
        }
        pending.push(TreeEntry {
            oid: oid.to_string(),
            path: path.to_string(),
        });
    }
    // Written beside it and moved there at the end, so that a stop leaves no
    // folder with only some of the files.
    let part = beside(work_dir, NEW_FILES);
    drop_files(&part).await?;
    if pending.is_empty() {
        return drop_files(work_dir).await;
    }
    tokio::fs::create_dir_all(&part).await?;
    let mut child = Command::new("git")
        .arg("cat-file")
        .arg("--batch")
        .current_dir(repo_dir)
        .env("GIT_CEILING_DIRECTORIES", ceiling(repo_dir))
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("cat-file stdin");
    let stdout = child.stdout.take().expect("cat-file stdout");
    let mut reader = BufReader::new(stdout);
    let mut paths_by_oid: HashMap<String, String> = HashMap::new();
    for entry in &pending {
        paths_by_oid.insert(entry.oid.clone(), entry.path.clone());
    }
    let mut failure: Option<crate::Error> = None;
    for chunk in pending.chunks(CAT_FILE_CHUNK) {
        for entry in chunk {
            if stdin.write_all(entry.oid.as_bytes()).await.is_err() {
                failure = Some(crate::Error::StreamTruncated);
                break;
            }
            if stdin.write_all(b"\n").await.is_err() {
                failure = Some(crate::Error::StreamTruncated);
                break;
            }
        }
        if failure.is_some() {
            break;
        }
        stdin.flush().await?;
        for _ in 0..chunk.len() {
            match read_frame(&mut reader).await {
                Ok(Some((oid, kind, data))) => {
                    let Some(path) = paths_by_oid.get(&oid) else {
                        continue;
                    };
                    if kind == "missing" {
                        report.errors.push(format!("blob missing for {path}"));
                        continue;
                    }
                    match gate.check(&data) {
                        Ok(()) => {
                            let target = part.join(path);
                            match write_file(&target, &data).await {
                                Ok(()) => report.accepted.push(path.clone()),
                                Err(e) if concerns_every_file(&e) => {
                                    failure = Some(e.into());
                                    break;
                                }
                                Err(e) => report.errors.push(format!("write {path}: {e}")),
                            }
                        }
                        Err(reason) => report.rejected.push(FileRejection {
                            path: path.clone(),
                            reason,
                        }),
                    }
                }
                Ok(None) => {
                    failure = Some(crate::Error::StreamTruncated);
                    break;
                }
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        if failure.is_some() {
            break;
        }
    }
    drop(stdin);
    if let Some(e) = failure {
        // It may still wait for someone to read the files it was asked for.
        let _ = child.kill().await;
        return Err(e);
    }
    let status = child.wait().await?;
    if !status.success() {
        return Err(crate::Error::Git {
            context: "cat-file --batch".into(),
            stderr: format!("exit status {status}"),
        });
    }
    drop_files(work_dir).await?;
    tokio::fs::rename(&part, work_dir).await?;
    Ok(())
}

async fn write_file(target: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(target, data).await
}

/// A full disk is not about one file: the sync has failed and is to be done
/// again. A name that this disk cannot hold leaves out that file only.
fn concerns_every_file(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    // By number: the disk does not answer (5) or is gone (6, 19), too many
    // open files (23, 24).
    matches!(
        e.kind(),
        StorageFull | QuotaExceeded | ReadOnlyFilesystem | PermissionDenied | OutOfMemory | StaleNetworkFileHandle | TimedOut
    ) || matches!(e.raw_os_error(), Some(5 | 6 | 19 | 23 | 24))
}

async fn read_frame(
    reader: &mut BufReader<tokio::process::ChildStdout>,
) -> Result<Option<(String, String, Vec<u8>)>> {
    let mut header = String::new();
    if reader.read_line(&mut header).await? == 0 {
        return Ok(None);
    }
    let fields: Vec<&str> = header.split_whitespace().collect();
    if fields.len() == 2 && fields[1] == "missing" {
        return Ok(Some((fields[0].to_string(), "missing".to_string(), Vec::new())));
    }
    if fields.len() < 3 {
        return Err(crate::Error::StreamTruncated);
    }
    let size: usize = fields[2].parse().map_err(|_| crate::Error::StreamTruncated)?;
    let mut data = vec![0u8; size];
    reader.read_exact(&mut data).await?;
    let mut newline = [0u8; 1];
    reader.read_exact(&mut newline).await?;
    Ok(Some((fields[0].to_string(), fields[1].to_string(), data)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_disk_fails_the_sync_and_a_bad_name_does_not() {
        let e = std::io::Error::from_raw_os_error;
        for code in [28, 13, 30, 5, 6, 12, 19, 24] {
            assert!(concerns_every_file(&e(code)), "{code}");
        }
        for code in [2, 17, 20, 21, 22, 36, 63, 84, 92] {
            assert!(!concerns_every_file(&e(code)), "{code}");
        }
    }

    #[test]
    fn repo_name_extraction() {
        assert_eq!(
            repo_name_from_url("https://github.com/octocat/Hello-World"),
            "Hello-World"
        );
        assert_eq!(
            repo_name_from_url("https://github.com/octocat/Hello-World.git/"),
            "Hello-World"
        );
        assert_eq!(repo_name_from_url("file:///tmp/fixtures/alpha"), "alpha");
    }

    #[test]
    fn safe_paths() {
        assert!(safe_rel_path("src/main.rs"));
        assert!(safe_rel_path("a/b/c.txt"));
        assert!(!safe_rel_path("../escape.rs"));
        assert!(!safe_rel_path("/abs/path.rs"));
        assert!(!safe_rel_path("a//b"));
        assert!(!safe_rel_path("back\\slash"));
    }
}
