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

use std::fmt;

use crate::core::glob::Glob;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OwnerRef {
    Email(String),
    ShortEmail(String),
    Handle(String),
    Team { org: String, slug: String },
    Wildcard,
}

impl fmt::Display for OwnerRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Email(email) => write!(f, "{email}"),
            Self::ShortEmail(local) => write!(f, "{local}@"),
            Self::Handle(login) => write!(f, "@{login}"),
            Self::Team { org, slug } => write!(f, "@{org}/{slug}"),
            Self::Wildcard => write!(f, "*"),
        }
    }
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub file: String,
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.file, self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

/// Parses a find-owners format `OWNERS` file. One invalid line fails the whole file.
pub fn parse(file_path: &str, content: &str) -> Result<OwnersFile, ParseError> {
    let mut out = OwnersFile::default();
    for (idx, raw_line) in split_lines(content).into_iter().enumerate() {
        let line_num = idx + 1;
        parse_line(file_path, line_num, raw_line, &mut out)?;
    }
    Ok(out)
}

/// Validates that an imported filename matches `OWNERS`, `<PREFIX>_OWNERS`, or `OWNERS_<suffix>`.
pub fn is_valid_owners_filename(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    name == "OWNERS"
        || (name.ends_with("_OWNERS") && name.len() > "_OWNERS".len())
        || (name.starts_with("OWNERS_") && name.len() > "OWNERS_".len())
}

/// Splits comma-separated globs on commas outside `{}` and `[]`, then trims spaces.
pub fn split_globs(comma_separated_globs: &str) -> Vec<String> {
    let mut globs = Vec::new();
    let mut current = String::new();
    let mut curly_depth = 0usize;
    let mut square_depth = 0usize;

    for ch in comma_separated_globs.chars() {
        if ch == ',' && curly_depth == 0 && square_depth == 0 {
            globs.push(current.trim().to_string());
            current.clear();
            continue;
        }
        current.push(ch);
        match ch {
            '{' => curly_depth += 1,
            '}' => curly_depth = curly_depth.saturating_sub(1),
            '[' => square_depth += 1,
            ']' => square_depth = square_depth.saturating_sub(1),
            _ => {}
        }
    }

    if !current.is_empty() || comma_separated_globs.ends_with(',') {
        globs.push(current.trim().to_string());
    }
    globs
}

fn split_lines(content: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let bytes = content.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Match Unicode linebreaks (\R in Java): \r\n, \n, \r, \x0B, \x0C, U+0085, U+2028, U+2029.
        let ch = content[i..].chars().next().unwrap();
        let is_break = matches!(
            ch,
            '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        );
        if is_break {
            lines.push(&content[start..i]);
            i += ch.len_utf8();
            if ch == '\r' && i < bytes.len() && bytes[i] == b'\n' {
                i += 1;
            }
            start = i;
        } else {
            i += ch.len_utf8();
        }
    }
    if start < content.len() {
        lines.push(&content[start..]);
    }
    lines
}

fn parse_line(
    file_path: &str,
    line_num: usize,
    raw_line: &str,
    out: &mut OwnersFile,
) -> Result<(), ParseError> {
    let code = strip_comment(raw_line).trim();
    if code.is_empty() {
        return Ok(());
    }

    if is_set_noparent(code) {
        out.ignore_parent = true;
        return Ok(());
    }

    if let Some(rest) = strip_keyword(code, "per-file") {
        let rule = parse_per_file(file_path, line_num, raw_line, rest)?;
        out.per_file.push(rule);
        return Ok(());
    }

    if let Some(import_ref) = parse_import(file_path, line_num, code)? {
        out.imports.push(import_ref);
        return Ok(());
    }

    if let Some(owner) = parse_owner_ref(code) {
        out.global_owners.push(GlobalOwner {
            owner,
            line: line_num,
        });
        return Ok(());
    }

    Err(ParseError {
        file: file_path.to_string(),
        line: line_num,
        message: format!("invalid line: {}", raw_line.trim()),
    })
}

fn parse_per_file(
    file_path: &str,
    line_num: usize,
    raw_line: &str,
    rest: &str,
) -> Result<PerFileRule, ParseError> {
    let err = |msg: String| ParseError {
        file: file_path.to_string(),
        line: line_num,
        message: msg,
    };

    let Some((lhs, rhs)) = rest.split_once('=') else {
        return Err(err(format!("invalid line: {}", raw_line.trim())));
    };
    let lhs = lhs.trim();
    let rhs = rhs.trim();
    if lhs.is_empty() || rhs.is_empty() {
        return Err(err(format!("invalid line: {}", raw_line.trim())));
    }

    let raw_globs = split_globs(lhs);
    if raw_globs.is_empty() {
        return Err(err(format!("invalid line: {}", raw_line.trim())));
    }

    let mut globs = Vec::with_capacity(raw_globs.len());
    for g in raw_globs {
        if g.is_empty() || g.chars().any(char::is_whitespace) || g.contains('=') {
            return Err(err(format!("invalid line: {}", raw_line.trim())));
        }
        let compiled = Glob::parse_find_owners(&g).map_err(|e| err(e.to_string()))?;
        globs.push(compiled);
    }

    if is_set_noparent(rhs) {
        return Ok(PerFileRule {
            globs,
            ignore_parent: true,
            owners: Vec::new(),
            imports: Vec::new(),
            line: line_num,
        });
    }

    if strip_keyword(rhs, "include").is_some() {
        return Err(err(format!(
            "keyword 'include' is not supported for per-file imports: {}",
            raw_line.trim()
        )));
    }

    if let Some(import_ref) = parse_import(file_path, line_num, rhs)? {
        return Ok(PerFileRule {
            globs,
            ignore_parent: false,
            owners: Vec::new(),
            imports: vec![import_ref],
            line: line_num,
        });
    }

    let mut owners = Vec::new();
    for item in rhs.split(',') {
        let token = item.trim();
        let Some(owner) = parse_owner_ref(token) else {
            return Err(err(format!("invalid line: {}", raw_line.trim())));
        };
        owners.push(owner);
    }

    Ok(PerFileRule {
        globs,
        ignore_parent: false,
        owners,
        imports: Vec::new(),
        line: line_num,
    })
}

fn parse_import(
    file_path: &str,
    line_num: usize,
    code: &str,
) -> Result<Option<ImportRef>, ParseError> {
    let (mode, raw_target) = if let Some(rest) = code.strip_prefix("file:") {
        (ImportMode::GlobalOnly, rest.trim())
    } else if let Some(rest) = strip_keyword(code, "include") {
        (ImportMode::All, rest.trim())
    } else {
        return Ok(None);
    };

    if raw_target.is_empty() || raw_target.chars().any(char::is_whitespace) {
        return Err(ParseError {
            file: file_path.to_string(),
            line: line_num,
            message: format!("invalid import line: {code}"),
        });
    }

    if raw_target.contains(':') {
        return Err(ParseError {
            file: file_path.to_string(),
            line: line_num,
            message: format!("cross-repository imports are not supported: {raw_target}"),
        });
    }

    if !is_valid_owners_filename(raw_target) {
        return Err(ParseError {
            file: file_path.to_string(),
            line: line_num,
            message: format!(
                "imported file must be named OWNERS, <PREFIX>_OWNERS, or OWNERS_<suffix>: {raw_target}"
            ),
        });
    }

    Ok(Some(ImportRef {
        mode,
        path: raw_target.to_string(),
        line: line_num,
    }))
}

fn strip_comment(line: &str) -> &str {
    match line.find('#') {
        Some(idx) => &line[..idx],
        None => line,
    }
}

fn strip_keyword<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(kw)?;
    let first = rest.chars().next()?;
    if first.is_whitespace() {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn is_set_noparent(s: &str) -> bool {
    let Some(rest) = strip_keyword(s, "set") else {
        return false;
    };
    rest.trim() == "noparent"
}

pub fn parse_owner_ref(token: &str) -> Option<OwnerRef> {
    if token == "*" {
        return Some(OwnerRef::Wildcard);
    }

    if let Some(rest) = token.strip_prefix('@') {
        if let Some((org, slug)) = rest.split_once('/') {
            if slug.contains('/') || !is_github_org_or_user(org) || !is_github_team_slug(slug) {
                return None;
            }
            return Some(OwnerRef::Team {
                org: org.to_string(),
                slug: slug.to_string(),
            });
        }
        let base = rest.strip_suffix("[bot]").unwrap_or(rest);
        if !is_github_org_or_user(base) {
            return None;
        }
        return Some(OwnerRef::Handle(rest.to_string()));
    }

    if let Some(local) = token.strip_suffix('@') {
        if is_email_part(local) {
            return Some(OwnerRef::ShortEmail(local.to_string()));
        }
        return None;
    }

    if let Some((local, domain)) = token.split_once('@') {
        if is_email_part(local) && is_email_part(domain) {
            return Some(OwnerRef::Email(token.to_string()));
        }
        return None;
    }

    None
}

fn is_email_part(s: &str) -> bool {
    !s.is_empty()
        && !s
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '<' | '>' | '@' | ',' | '#'))
}

fn is_github_org_or_user(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.ends_with('-')
        && !s.starts_with('_')
        && !s.ends_with('_')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_github_team_slug(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[cfg(test)]
#[path = "owners_file_test.rs"]
mod tests;
