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

use std::fmt;

use regex::{Regex, RegexBuilder};

const MAX_PATTERN_LEN: usize = 4096;
const REGEX_SIZE_LIMIT: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobError {
    pub pattern: String,
    pub message: String,
}

impl fmt::Display for GlobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid glob {:?}: {}", self.pattern, self.message)
    }
}

impl std::error::Error for GlobError {}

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
    /// Compiles a Java NIO glob pattern.
    pub fn parse(pattern: &str) -> Result<Self, GlobError> {
        compile_glob(pattern, false)
    }

    /// Compiles a find-owners glob pattern (implicitly prefixed with `{**/,}`).
    pub fn parse_find_owners(pattern: &str) -> Result<Self, GlobError> {
        compile_glob(pattern, true)
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub fn matches(&self, path: &str) -> bool {
        self.regex.is_match(path)
    }
}

fn compile_glob(pattern: &str, match_subdirectories: bool) -> Result<Glob, GlobError> {
    if pattern.len() > MAX_PATTERN_LEN {
        return Err(GlobError {
            pattern: pattern.to_string(),
            message: format!("pattern exceeds {MAX_PATTERN_LEN} bytes"),
        });
    }

    let inner = translate_glob(pattern).map_err(|message| GlobError {
        pattern: pattern.to_string(),
        message,
    })?;

    let prefix = if match_subdirectories { "(?:.*/|)" } else { "" };
    let full = format!("^(?s:{prefix}{inner})$");
    let regex = RegexBuilder::new(&full)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|err| GlobError {
            pattern: pattern.to_string(),
            message: err.to_string(),
        })?;

    Ok(Glob {
        raw: pattern.to_string(),
        regex,
    })
}

fn translate_glob(pattern: &str) -> Result<String, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() * 2);
    let mut i = 0;
    let mut brace_depth = 0usize;

    while i < chars.len() {
        match chars[i] {
            '\\' => {
                i += 1;
                if i >= chars.len() {
                    return Err("trailing escape '\\'".to_string());
                }
                push_escaped_char(&mut out, chars[i]);
                i += 1;
            }
            '*' => {
                let mut count = 0;
                while i < chars.len() && chars[i] == '*' {
                    count += 1;
                    i += 1;
                }
                if count >= 2 {
                    out.push_str(".*");
                } else {
                    out.push_str("[^/]*");
                }
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            '{' => {
                brace_depth += 1;
                out.push_str("(?:");
                i += 1;
            }
            '}' => {
                if brace_depth == 0 {
                    return Err("unmatched '}'".to_string());
                }
                brace_depth -= 1;
                out.push(')');
                i += 1;
            }
            ',' if brace_depth > 0 => {
                out.push('|');
                i += 1;
            }
            '[' => {
                let (class_re, next_i) = translate_char_class(&chars, i)?;
                out.push_str(&class_re);
                i = next_i;
            }
            ch => {
                push_escaped_char(&mut out, ch);
                i += 1;
            }
        }
    }

    if brace_depth > 0 {
        return Err("unclosed '{'".to_string());
    }

    Ok(out)
}

fn translate_char_class(chars: &[char], start: usize) -> Result<(String, usize), String> {
    let mut i = start + 1;
    let mut negate = false;
    if i < chars.len() && chars[i] == '!' {
        negate = true;
        i += 1;
    }

    if i >= chars.len() {
        return Err("unclosed '['".to_string());
    }
    if chars[i] == ']' {
        return Err("empty character class '[]'".to_string());
    }

    let mut body = String::new();
    let mut prev_char: Option<char> = None;
    let mut in_range = false;

    while i < chars.len() && chars[i] != ']' {
        let ch = match chars[i] {
            '\\' => {
                i += 1;
                if i >= chars.len() {
                    return Err("trailing escape '\\' in character class".to_string());
                }
                chars[i]
            }
            '/' => return Err("explicit '/' is not allowed in character class".to_string()),
            ch => ch,
        };

        if ch == '/' {
            return Err("explicit '/' is not allowed in character class".to_string());
        }

        if ch == '-'
            && !in_range
            && prev_char.is_some()
            && i + 1 < chars.len()
            && chars[i + 1] != ']'
        {
            in_range = true;
            body.push('-');
            i += 1;
            continue;
        }

        if in_range {
            if let Some(start_ch) = prev_char {
                if start_ch > ch {
                    return Err(format!("invalid character range '{start_ch}-{ch}'"));
                }
            }
            in_range = false;
            prev_char = None;
        } else {
            prev_char = Some(ch);
        }

        push_class_char(&mut body, ch);
        i += 1;
    }

    if i >= chars.len() || chars[i] != ']' {
        return Err("unclosed '['".to_string());
    }

    let re = if negate {
        format!("[^/{body}]")
    } else {
        // Intersect with [^/] so ranges like [.-0] never match '/'.
        format!("[{body}&&[^/]]")
    };

    Ok((re, i + 1))
}

fn push_class_char(out: &mut String, ch: char) {
    match ch {
        '\\' | '[' | ']' | '^' | '-' | '&' => {
            out.push('\\');
            out.push(ch);
        }
        _ => out.push(ch),
    }
}

fn push_escaped_char(out: &mut String, ch: char) {
    match ch {
        '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$' => {
            out.push('\\');
            out.push(ch);
        }
        _ => out.push(ch),
    }
}

#[cfg(test)]
#[path = "glob_test.rs"]
mod tests;
