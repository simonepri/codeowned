use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{bail, Context, Result};
use tempfile::TempDir;

use crate::core::files::{is_ownership_path, OwnershipFiles};

/// Verifies that `sha` is a 40- or 64-character hexadecimal Git object ID.
pub fn validate_sha(sha: &str) -> Result<()> {
    if !(sha.len() == 40 || sha.len() == 64) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid git SHA: {sha:?}");
    }
    Ok(())
}

/// Rejects empty, option-like, or multiline untrusted Git CLI arguments.
pub fn validate_git_arg(arg: &str, label: &str) -> Result<()> {
    if arg.is_empty() || arg.starts_with('-') || arg.bytes().any(|b| matches!(b, 0 | b'\n' | b'\r'))
    {
        bail!("invalid {label}: {arg:?}");
    }
    Ok(())
}

/// Builds the base repository clone URL from `GITHUB_SERVER_URL` or `https://github.com`.
pub fn remote_url(repo: &str) -> Result<String> {
    validate_git_arg(repo, "repository")?;
    let env_url = std::env::var("GITHUB_SERVER_URL").unwrap_or_default();
    let base = if env_url.trim().is_empty() {
        "https://github.com"
    } else {
        env_url.trim_end_matches('/')
    };
    validate_git_arg(base, "GITHUB_SERVER_URL")?;
    Ok(format!("{base}/{repo}.git"))
}

/// Returns the Git repository top-level directory containing `start`.
pub fn find_repo_root(start: &Path) -> Result<PathBuf> {
    let output = run_git(start, &["rev-parse", "--show-toplevel"], None, None)?;
    let root = String::from_utf8(output)?;
    Ok(PathBuf::from(root.trim_end_matches(['\r', '\n'])))
}

/// Lists all tracked file paths relative to `repo_root`.
pub fn list_tracked_files(repo_root: &Path) -> Result<Vec<String>> {
    parse_nul_paths(&run_git(repo_root, &["ls-files", "-z"], None, None)?)
}

/// Loads all `owners.toml`, `OWNERS`, `*_OWNERS`, and `OWNERS_*` files from the local checkout.
/// Files deleted from the working tree without `git rm` are treated as missing.
pub fn load_from_checkout(repo_root: &Path) -> Result<OwnershipFiles> {
    let args = [
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ];
    let output = run_git(repo_root, &args, None, None)?;
    let paths: BTreeSet<String> = parse_nul_paths(&output)?
        .into_iter()
        .filter(|path| is_ownership_path(path))
        .collect();

    let mut files = OwnershipFiles::default();
    for rel_path in paths {
        read_checkout_entry(repo_root, &rel_path, &mut files)?;
    }
    Ok(files)
}

fn read_checkout_entry(repo_root: &Path, rel_path: &str, files: &mut OwnershipFiles) -> Result<()> {
    let full_path = repo_root.join(rel_path);
    let metadata = match fs::symlink_metadata(&full_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("failed to stat {rel_path}")),
    };
    if metadata.file_type().is_symlink() {
        files.insert_non_regular(rel_path, "symlink");
    } else if metadata.is_dir() {
        files.insert_non_regular(rel_path, "directory");
    } else if !metadata.is_file() {
        files.insert_non_regular(rel_path, "non-regular file");
    } else {
        match fs::read_to_string(&full_path) {
            Ok(text) => files.insert_regular(rel_path, text),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("failed to read {rel_path}")),
        }
    }
    Ok(())
}

/// Temporary bare Git repository used by `codeowned check` without a working tree.
pub struct BareRepo {
    _dir: TempDir,
    path: PathBuf,
    auth_header: Option<String>,
}

impl BareRepo {
    pub fn init(token: &str) -> Result<Self> {
        let dir = TempDir::new()?;
        run_git(dir.path(), &["init", "--bare"], None, None)?;
        let auth_header = (!token.is_empty()).then(|| {
            let credentials = format!("x-access-token:{token}");
            format!(
                "Authorization: Basic {}",
                encode_base64(credentials.as_bytes())
            )
        });
        Ok(Self {
            path: dir.path().to_path_buf(),
            _dir: dir,
            auth_header,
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
        let changes = self.raw_diff(base_sha, head_sha, &[])?;
        Ok(changes.into_iter().map(|change| change.path).collect())
    }

    /// Returns what changed in each of `paths`, in a form that ignores where in the file it is.
    /// Two equal patches make the same change to the same surrounding lines.
    pub fn file_patches(
        &self,
        remote: &str,
        from: &str,
        to: &str,
        paths: &[String],
    ) -> Result<HashMap<String, Vec<u8>>> {
        let changes = self.raw_diff(from, to, paths)?;
        if changes.is_empty() {
            return Ok(HashMap::new());
        }
        self.fetch_missing_blobs(remote, changes.iter().flat_map(|change| &change.blobs))?;
        let mut args = vec!["diff-tree", "-r", "-p", "--no-renames", "--no-ext-diff"];
        args.extend([
            "--no-textconv",
            "--no-color",
            "--full-index",
            from,
            to,
            "--",
        ]);
        args.extend(paths.iter().map(String::as_str));
        let patches = split_patches(&self.run_local(&args)?);
        // A file that turns into a symlink gives two patches.
        if patches.len() != changes.len() {
            bail!("unexpected number of patches from git diff-tree");
        }
        let names = changes.into_iter().map(|change| change.path);
        Ok(names.zip(patches).collect())
    }

    fn raw_diff(&self, from: &str, to: &str, paths: &[String]) -> Result<Vec<RawChange>> {
        let mut args = vec!["diff-tree", "-r", "-z", "--no-renames", from, to, "--"];
        args.extend(paths.iter().map(String::as_str));
        let output = self.run_local(&args)?;
        let mut changes = Vec::new();
        let mut fields = output.split(|&byte| byte == 0);
        while let Some(meta) = fields.next().filter(|meta| !meta.is_empty()) {
            let path = fields.next().context("truncated git diff-tree record")?;
            let meta: Vec<&str> = std::str::from_utf8(meta)?.split(' ').collect();
            let &[old_mode, new_mode, old, new, _] = meta.as_slice() else {
                bail!("unexpected git diff-tree record: {meta:?}");
            };
            let is_blob = |(mode, _): &(&str, &str)| !matches!(*mode, "000000" | "160000");
            let sides = [(old_mode.trim_start_matches(':'), old), (new_mode, new)];
            changes.push(RawChange {
                path: std::str::from_utf8(path)?.into(),
                blobs: sides
                    .into_iter()
                    .filter(is_blob)
                    .map(|(_, oid)| oid.into())
                    .collect(),
            });
        }
        Ok(changes)
    }

    /// Loads all ownership files at `commit_sha` via `ls-tree` + batch fetch/read.
    pub fn load_from_commit(&self, remote: &str, commit_sha: &str) -> Result<OwnershipFiles> {
        validate_git_arg(remote, "remote URL")?;
        validate_sha(commit_sha)?;
        let tree_out = self.run_local(&["ls-tree", "-r", "-z", commit_sha])?;
        let (mut files, blobs) = collect_tree_ownership_entries(&tree_out)?;
        if blobs.is_empty() {
            return Ok(files);
        }

        let oid_input = self.fetch_missing_blobs(remote, blobs.iter().map(|(_, oid)| oid))?;
        let batch_out = self.run_stdin(&["cat-file", "--batch"], &oid_input)?;
        let contents = parse_cat_file_batch(&batch_out)?;
        for (path, oid) in blobs {
            let bytes = contents.get(&oid).context("missing fetched blob")?;
            let text = String::from_utf8(bytes.clone())
                .with_context(|| format!("{path}: invalid UTF-8"))?;
            files.insert_regular(path, text);
        }
        Ok(files)
    }

    /// Makes `oids` available locally and returns them one per line, without duplicates.
    fn fetch_missing_blobs<'a>(
        &self,
        remote: &str,
        oids: impl Iterator<Item = &'a String>,
    ) -> Result<Vec<u8>> {
        let unique: BTreeSet<&str> = oids.map(String::as_str).collect();
        let oid_input = format_oid_lines(unique.into_iter());
        let missing = self.find_missing_oid_lines(&oid_input)?;
        if !missing.is_empty() {
            let args = ["fetch", "--no-tags", "--depth=1", "--stdin", remote];
            run_git(&self.path, &args, Some(&missing), self.auth_for(remote))?;
        }
        Ok(oid_input)
    }

    fn find_missing_oid_lines(&self, oid_input: &[u8]) -> Result<Vec<u8>> {
        let check_out = self.run_stdin(&["cat-file", "--batch-check"], oid_input)?;
        let mut missing = Vec::new();
        for line in String::from_utf8_lossy(&check_out).lines() {
            let mut parts = line.split_whitespace();
            if let (Some(oid), Some("missing")) = (parts.next(), parts.next()) {
                missing.extend_from_slice(oid.as_bytes());
                missing.push(b'\n');
            }
        }
        Ok(missing)
    }

    fn run_local(&self, args: &[&str]) -> Result<Vec<u8>> {
        run_git(&self.path, args, None, None)
    }

    fn run_stdin(&self, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>> {
        run_git(&self.path, args, Some(stdin), None)
    }

    fn auth_for(&self, remote: &str) -> Option<&str> {
        let is_http = remote.starts_with("https://") || remote.starts_with("http://");
        is_http.then_some(self.auth_header.as_deref()).flatten()
    }
}

/// One changed file, with its contents before and after.
struct RawChange {
    path: String,
    blobs: Vec<String>,
}

/// Splits `git diff-tree -p` output per file and drops line numbers and object names.
fn split_patches(output: &[u8]) -> Vec<Vec<u8>> {
    let mut patches: Vec<Vec<u8>> = Vec::new();
    let mut index_line: &[u8] = b"";
    for line in output.split_inclusive(|&byte| byte == b'\n') {
        if line.starts_with(b"diff --git ") {
            patches.push(Vec::new());
        }
        let Some(patch) = patches.last_mut() else {
            continue; // The commit name on the first line.
        };
        if line.starts_with(b"index ") {
            index_line = line;
        } else if line.starts_with(b"@@ ") {
            patch.extend_from_slice(b"@@\n");
        } else {
            if line.starts_with(b"Binary files ") {
                // Object names are all that tells two binary changes apart.
                patch.extend_from_slice(index_line);
            }
            patch.extend_from_slice(line);
        }
    }
    patches
}

fn collect_tree_ownership_entries(
    tree_out: &[u8],
) -> Result<(OwnershipFiles, Vec<(String, String)>)> {
    let mut files = OwnershipFiles::default();
    let mut blobs = Vec::new();
    for raw in tree_out
        .split(|&byte| byte == 0)
        .filter(|row| !row.is_empty())
    {
        let line = std::str::from_utf8(raw)?;
        let (meta, path) = line.split_once('\t').context("unexpected ls-tree")?;
        if !is_ownership_path(path) {
            continue;
        }
        let mut parts = meta.split_whitespace();
        let (Some(mode), Some(kind), Some(oid)) = (parts.next(), parts.next(), parts.next()) else {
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
    Ok((files, blobs))
}

fn format_oid_lines<'a>(oids: impl Iterator<Item = &'a str>) -> Vec<u8> {
    let mut buf = Vec::new();
    for oid in oids {
        buf.extend_from_slice(oid.as_bytes());
        buf.push(b'\n');
    }
    buf
}

fn run_git(dir: &Path, args: &[&str], stdin: Option<&[u8]>, auth: Option<&str>) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        // Asking whether an object exists must not download it, one request per object.
        .env("GIT_NO_LAZY_FETCH", "1");
    if let Some(header) = auth {
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env("GIT_CONFIG_VALUE_0", header);
    }
    let output = if let Some(input) = stdin {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        let mut pipe = child.stdin.take().context("missing stdin")?;
        // Write while reading the output. Otherwise both sides wait forever once the pipes fill up.
        thread::scope(|scope| {
            let writer = scope.spawn(move || pipe.write_all(input));
            let output = child.wait_with_output()?;
            // If Git failed early, its own error says more than the broken pipe.
            if output.status.success() {
                writer.join().unwrap()?;
            }
            anyhow::Ok(output)
        })?
    } else {
        cmd.output()?
    };
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn parse_cat_file_batch(stdout: &[u8]) -> Result<HashMap<String, Vec<u8>>> {
    let mut blobs = HashMap::new();
    let mut offset = 0;
    while offset < stdout.len() {
        let nl = stdout[offset..]
            .iter()
            .position(|&byte| byte == b'\n')
            .context("truncated batch header")?;
        let header = std::str::from_utf8(&stdout[offset..offset + nl])?;
        offset += nl + 1;
        let mut parts = header.split_whitespace();
        let (Some(oid), Some(kind), Some(size_str)) = (parts.next(), parts.next(), parts.next())
        else {
            bail!("unexpected git cat-file header: {header:?}");
        };
        if kind == "missing" {
            bail!("blob {oid} missing after fetch");
        }
        let size: usize = size_str.parse()?;
        if offset + size + 1 > stdout.len() {
            bail!("truncated git cat-file body for {oid}");
        }
        blobs.insert(oid.into(), stdout[offset..offset + size].to_vec());
        offset += size + 1;
    }
    Ok(blobs)
}

fn parse_nul_paths(stdout: &[u8]) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    for raw in stdout
        .split(|&byte| byte == 0)
        .filter(|row| !row.is_empty())
    {
        paths.push(std::str::from_utf8(raw)?.to_string());
    }
    Ok(paths)
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let n = ((chunk[0] as u32) << 16)
            | ((*chunk.get(1).unwrap_or(&0) as u32) << 8)
            | (*chunk.get(2).unwrap_or(&0) as u32);
        encoded.push(TABLE[((n >> 18) & 63) as usize] as char);
        encoded.push(TABLE[((n >> 12) & 63) as usize] as char);
        encoded.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::split_patches;

    #[test]
    fn patches_ignore_line_numbers_but_tell_binary_changes_apart() {
        let text = |line: &str| {
            format!("diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n@@ -{line} +{line} @@ fn\n-index 1\n+index 2\n")
        };
        let both = format!("{}{}", text("1"), text("90"));
        let patches = split_patches(both.as_bytes());
        assert_eq!(patches.len(), 2);
        assert_eq!(patches[0], patches[1]);
        assert!(patches[0].ends_with(b"@@\n-index 1\n+index 2\n"));

        let binary = |new: &str| {
            let patch = format!(
                "diff --git a/x b/x\nindex 1..{new} 100644\nBinary files a/x and b/x differ\n"
            );
            split_patches(patch.as_bytes())
        };
        assert_ne!(binary("2"), binary("3"));
    }
}
