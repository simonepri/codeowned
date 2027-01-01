use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::Args;
use serde_json::json;

use crate::core::config::Config;
use crate::core::ownership::OwnershipResolver;
use crate::git::{find_repo_root, load_from_checkout};

#[derive(Args)]
pub struct WhoArgs {
    /// Repository file path (relative to current directory or repository root).
    pub path: String,
    /// Output result as JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn run(args: WhoArgs) -> Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let root = find_repo_root(&cwd)?;
    let repo_path = resolve_target_path(&root, &cwd, &args.path)?;
    let files = load_from_checkout(&root)?;
    let cfg = files
        .read_regular("owners.toml")?
        .map(Config::parse)
        .transpose()?
        .unwrap_or_default();
    let fo = OwnershipResolver::new(&files, &cfg).resolve(&repo_path)?;
    let min_layer = fo.grants.iter().map(|g| g.layer_index).min();
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for g in &fo.grants {
        let owner = g.owner.to_string();
        let kind = if fo.restricted_by.is_some() || Some(g.layer_index) == min_layer {
            "direct"
        } else {
            "parent"
        };
        if seen.insert((owner.clone(), kind, &g.owners_file, g.line)) {
            entries.push((
                owner,
                kind,
                &g.owners_file,
                g.line,
                g.imported_from.as_deref(),
            ));
        }
    }

    if args.json {
        let owners: Vec<_> = entries
            .iter()
            .map(|(o, k, f, l, imp)| json!({ "owner": o, "kind": k, "file": f, "line": l, "imported_from": imp }))
            .collect();
        let np = fo
            .noparent
            .as_ref()
            .map(|n| json!({ "file": n.owners_file, "line": n.line }));
        let v = json!({
            "path": fo.path, "restricted_by": fo.restricted_by,
            "wildcard": fo.has_wildcard(), "unowned": !fo.is_covered(),
            "noparent": np, "owners": owners, "warnings": fo.warnings,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(ExitCode::SUCCESS);
    }

    println!("File: {}", fo.path);
    if let Some(r) = &fo.restricted_by {
        println!("Restricted by: owners.toml -> {r}");
    }
    if fo.has_wildcard() {
        println!("Owners: * (anyone; no review required)");
    } else if !fo.is_covered() {
        println!("Owners: (unowned)");
    } else {
        for (o, k, f, l, imp) in &entries {
            match imp {
                Some(src) => println!("  {o} [{k}] ({f}:{l}, imported by {src})"),
                None => println!("  {o} [{k}] ({f}:{l})"),
            }
        }
    }
    if let Some(np) = &fo.noparent {
        match np.line {
            Some(l) => println!(
                "Stopped inheritance: {}:{l} (per-file set noparent)",
                np.owners_file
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
    let root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let cand = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        cwd.join(raw)
    };
    let mut cleaned = PathBuf::new();
    for comp in cand.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                cleaned.pop();
            }
            c => cleaned.push(c.as_os_str()),
        }
    }
    let rel = cleaned
        .strip_prefix(&root)
        .with_context(|| format!("path {raw:?} is outside repo root"))?;
    let s = rel.to_string_lossy().replace('\\', "/");
    if s.is_empty() {
        bail!("path {raw:?} points to repository root");
    }
    Ok(s)
}
