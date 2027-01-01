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

/// Java NIO-compatible glob matcher backed by a linear-time finite automaton (`regex`).
#[derive(Debug, Clone)]
pub struct Glob {
    raw: String,
    regex: Regex,
}

impl PartialEq for Glob {
    fn eq(&self, other: &Self) -> bool {
        self.raw == other.raw
    }
}
impl Eq for Glob {}

impl Glob {
    pub fn parse(pattern: &str) -> Result<Self> {
        compile(pattern, "", false)
    }

    pub fn parse_find_owners(pattern: &str) -> Result<Self> {
        compile(pattern, "(?:.*/|)", false)
    }

    /// Root globs (`[[restricted]]`) where `**/` matches zero or more directories.
    pub fn parse_root(pattern: &str) -> Result<Self> {
        compile(pattern, "", true)
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub fn matches(&self, path: &str) -> bool {
        self.regex.is_match(path)
    }
}

fn compile(pat: &str, prefix: &str, zero_dir: bool) -> Result<Glob> {
    if pat.len() > 4096 {
        bail!("invalid glob {pat:?}: exceeds 4096 bytes");
    }
    let inner =
        translate(pat, zero_dir).map_err(|msg| anyhow::anyhow!("invalid glob {pat:?}: {msg}"))?;
    let regex = RegexBuilder::new(&format!("^(?s:{prefix}{inner})$"))
        .size_limit(1024 * 1024)
        .build()
        .map_err(|e| anyhow::anyhow!("invalid glob {pat:?}: {e}"))?;
    Ok(Glob {
        raw: pat.into(),
        regex,
    })
}

fn translate(pat: &str, zero_dir: bool) -> std::result::Result<String, String> {
    let cs: Vec<char> = pat.chars().collect();
    let (mut out, mut i, mut depth) = (String::with_capacity(pat.len() * 2), 0, 0usize);
    while i < cs.len() {
        match cs[i] {
            '\\' => {
                i += 1;
                let &c = cs.get(i).ok_or("trailing escape '\\'")?;
                esc(&mut out, c, r"\.+*?()|[]{}^$");
                i += 1;
            }
            '*' => {
                let start = i;
                while cs.get(i) == Some(&'*') {
                    i += 1;
                }
                if i - start >= 2 {
                    if zero_dir && cs.get(i) == Some(&'/') {
                        out.push_str("(?:.*/|)");
                        i += 1;
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                }
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            '{' => {
                depth += 1;
                out.push_str("(?:");
                i += 1;
            }
            '}' => {
                if depth == 0 {
                    return Err("unmatched '}'".into());
                }
                depth -= 1;
                out.push(')');
                i += 1;
            }
            ',' if depth > 0 => {
                out.push('|');
                i += 1;
            }
            '[' => {
                let (re, next) = translate_class(&cs, i)?;
                out.push_str(&re);
                i = next;
            }
            c => {
                esc(&mut out, c, r"\.+*?()|[]{}^$");
                i += 1;
            }
        }
    }
    if depth > 0 {
        return Err("unclosed '{'".into());
    }
    Ok(out)
}

fn translate_class(cs: &[char], start: usize) -> std::result::Result<(String, usize), String> {
    let mut i = start + 1;
    let neg = cs.get(i) == Some(&'!');
    if neg {
        i += 1;
    }
    let &first = cs.get(i).ok_or("unclosed '['")?;
    if first == ']' {
        return Err("empty character class '[]'".into());
    }
    let (mut body, mut prev, mut in_range) = (String::new(), None, false);
    while i < cs.len() && cs[i] != ']' {
        let ch = if cs[i] == '\\' {
            i += 1;
            *cs.get(i).ok_or("trailing escape '\\' in character class")?
        } else {
            cs[i]
        };
        if ch == '/' {
            return Err("explicit '/' is not allowed in character class".into());
        }
        let range = ch == '-' && !in_range && prev.is_some();
        if range && cs.get(i + 1).is_some_and(|&c| c != ']') {
            in_range = true;
            body.push('-');
            i += 1;
            continue;
        }
        if in_range {
            if prev.is_some_and(|s| s > ch) {
                return Err(format!("invalid character range '{}-{ch}'", prev.unwrap()));
            }
            (in_range, prev) = (false, None);
        } else {
            prev = Some(ch);
        }
        esc(&mut body, ch, r"\[]^-&~");
        i += 1;
    }
    if cs.get(i) != Some(&']') {
        return Err("unclosed '['".into());
    }
    let re = if neg {
        format!("[^/{body}]")
    } else {
        format!("[{body}&&[^/]]")
    };
    Ok((re, i + 1))
}

fn esc(out: &mut String, ch: char, specials: &str) {
    if specials.contains(ch) {
        out.push('\\');
    }
    out.push(ch);
}

#[cfg(test)]
#[path = "glob_test.rs"]
mod tests;
