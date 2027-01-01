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
// Modified for codeowned (ported from Gerrit's GlobMatcher and FindOwnersGlobMatcher).

use anyhow::{bail, Result};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;

#[derive(Debug, Clone)]
enum Matcher {
    Literal { find_owners: bool },
    Regex(Regex),
}

/// Java NIO-compatible glob matcher backed by a linear-time finite automaton (`regex`).
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "String")]
pub struct Glob {
    raw: String,
    matcher: Matcher,
}

impl PartialEq for Glob {
    fn eq(&self, other: &Self) -> bool {
        self.raw == other.raw
    }
}
impl Eq for Glob {}

impl TryFrom<String> for Glob {
    type Error = String;
    fn try_from(pattern: String) -> std::result::Result<Self, String> {
        Self::parse_root(&pattern).map_err(|e| e.to_string())
    }
}

impl Glob {
    /// Compiles a plain anchored glob pattern.
    pub fn parse(pattern: &str) -> Result<Self> {
        compile(pattern, false, false)
    }

    /// Compiles a `per-file` find-owners glob (matched with `{**/,}` relative to its folder).
    pub fn parse_find_owners(pattern: &str) -> Result<Self> {
        compile(pattern, true, false)
    }

    /// Compiles a root-anchored glob (`[[restricted]]`) where `**/` matches zero or more dirs.
    pub fn parse_root(pattern: &str) -> Result<Self> {
        compile(pattern, false, true)
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub fn matches(&self, path: &str) -> bool {
        match &self.matcher {
            Matcher::Literal { find_owners: false } => path == self.raw,
            Matcher::Literal { find_owners: true } => {
                path == self.raw
                    || (path.len() > self.raw.len()
                        && path.ends_with(&self.raw)
                        && path.as_bytes()[path.len() - self.raw.len() - 1] == b'/')
            }
            Matcher::Regex(regex) => regex.is_match(path),
        }
    }
}

fn compile(pattern: &str, find_owners: bool, zero_dir: bool) -> Result<Glob> {
    if pattern.len() > 4096 {
        bail!("invalid glob {pattern:?}: exceeds 4096 bytes");
    }
    if !pattern.contains(['*', '?', '[', ']', '{', '}', '\\']) {
        return Ok(Glob {
            raw: pattern.into(),
            matcher: Matcher::Literal { find_owners },
        });
    }
    let inner = translate(pattern, zero_dir)
        .map_err(|msg| anyhow::anyhow!("invalid glob {pattern:?}: {msg}"))?;
    let prefix = if find_owners { "(?:.*/|)" } else { "" };
    let regex = RegexBuilder::new(&format!("^(?s:{prefix}{inner})$"))
        .size_limit(1024 * 1024)
        .build()
        .map_err(|e| anyhow::anyhow!("invalid glob {pattern:?}: {e}"))?;
    Ok(Glob {
        raw: pattern.into(),
        matcher: Matcher::Regex(regex),
    })
}

fn translate(pattern: &str, zero_dir: bool) -> std::result::Result<String, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() * 2);
    let mut index = 0;
    let mut brace_depth = 0usize;
    while index < chars.len() {
        match chars[index] {
            '\\' => {
                index += 1;
                let &ch = chars.get(index).ok_or("trailing escape '\\'")?;
                push_escaped(&mut out, ch, r"\.+*?()|[]{}^$");
                index += 1;
            }
            '*' => {
                let start = index;
                while chars.get(index) == Some(&'*') {
                    index += 1;
                }
                if index - start >= 2 {
                    if zero_dir && chars.get(index) == Some(&'/') {
                        out.push_str("(?:.*/|)");
                        index += 1;
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                }
            }
            '?' => {
                out.push_str("[^/]");
                index += 1;
            }
            '{' => {
                brace_depth += 1;
                out.push_str("(?:");
                index += 1;
            }
            '}' => {
                if brace_depth == 0 {
                    return Err("unmatched '}'".into());
                }
                brace_depth -= 1;
                out.push(')');
                index += 1;
            }
            ',' if brace_depth > 0 => {
                out.push('|');
                index += 1;
            }
            '[' => {
                let (re, next) = translate_class(&chars, index)?;
                out.push_str(&re);
                index = next;
            }
            ch => {
                push_escaped(&mut out, ch, r"\.+*?()|[]{}^$");
                index += 1;
            }
        }
    }
    if brace_depth > 0 {
        return Err("unclosed '{'".into());
    }
    Ok(out)
}

fn translate_class(chars: &[char], start: usize) -> std::result::Result<(String, usize), String> {
    let mut index = start + 1;
    let negated = chars.get(index) == Some(&'!');
    if negated {
        index += 1;
    }
    let &first = chars.get(index).ok_or("unclosed '['")?;
    if first == ']' {
        return Err("empty character class '[]'".into());
    }
    let mut body = String::new();
    let mut range_start = None;
    let mut in_range = false;
    while index < chars.len() && chars[index] != ']' {
        let ch = if chars[index] == '\\' {
            index += 1;
            *chars
                .get(index)
                .ok_or("trailing escape '\\' in character class")?
        } else {
            chars[index]
        };
        if ch == '/' {
            return Err("explicit '/' is not allowed in character class".into());
        }
        let starts_range = ch == '-' && !in_range && range_start.is_some();
        if starts_range && chars.get(index + 1).is_some_and(|&c| c != ']') {
            in_range = true;
            body.push('-');
            index += 1;
            continue;
        }
        if in_range {
            if range_start.is_some_and(|start_ch| start_ch > ch) {
                return Err(format!(
                    "invalid character range '{}-{ch}'",
                    range_start.unwrap()
                ));
            }
            in_range = false;
            range_start = None;
        } else {
            range_start = Some(ch);
        }
        push_escaped(&mut body, ch, r"\[]^-&~");
        index += 1;
    }
    if chars.get(index) != Some(&']') {
        return Err("unclosed '['".into());
    }
    let re = if negated {
        format!("[^/{body}]")
    } else {
        format!("[{body}&&[^/]]")
    };
    Ok((re, index + 1))
}

fn push_escaped(out: &mut String, ch: char, specials: &str) {
    if specials.contains(ch) {
        out.push('\\');
    }
    out.push(ch);
}

#[cfg(test)]
#[path = "glob_test.rs"]
mod tests;
