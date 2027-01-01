// Copyright (C) 2020 The Android Open Source Project
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
// Modified for codeowned (ported from Gerrit's FindOwnersCodeOwnerConfigParser).

use anyhow::{bail, Result};

use crate::core::glob::Glob;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OwnerRef {
    Email(String),
    ShortEmail(String),
    Handle(String),
    Team { org: String, slug: String },
    Wildcard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImportMode {
    All,
    GlobalOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRef {
    pub mode: ImportMode,
    pub path: String,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalOwner {
    pub owner: OwnerRef,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerFileRule {
    pub globs: Vec<Glob>,
    pub ignore_parent: bool,
    pub owners: Vec<OwnerRef>,
    pub imports: Vec<ImportRef>,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OwnersFile {
    pub ignore_parent: bool,
    pub imports: Vec<ImportRef>,
    pub global_owners: Vec<GlobalOwner>,
    pub per_file: Vec<PerFileRule>,
    /// Lines with `set noparent` and no comment, neither there nor above it in the same block.
    pub unexplained_noparent: Vec<usize>,
}

/// Parses a find-owners format `OWNERS` file. One invalid line fails the whole file.
pub fn parse(file: &str, content: &str) -> Result<OwnersFile> {
    let mut out = OwnersFile::default();
    if content.is_empty() {
        return Ok(out);
    }
    let norm = content.replace("\r\n", "\n");
    let seps = [
        '\n', '\r', '\u{000B}', '\u{000C}', '\u{0085}', '\u{2028}', '\u{2029}',
    ];
    let mut block_has_comment = false;
    for (idx, raw) in norm.split(seps).enumerate() {
        let line = idx + 1;
        let (code, comment) = raw.split_once('#').unwrap_or((raw, ""));
        let (code, has_comment) = (code.trim(), !comment.trim().is_empty());
        if code.is_empty() {
            block_has_comment = has_comment || (block_has_comment && !raw.trim().is_empty());
            continue;
        }
        let is_noparent = is_set_noparent(code.rsplit('=').next().unwrap_or(code).trim());
        if is_noparent && !has_comment && !block_has_comment {
            out.unexplained_noparent.push(line);
        }
        if is_set_noparent(code) {
            out.ignore_parent = true;
        } else if let Some(rest) = strip_kw(code, "per-file") {
            out.per_file.push(parse_per_file(file, line, raw, rest)?);
        } else if let Some(imp) = parse_import(file, line, code)? {
            out.imports.push(imp);
        } else if let Some(owner) = parse_owner_ref(code) {
            out.global_owners.push(GlobalOwner { owner, line });
        } else {
            bail!("{file}:{line}: invalid line: {}", raw.trim());
        }
    }
    Ok(out)
}

pub fn is_valid_owners_filename(path: &str) -> bool {
    let n = path.rsplit('/').next().unwrap_or(path);
    !matches!(n, "" | "." | "..")
        && (n == "OWNERS"
            || (n.ends_with("_OWNERS") && n.len() > 7)
            || (n.starts_with("OWNERS_") && n.len() > 7))
}

/// Splits comma-separated globs on commas outside `{}` and `[]`, then trims spaces.
pub fn split_globs(s: &str) -> Vec<String> {
    let (mut globs, mut cur, mut curly, mut square) = (Vec::new(), String::new(), 0usize, 0usize);
    for ch in s.chars() {
        if ch == ',' && curly == 0 && square == 0 {
            globs.push(cur.trim().into());
            cur.clear();
            continue;
        }
        cur.push(ch);
        match ch {
            '{' => curly += 1,
            '}' => curly = curly.saturating_sub(1),
            '[' => square += 1,
            ']' => square = square.saturating_sub(1),
            _ => {}
        }
    }
    if !cur.is_empty() || s.ends_with(',') {
        globs.push(cur.trim().into());
    }
    globs
}

fn parse_per_file(file: &str, line: usize, raw: &str, rest: &str) -> Result<PerFileRule> {
    let bad = || anyhow::anyhow!("{file}:{line}: invalid line: {}", raw.trim());
    let (lhs, rhs) = rest.split_once('=').ok_or_else(bad)?;
    let (lhs, rhs) = (lhs.trim(), rhs.trim());
    let raw_globs = if lhs.is_empty() || rhs.is_empty() {
        Vec::new()
    } else {
        split_globs(lhs)
    };
    if raw_globs.is_empty() {
        return Err(bad());
    }
    let mut globs = Vec::with_capacity(raw_globs.len());
    for g in raw_globs {
        if g.is_empty() || g.chars().any(char::is_whitespace) || g.contains('=') {
            return Err(bad());
        }
        let pat = Glob::parse_find_owners(&g).map_err(|e| anyhow::anyhow!("{file}:{line}: {e}"))?;
        globs.push(pat);
    }
    let mut rule = PerFileRule {
        globs,
        ignore_parent: false,
        owners: Vec::new(),
        imports: Vec::new(),
        line,
    };
    if is_set_noparent(rhs) {
        rule.ignore_parent = true;
    } else if strip_kw(rhs, "include").is_some() {
        bail!(
            "{file}:{line}: 'include' not supported for per-file imports: {}",
            raw.trim()
        );
    } else if let Some(imp) = parse_import(file, line, rhs)? {
        rule.imports.push(imp);
    } else {
        for s in rhs.split(',') {
            rule.owners.push(parse_owner_ref(s.trim()).ok_or_else(bad)?);
        }
    }
    Ok(rule)
}

fn parse_import(file: &str, line: usize, code: &str) -> Result<Option<ImportRef>> {
    let (mode, target) = if let Some(rest) = code.strip_prefix("file:") {
        (ImportMode::GlobalOnly, rest.trim())
    } else if let Some(rest) = strip_kw(code, "include") {
        (ImportMode::All, rest.trim())
    } else {
        return Ok(None);
    };
    if target.is_empty() || target.chars().any(char::is_whitespace) {
        bail!("{file}:{line}: invalid import line: {code}");
    }
    if target.contains(':') {
        bail!("{file}:{line}: cross-repository imports are not supported: {target}");
    }
    if !is_valid_owners_filename(target) {
        bail!("{file}:{line}: imported file must be OWNERS, *_OWNERS, or OWNERS_*: {target}");
    }
    Ok(Some(ImportRef {
        mode,
        path: target.into(),
        line,
    }))
}

fn strip_kw<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(kw)?;
    rest.chars()
        .next()?
        .is_whitespace()
        .then(|| rest.trim_start())
}

fn is_set_noparent(s: &str) -> bool {
    strip_kw(s, "set").is_some_and(|rest| rest.trim() == "noparent")
}

pub fn parse_owner_ref(token: &str) -> Option<OwnerRef> {
    if token == "*" {
        return Some(OwnerRef::Wildcard);
    }
    if let Some(rest) = token.strip_prefix('@') {
        if let Some((org, slug)) = rest.split_once('/') {
            let ok = !slug.contains('/')
                && is_gh(org)
                && !slug.is_empty()
                && slug
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            return ok.then(|| OwnerRef::Team {
                org: org.to_ascii_lowercase(),
                slug: slug.to_ascii_lowercase(),
            });
        }
        let base = rest.strip_suffix("[bot]").unwrap_or(rest);
        return is_gh(base).then(|| OwnerRef::Handle(rest.to_ascii_lowercase()));
    }
    if let Some(local) = token.strip_suffix('@') {
        return is_email(local).then(|| OwnerRef::ShortEmail(local.to_ascii_lowercase()));
    }
    let (local, domain) = token.split_once('@')?;
    (is_email(local) && is_email(domain)).then(|| OwnerRef::Email(token.to_ascii_lowercase()))
}

fn is_email(s: &str) -> bool {
    !s.is_empty()
        && !s
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '<' | '>' | '@' | ',' | '#'))
}

fn is_gh(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(['-', '_'])
        && !s.ends_with(['-', '_'])
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[cfg(test)]
#[path = "owners_file_test.rs"]
mod tests;
