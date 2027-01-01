use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use codeowned::core::owners_file::{self, is_valid_owners_filename};

fn main() -> ExitCode {
    let dir = env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/owners-research/corpus".to_string());
    let root = PathBuf::from(&dir);
    if !root.exists() {
        eprintln!("directory does not exist: {}", root.display());
        return ExitCode::FAILURE;
    }

    let mut files = Vec::new();
    collect_files(&root, &mut files);
    files.sort();

    let mut ok = 0usize;
    let mut failed = 0usize;
    let mut by_reason: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for path in &files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string();
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(err) => {
                failed += 1;
                by_reason
                    .entry(format!("io error: {err}"))
                    .or_default()
                    .push(rel);
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            failed += 1;
            by_reason
                .entry("symlink".to_string())
                .or_default()
                .push(rel);
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let content = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(err) => {
                failed += 1;
                by_reason
                    .entry(format!("read/utf8 error: {err}"))
                    .or_default()
                    .push(rel);
                continue;
            }
        };
        match owners_file::parse(&rel, &content) {
            Ok(_) => ok += 1,
            Err(err) => {
                failed += 1;
                let key = summarize_reason(&err.message);
                by_reason
                    .entry(key)
                    .or_default()
                    .push(format!("{}:{} ({})", err.file, err.line, err.message));
            }
        }
    }

    println!("total={} ok={} failed={}", ok + failed, ok, failed);
    for (reason, examples) in &by_reason {
        println!("\n[{} files] {}", examples.len(), reason);
        for ex in examples.iter().take(5) {
            println!("  {ex}");
        }
        if examples.len() > 5 {
            println!("  ... and {} more", examples.len() - 5);
        }
    }

    ExitCode::SUCCESS
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            collect_files(&path, out);
        } else if is_valid_owners_filename(&name_str) {
            out.push(path);
        }
    }
}

fn summarize_reason(msg: &str) -> String {
    if let Some(prefix) = msg.split(':').next() {
        if prefix.starts_with("invalid line") {
            if msg.contains("//") {
                return "invalid line containing // (Chromium root import or comment?)".to_string();
            }
            if msg.contains("per-file") {
                return "invalid per-file line".to_string();
            }
            if msg.contains("file:") || msg.contains("include") {
                return "invalid import line".to_string();
            }
            return "invalid line (other)".to_string();
        }
        if prefix.starts_with("cross-repository") {
            return "cross-repository import".to_string();
        }
        if prefix.starts_with("imported file must be named") {
            return "imported file non-OWNERS name".to_string();
        }
        return prefix.to_string();
    }
    msg.to_string()
}
