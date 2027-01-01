use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::Args;
use serde::Serialize;

use crate::core::config::Config;
use crate::core::ownership::{FileRead, FileReader, OwnershipResolver};
use crate::git::{find_repo_root, LocalFileReader};

#[derive(Args)]
pub struct WhoArgs {
    /// Repository file path (relative to current directory or repository root).
    pub path: String,
    /// Output result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
struct WhoJson<'a> {
    path: &'a str,
    restricted_by: Option<&'a str>,
    wildcard: bool,
    unowned: bool,
    noparent: Option<WhoNoParentJson<'a>>,
    owners: Vec<WhoOwnerJson<'a>>,
    warnings: &'a [String],
}

#[derive(Serialize)]
struct WhoNoParentJson<'a> {
    file: &'a str,
    line: Option<usize>,
    per_file: bool,
}

#[derive(Serialize)]
struct WhoOwnerJson<'a> {
    owner: String,
    kind: &'static str,
    file: &'a str,
    line: usize,
    imported_from: Option<&'a str>,
}

pub fn run(args: WhoArgs) -> Result<ExitCode> {
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let repo_root = find_repo_root(&cwd)?;
    let repo_path = resolve_target_path(&repo_root, &cwd, &args.path)?;

    let reader = LocalFileReader::new(repo_root);
    let config = match reader
        .read_file("owners.toml")
        .map_err(|e| anyhow::anyhow!("{e}"))?
    {
        FileRead::Found(text) => Config::parse(&text).map_err(|e| anyhow::anyhow!("{e}"))?,
        FileRead::Missing => Config::default(),
        FileRead::NotRegularFile { kind } => {
            bail!("owners.toml is a {kind}, expected a regular file");
        }
    };

    let mut resolver = OwnershipResolver::new(&reader, &config);
    let fo = resolver
        .resolve(&repo_path)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let min_layer = fo.grants.iter().map(|g| g.layer_index).min();

    if args.json {
        let mut seen = BTreeSet::new();
        let mut owners = Vec::new();
        for g in &fo.grants {
            let owner_str = g.owner.to_string();
            let kind = if fo.restricted_by.is_some() || Some(g.layer_index) == min_layer {
                "direct"
            } else {
                "parent"
            };
            if seen.insert((owner_str.clone(), kind, g.owners_file.clone(), g.line)) {
                owners.push(WhoOwnerJson {
                    owner: owner_str,
                    kind,
                    file: &g.owners_file,
                    line: g.line,
                    imported_from: g.imported_from.as_deref(),
                });
            }
        }
        let payload = WhoJson {
            path: &fo.path,
            restricted_by: fo.restricted_by.as_deref(),
            wildcard: fo.has_wildcard(),
            unowned: !fo.is_covered(),
            noparent: fo.noparent.as_ref().map(|n| WhoNoParentJson {
                file: &n.owners_file,
                line: n.line,
                per_file: n.per_file,
            }),
            owners,
            warnings: &fo.warnings,
        };
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(ExitCode::SUCCESS);
    }

    println!("File: {}", fo.path);
    if let Some(restricted) = &fo.restricted_by {
        println!("Restricted by: owners.toml -> {restricted}");
    }
    if fo.has_wildcard() {
        println!("Owners: * (anyone; no review required)");
    } else if !fo.is_covered() {
        println!("Owners: (unowned)");
    } else {
        let mut printed = BTreeSet::new();
        for g in &fo.grants {
            let owner_str = g.owner.to_string();
            let kind = if fo.restricted_by.is_some() || Some(g.layer_index) == min_layer {
                "direct"
            } else {
                "parent"
            };
            if !printed.insert((owner_str.clone(), g.owners_file.clone(), g.line)) {
                continue;
            }
            match &g.imported_from {
                Some(imp) => println!(
                    "  {owner_str} [{kind}] ({}:{}, imported by {imp})",
                    g.owners_file, g.line
                ),
                None => println!("  {owner_str} [{kind}] ({}:{})", g.owners_file, g.line),
            }
        }
    }
    if let Some(np) = &fo.noparent {
        match np.line {
            Some(line) => println!(
                "Stopped inheritance: {}:{} (per-file set noparent)",
                np.owners_file, line
            ),
            None => println!("Stopped inheritance: {} (set noparent)", np.owners_file),
        }
    }
    for w in &fo.warnings {
        eprintln!("warning: {w}");
    }
    Ok(ExitCode::SUCCESS)
}

pub fn resolve_target_path(repo_root: &Path, cwd: &Path, raw: &str) -> Result<String> {
    let root_canon = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let cwd_canon = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let candidate = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        cwd_canon.join(raw)
    };
    let cleaned = normalize_lexical(&candidate);
    let rel = cleaned.strip_prefix(&root_canon).with_context(|| {
        format!(
            "path {raw:?} is outside repository root {}",
            repo_root.display()
        )
    })?;
    let s = rel.to_string_lossy().replace('\\', "/");
    if s.is_empty() {
        bail!("path {raw:?} points to repository root");
    }
    Ok(s)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}
