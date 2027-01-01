use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use tempfile::TempDir;

use crate::core::ownership::{FileRead, FileReader, ReadError};

/// Validates that a Git object SHA is 40 or 64 hex characters.
pub fn validate_sha(sha: &str) -> Result<()> {
    let valid_len = sha.len() == 40 || sha.len() == 64;
    if !valid_len || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid git SHA: {sha:?}");
    }
    Ok(())
}

/// Validates a branch name, ref, or URL coming from a pull request so it cannot act as an option.
pub fn validate_git_arg(arg: &str, label: &str) -> Result<()> {
    if arg.is_empty()
        || arg.starts_with('-')
        || arg.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
    {
        bail!("invalid {label}: {arg:?}");
    }
    Ok(())
}

/// Finds the Git repository root from `start` (works from any subdirectory).
pub fn find_repo_root(start: &Path) -> Result<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(start)
        .args(["rev-parse", "--show-toplevel"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .context("failed to invoke git rev-parse")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("not inside a git repository: {}", stderr.trim());
    }
    let root = String::from_utf8(output.stdout)
        .context("non-UTF-8 repository root path")?
        .trim_end_matches(['\r', '\n'])
        .to_string();
    Ok(PathBuf::from(root))
}

/// Lists all tracked files in a local Git checkout using NUL-delimited output.
pub fn list_tracked_files(repo_root: &Path) -> Result<Vec<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["ls-files", "-z"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .context("failed to invoke git ls-files")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git ls-files failed: {}", stderr.trim());
    }
    parse_nul_paths(&output.stdout)
}

/// `FileReader` backed by a local working directory checkout.
pub struct LocalFileReader {
    root: PathBuf,
}

impl LocalFileReader {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

impl FileReader for LocalFileReader {
    fn read_file(&self, repo_relative_path: &str) -> std::result::Result<FileRead, ReadError> {
        let rel = repo_relative_path.trim_start_matches('/');
        if rel.is_empty() || rel.split('/').any(|s| s == "..") {
            return Err(ReadError {
                path: repo_relative_path.to_string(),
                message: "invalid repository-relative path".to_string(),
            });
        }
        let full = self.root.join(rel);
        let meta = match fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(FileRead::Missing),
            Err(err) => {
                return Err(ReadError {
                    path: repo_relative_path.to_string(),
                    message: err.to_string(),
                });
            }
        };
        if meta.file_type().is_symlink() {
            return Ok(FileRead::NotRegularFile {
                kind: "symlink".to_string(),
            });
        }
        if meta.is_dir() {
            return Ok(FileRead::NotRegularFile {
                kind: "directory".to_string(),
            });
        }
        if !meta.is_file() {
            return Ok(FileRead::NotRegularFile {
                kind: "non-regular file".to_string(),
            });
        }
        fs::read_to_string(&full)
            .map(FileRead::Found)
            .map_err(|err| ReadError {
                path: repo_relative_path.to_string(),
                message: err.to_string(),
            })
    }
}

/// Temporary bare Git repository used by `codeowned check` without a working tree.
pub struct BareRepo {
    _dir: TempDir,
    path: PathBuf,
    auth_header: Option<String>,
}

impl BareRepo {
    pub fn init(token: &str) -> Result<Self> {
        let dir = TempDir::new().context("failed to create temporary git directory")?;
        let status = Command::new("git")
            .arg("init")
            .arg("--bare")
            .arg(dir.path())
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .status()
            .context("failed to invoke git init --bare")?;
        if !status.success() {
            bail!("git init --bare failed");
        }
        let auth_header = if token.is_empty() {
            None
        } else {
            let encoded = encode_base64(format!("x-access-token:{token}").as_bytes());
            Some(format!("Authorization: Basic {encoded}"))
        };
        Ok(Self {
            path: dir.path().to_path_buf(),
            _dir: dir,
            auth_header,
        })
    }

    pub fn fetch_commits(&self, remote_url: &str, shas: &[&str]) -> Result<()> {
        validate_git_arg(remote_url, "remote URL")?;
        if shas.is_empty() {
            return Ok(());
        }
        for sha in shas {
            validate_sha(sha)?;
        }
        let mut cmd = self.base_git_cmd(remote_url);
        cmd.args([
            "fetch",
            "--no-tags",
            "--depth=1",
            "--filter=blob:none",
            "--",
        ])
        .arg(remote_url)
        .args(shas);
        run_checked(cmd, "git fetch commits")?;
        Ok(())
    }

    pub fn fetch_blobs(&self, remote_url: &str, oids: &[String]) -> Result<()> {
        validate_git_arg(remote_url, "remote URL")?;
        if oids.is_empty() {
            return Ok(());
        }
        for oid in oids {
            validate_sha(oid)?;
        }
        for chunk in oids.chunks(250) {
            let mut cmd = self.base_git_cmd(remote_url);
            cmd.args(["fetch", "--no-tags", "--depth=1", "--"])
                .arg(remote_url)
                .args(chunk);
            run_checked(cmd, "git fetch blobs")?;
        }
        Ok(())
    }

    pub fn diff_tree(&self, base_sha: &str, head_sha: &str) -> Result<Vec<String>> {
        validate_sha(base_sha)?;
        validate_sha(head_sha)?;
        if base_sha.eq_ignore_ascii_case(head_sha) {
            return Ok(Vec::new());
        }
        let mut cmd = self.local_git_cmd();
        cmd.args(["diff-tree", "-r", "-z", "--no-renames", base_sha, head_sha]);
        let output = run_checked(cmd, "git diff-tree")?;
        parse_diff_tree_paths(&output.stdout)
    }

    pub fn list_all_tree_paths(&self, commit_sha: &str) -> Result<Vec<String>> {
        validate_sha(commit_sha)?;
        let mut cmd = self.local_git_cmd();
        cmd.args(["ls-tree", "-r", "-z", "--name-only", commit_sha]);
        let output = run_checked(cmd, "git ls-tree -r")?;
        parse_nul_paths(&output.stdout)
    }

    fn base_git_cmd(&self, remote_url: &str) -> Command {
        let mut cmd = self.local_git_cmd();
        let is_http = remote_url.starts_with("https://") || remote_url.starts_with("http://");
        if is_http {
            if let Some(header) = &self.auth_header {
                cmd.env("GIT_CONFIG_COUNT", "1")
                    .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                    .env("GIT_CONFIG_VALUE_0", header);
            }
        }
        cmd
    }

    fn local_git_cmd(&self) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&self.path)
            .env("GIT_TERMINAL_PROMPT", "0");
        cmd
    }
}

/// `FileReader` backed by a commit in a partial-clone `BareRepo`, batching `ls-tree` and blob reads.
pub struct GitTreeReader<'a> {
    repo: &'a BareRepo,
    remote_url: String,
    commit_sha: String,
    cache: RefCell<HashMap<String, FileRead>>,
}

impl<'a> GitTreeReader<'a> {
    pub fn new(repo: &'a BareRepo, remote_url: &str, commit_sha: &str) -> Result<Self> {
        validate_git_arg(remote_url, "remote URL")?;
        validate_sha(commit_sha)?;
        Ok(Self {
            repo,
            remote_url: remote_url.to_string(),
            commit_sha: commit_sha.to_string(),
            cache: RefCell::new(HashMap::new()),
        })
    }

    pub fn commit_sha(&self) -> &str {
        &self.commit_sha
    }

    /// Queries `ls-tree` for `paths`, fetches any missing regular blobs in one batch, and reads
    /// them with `git cat-file --batch`.
    pub fn prefetch(&self, paths: &[String]) -> std::result::Result<(), ReadError> {
        let uncached: Vec<String> = {
            let cache = self.cache.borrow();
            let mut set = BTreeSet::new();
            for p in paths {
                let norm = p.trim_start_matches('/');
                if !norm.is_empty() && !cache.contains_key(norm) {
                    set.insert(norm.to_string());
                }
            }
            set.into_iter().collect()
        };
        if uncached.is_empty() {
            return Ok(());
        }

        let mut pending_blobs: Vec<(String, String)> = Vec::new();
        let mut found_paths = BTreeSet::new();

        for chunk in uncached.chunks(500) {
            let mut cmd = self.repo.local_git_cmd();
            cmd.args(["ls-tree", "-z", &self.commit_sha, "--"])
                .args(chunk);
            let output = run_checked(cmd, "git ls-tree").map_err(|err| ReadError {
                path: chunk.first().cloned().unwrap_or_default(),
                message: err.to_string(),
            })?;

            for entry in parse_ls_tree_entries(&output.stdout).map_err(|err| ReadError {
                path: chunk.first().cloned().unwrap_or_default(),
                message: err.to_string(),
            })? {
                found_paths.insert(entry.path.clone());
                match (entry.mode.as_str(), entry.obj_type.as_str()) {
                    ("120000", _) => {
                        self.cache.borrow_mut().insert(
                            entry.path,
                            FileRead::NotRegularFile {
                                kind: "symlink".to_string(),
                            },
                        );
                    }
                    ("160000", _) | (_, "commit") => {
                        self.cache.borrow_mut().insert(
                            entry.path,
                            FileRead::NotRegularFile {
                                kind: "submodule".to_string(),
                            },
                        );
                    }
                    (_, "tree") => {
                        self.cache.borrow_mut().insert(
                            entry.path,
                            FileRead::NotRegularFile {
                                kind: "directory".to_string(),
                            },
                        );
                    }
                    (_, "blob") => {
                        pending_blobs.push((entry.path, entry.oid));
                    }
                    _ => {
                        self.cache.borrow_mut().insert(
                            entry.path,
                            FileRead::NotRegularFile {
                                kind: format!("mode {}", entry.mode),
                            },
                        );
                    }
                }
            }
        }

        {
            let mut cache = self.cache.borrow_mut();
            for p in &uncached {
                if !found_paths.contains(p) {
                    cache.insert(p.clone(), FileRead::Missing);
                }
            }
        }

        if pending_blobs.is_empty() {
            return Ok(());
        }

        let unique_oids: Vec<String> = pending_blobs
            .iter()
            .map(|(_, oid)| oid.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let missing_oids = self
            .find_missing_oids(&unique_oids)
            .map_err(|err| ReadError {
                path: pending_blobs[0].0.clone(),
                message: err.to_string(),
            })?;

        if !missing_oids.is_empty() {
            self.repo
                .fetch_blobs(&self.remote_url, &missing_oids)
                .map_err(|err| ReadError {
                    path: pending_blobs[0].0.clone(),
                    message: err.to_string(),
                })?;
        }

        let blob_contents = self
            .read_blobs_batch(&unique_oids)
            .map_err(|err| ReadError {
                path: pending_blobs[0].0.clone(),
                message: err.to_string(),
            })?;

        let mut cache = self.cache.borrow_mut();
        for (path, oid) in pending_blobs {
            let bytes = blob_contents.get(&oid).ok_or_else(|| ReadError {
                path: path.clone(),
                message: format!("missing blob object {oid}"),
            })?;
            let text = String::from_utf8(bytes.clone()).map_err(|err| ReadError {
                path: path.clone(),
                message: format!("file is not valid UTF-8: {err}"),
            })?;
            cache.insert(path, FileRead::Found(text));
        }

        Ok(())
    }

    fn find_missing_oids(&self, oids: &[String]) -> Result<Vec<String>> {
        let mut child = self
            .repo
            .local_git_cmd()
            .args(["cat-file", "--batch-check"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to spawn git cat-file --batch-check")?;

        {
            let mut stdin = child.stdin.take().context("missing stdin")?;
            for oid in oids {
                writeln!(stdin, "{oid}")?;
            }
        }

        let output = child.wait_with_output()?;
        if !output.status.success() {
            bail!(
                "git cat-file --batch-check failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let mut missing = Vec::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let mut parts = line.split_whitespace();
            if let (Some(oid), Some(status)) = (parts.next(), parts.next()) {
                if status == "missing" {
                    missing.push(oid.to_string());
                }
            }
        }
        Ok(missing)
    }

    fn read_blobs_batch(&self, oids: &[String]) -> Result<HashMap<String, Vec<u8>>> {
        let mut child = self
            .repo
            .local_git_cmd()
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to spawn git cat-file --batch")?;

        {
            let mut stdin = child.stdin.take().context("missing stdin")?;
            for oid in oids {
                writeln!(stdin, "{oid}")?;
            }
        }

        let output = child.wait_with_output()?;
        if !output.status.success() {
            bail!(
                "git cat-file --batch failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        parse_cat_file_batch(&output.stdout)
    }
}

impl FileReader for GitTreeReader<'_> {
    fn read_file(&self, repo_relative_path: &str) -> std::result::Result<FileRead, ReadError> {
        let norm = repo_relative_path.trim_start_matches('/');
        if let Some(cached) = self.cache.borrow().get(norm) {
            return Ok(cached.clone());
        }
        self.prefetch(&[norm.to_string()])?;
        Ok(self
            .cache
            .borrow()
            .get(norm)
            .cloned()
            .unwrap_or(FileRead::Missing))
    }
}

struct LsTreeEntry {
    mode: String,
    obj_type: String,
    oid: String,
    path: String,
}

fn parse_ls_tree_entries(stdout: &[u8]) -> Result<Vec<LsTreeEntry>> {
    let mut entries = Vec::new();
    for raw in stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let s = std::str::from_utf8(raw).context("non-UTF-8 ls-tree path")?;
        let Some((meta, path)) = s.split_once('\t') else {
            bail!("unexpected ls-tree output: {s:?}");
        };
        let mut parts = meta.split_whitespace();
        let (Some(mode), Some(obj_type), Some(oid)) = (parts.next(), parts.next(), parts.next())
        else {
            bail!("unexpected ls-tree metadata: {meta:?}");
        };
        entries.push(LsTreeEntry {
            mode: mode.to_string(),
            obj_type: obj_type.to_string(),
            oid: oid.to_string(),
            path: path.to_string(),
        });
    }
    Ok(entries)
}

fn parse_diff_tree_paths(stdout: &[u8]) -> Result<Vec<String>> {
    let mut paths = BTreeSet::new();
    let mut fields = stdout.split(|&b| b == 0);
    while let Some(meta) = fields.next() {
        if meta.is_empty() {
            continue;
        }
        // Without rename detection, every record is `:... status\0path\0`.
        if meta.starts_with(b":") {
            let Some(path_bytes) = fields.next() else {
                bail!("truncated git diff-tree record");
            };
            let path = std::str::from_utf8(path_bytes)
                .context("non-UTF-8 path in git diff-tree")?
                .to_string();
            paths.insert(path);
        }
    }
    Ok(paths.into_iter().collect())
}

fn parse_cat_file_batch(stdout: &[u8]) -> Result<HashMap<String, Vec<u8>>> {
    let mut blobs = HashMap::new();
    let mut pos = 0;
    while pos < stdout.len() {
        let Some(nl_rel) = stdout[pos..].iter().position(|&b| b == b'\n') else {
            bail!("truncated git cat-file header");
        };
        let header = std::str::from_utf8(&stdout[pos..pos + nl_rel])
            .context("non-UTF-8 git cat-file header")?;
        pos += nl_rel + 1;

        let mut parts = header.split_whitespace();
        let (Some(oid), Some(kind), Some(size_str)) = (parts.next(), parts.next(), parts.next())
        else {
            bail!("unexpected git cat-file header: {header:?}");
        };
        if kind == "missing" {
            bail!("blob {oid} missing after fetch");
        }
        let size: usize = size_str
            .parse()
            .with_context(|| format!("invalid blob size {size_str:?}"))?;
        if pos + size + 1 > stdout.len() {
            bail!("truncated git cat-file body for {oid}");
        }
        blobs.insert(oid.to_string(), stdout[pos..pos + size].to_vec());
        pos += size + 1; // skip trailing LF
    }
    Ok(blobs)
}

fn parse_nul_paths(stdout: &[u8]) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    for raw in stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let p = std::str::from_utf8(raw).context("non-UTF-8 path in git output")?;
        paths.push(p.to_string());
    }
    Ok(paths)
}

fn run_checked(mut cmd: Command, desc: &str) -> Result<std::process::Output> {
    let output = cmd
        .output()
        .with_context(|| format!("failed to run {desc}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{desc} failed: {}", stderr.trim());
    }
    Ok(output)
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}
