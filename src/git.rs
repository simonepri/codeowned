use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use tempfile::TempDir;

use crate::core::files::{is_ownership_path, OwnershipFiles};

pub fn validate_sha(sha: &str) -> Result<()> {
    if !(sha.len() == 40 || sha.len() == 64) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid git SHA: {sha:?}");
    }
    Ok(())
}

pub fn validate_git_arg(arg: &str, label: &str) -> Result<()> {
    if arg.is_empty() || arg.starts_with('-') || arg.bytes().any(|b| matches!(b, 0 | b'\n' | b'\r'))
    {
        bail!("invalid {label}: {arg:?}");
    }
    Ok(())
}

pub fn remote_url(repo: &str) -> Result<String> {
    validate_git_arg(repo, "repository")?;
    let env = std::env::var("GITHUB_SERVER_URL").unwrap_or_default();
    let base = if env.trim().is_empty() {
        "https://github.com"
    } else {
        env.trim_end_matches('/')
    };
    validate_git_arg(base, "GITHUB_SERVER_URL")?;
    Ok(format!("{base}/{repo}.git"))
}

pub fn find_repo_root(start: &Path) -> Result<PathBuf> {
    let out = run_git(start, &["rev-parse", "--show-toplevel"], None, None)?;
    Ok(PathBuf::from(
        String::from_utf8(out)?.trim_end_matches(['\r', '\n']),
    ))
}

pub fn list_tracked_files(repo_root: &Path) -> Result<Vec<String>> {
    nul_paths(&run_git(repo_root, &["ls-files", "-z"], None, None)?)
}

/// Loads all `owners.toml`, `OWNERS`, `*_OWNERS`, and `OWNERS_*` files from the local checkout.
pub fn load_from_checkout(repo_root: &Path) -> Result<OwnershipFiles> {
    let args = [
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ];
    let out = run_git(repo_root, &args, None, None)?;
    let paths: BTreeSet<_> = nul_paths(&out)?
        .into_iter()
        .filter(|p| is_ownership_path(p))
        .collect();
    let mut files = OwnershipFiles::default();
    for rel in paths {
        let full = repo_root.join(&rel);
        let meta = fs::symlink_metadata(&full).with_context(|| format!("failed to stat {rel}"))?;
        if meta.file_type().is_symlink() {
            files.insert_non_regular(rel, "symlink");
        } else if meta.is_dir() {
            files.insert_non_regular(rel, "directory");
        } else if !meta.is_file() {
            files.insert_non_regular(rel, "non-regular file");
        } else {
            let text = fs::read_to_string(&full).with_context(|| format!("read {rel}"))?;
            files.insert_regular(rel, text);
        }
    }
    Ok(files)
}

/// Temporary bare Git repository used by `codeowned check` without a working tree.
pub struct BareRepo {
    _dir: TempDir,
    path: PathBuf,
    auth: Option<String>,
}

impl BareRepo {
    pub fn init(token: &str) -> Result<Self> {
        let dir = TempDir::new()?;
        run_git(dir.path(), &["init", "--bare"], None, None)?;
        let auth = (!token.is_empty()).then(|| {
            let raw = format!("x-access-token:{token}");
            format!("Authorization: Basic {}", encode_base64(raw.as_bytes()))
        });
        Ok(Self {
            path: dir.path().to_path_buf(),
            _dir: dir,
            auth,
        })
    }

    pub fn fetch_commits(&self, remote: &str, shas: &[&str]) -> Result<()> {
        validate_git_arg(remote, "remote URL")?;
        if shas.is_empty() {
            return Ok(());
        }
        for sha in shas {
            validate_sha(sha)?;
        }
        let mut args = vec![
            "fetch",
            "--no-tags",
            "--depth=1",
            "--filter=blob:none",
            "--",
            remote,
        ];
        args.extend_from_slice(shas);
        run_git(&self.path, &args, None, self.auth_for(remote))?;
        Ok(())
    }

    pub fn diff_tree(&self, base_sha: &str, head_sha: &str) -> Result<Vec<String>> {
        validate_sha(base_sha)?;
        validate_sha(head_sha)?;
        if base_sha.eq_ignore_ascii_case(head_sha) {
            return Ok(Vec::new());
        }
        let args = ["diff-tree", "-r", "-z", "--no-renames", base_sha, head_sha];
        let out = self.git(&args)?;
        let mut paths = BTreeSet::new();
        let mut fields = out.split(|&b| b == 0);
        while let Some(meta) = fields.next() {
            if meta.starts_with(b":") {
                let path = fields.next().context("truncated git diff-tree record")?;
                paths.insert(std::str::from_utf8(path)?.to_string());
            }
        }
        Ok(paths.into_iter().collect())
    }

    pub fn load_from_commit(&self, remote: &str, sha: &str) -> Result<OwnershipFiles> {
        validate_git_arg(remote, "remote URL")?;
        validate_sha(sha)?;
        let ls = self.git(&["ls-tree", "-r", "-z", sha])?;
        let mut files = OwnershipFiles::default();
        let mut blobs = Vec::new();
        for raw in ls.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            let (meta, path) = std::str::from_utf8(raw)?
                .split_once('\t')
                .context("unexpected ls-tree")?;
            if !is_ownership_path(path) {
                continue;
            }
            let mut p = meta.split_whitespace();
            let (Some(mode), Some(kind), Some(oid)) = (p.next(), p.next(), p.next()) else {
                bail!("unexpected ls-tree metadata: {meta:?}");
            };
            match (mode, kind) {
                ("120000", _) => files.insert_non_regular(path, "symlink"),
                ("160000", _) | (_, "commit") => files.insert_non_regular(path, "submodule"),
                (_, "tree") => files.insert_non_regular(path, "directory"),
                (_, "blob") => blobs.push((path.to_string(), oid.to_string())),
                _ => files.insert_non_regular(path, format!("mode {mode}")),
            }
        }
        if blobs.is_empty() {
            return Ok(files);
        }

        let unique: BTreeSet<&str> = blobs.iter().map(|(_, o)| o.as_str()).collect();
        let mut oid_bytes = Vec::new();
        for o in &unique {
            oid_bytes.extend_from_slice(o.as_bytes());
            oid_bytes.push(b'\n');
        }
        let check = self.git_in(&["cat-file", "--batch-check"], &oid_bytes)?;
        let mut missing = Vec::new();
        for line in String::from_utf8_lossy(&check).lines() {
            let mut p = line.split_whitespace();
            if let (Some(oid), Some("missing")) = (p.next(), p.next()) {
                missing.extend_from_slice(oid.as_bytes());
                missing.push(b'\n');
            }
        }
        if !missing.is_empty() {
            let args = ["fetch", "--no-tags", "--depth=1", "--stdin", remote];
            run_git(&self.path, &args, Some(&missing), self.auth_for(remote))?;
        }
        let batch = self.git_in(&["cat-file", "--batch"], &oid_bytes)?;
        let contents = parse_cat_file_batch(&batch)?;
        for (path, oid) in blobs {
            let bytes = contents.get(&oid).context("missing fetched blob")?;
            let text = String::from_utf8(bytes.clone())
                .with_context(|| format!("{path}: invalid UTF-8"))?;
            files.insert_regular(path, text);
        }
        Ok(files)
    }

    fn git(&self, args: &[&str]) -> Result<Vec<u8>> {
        run_git(&self.path, args, None, None)
    }

    fn git_in(&self, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>> {
        run_git(&self.path, args, Some(stdin), None)
    }

    fn auth_for(&self, remote: &str) -> Option<&str> {
        let http = remote.starts_with("https://") || remote.starts_with("http://");
        http.then_some(self.auth.as_deref()).flatten()
    }
}

fn run_git(dir: &Path, args: &[&str], stdin: Option<&[u8]>, auth: Option<&str>) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(h) = auth {
        cmd.env("GIT_CONFIG_COUNT", "1");
        cmd.env("GIT_CONFIG_KEY_0", "http.extraHeader");
        cmd.env("GIT_CONFIG_VALUE_0", h);
    }
    let out = if let Some(input) = stdin {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        child
            .stdin
            .take()
            .context("missing stdin")?
            .write_all(input)?;
        child.wait_with_output()?
    } else {
        cmd.output()?
    };
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

fn parse_cat_file_batch(stdout: &[u8]) -> Result<HashMap<String, Vec<u8>>> {
    let (mut blobs, mut pos) = (HashMap::new(), 0);
    while pos < stdout.len() {
        let nl = stdout[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .context("truncated batch header")?;
        let hdr = std::str::from_utf8(&stdout[pos..pos + nl])?;
        pos += nl + 1;
        let mut p = hdr.split_whitespace();
        let (Some(oid), Some(kind), Some(sz)) = (p.next(), p.next(), p.next()) else {
            bail!("unexpected git cat-file header: {hdr:?}");
        };
        if kind == "missing" {
            bail!("blob {oid} missing after fetch");
        }
        let size: usize = sz.parse()?;
        if pos + size + 1 > stdout.len() {
            bail!("truncated git cat-file body for {oid}");
        }
        blobs.insert(oid.into(), stdout[pos..pos + size].to_vec());
        pos += size + 1;
    }
    Ok(blobs)
}

fn nul_paths(stdout: &[u8]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for raw in stdout.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        out.push(std::str::from_utf8(raw)?.to_string());
    }
    Ok(out)
}

fn encode_base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.chunks(3) {
        let (b0, b1, b2) = (
            c[0] as u32,
            *c.get(1).unwrap_or(&0) as u32,
            *c.get(2).unwrap_or(&0) as u32,
        );
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}
