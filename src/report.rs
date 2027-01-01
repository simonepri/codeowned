use std::collections::{BTreeMap, BTreeSet};

use crate::core::verdict::{FileDecision, FileState, OverallStatus, Verdict};

pub const COMMENT_MARKER: &str = "<!-- codeowned:marker -->";
const MAX_COMMENT_BYTES: usize = 64_000;
const MAX_VISIBLE_ROWS: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RowKey {
    state: FileState,
    direct_owners: BTreeSet<String>,
    direct_approvers: BTreeSet<String>,
    parent_approvers: BTreeSet<String>,
    author_approved: bool,
    change_requesters: BTreeSet<String>,
    wildcard_or_unowned_allowed: bool,
}

struct RowGroup<'a> {
    key: RowKey,
    files: Vec<&'a str>,
    parent_owners: BTreeSet<String>,
}

/// Formats a passing or waiting ownership verdict as a GitHub PR comment in Markdown.
pub fn format_verdict_comment(verdict: &Verdict, pr_author: &str) -> String {
    let total = verdict.files.len();
    let waiting = verdict
        .files
        .iter()
        .filter(|f| !f.state.is_passing())
        .count();
    let parent_only = verdict
        .files
        .iter()
        .filter(|f| f.state == FileState::ApprovedParentOnly)
        .count();

    let requested_lower: BTreeSet<String> = verdict
        .review_requests
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    let mut out = String::new();
    out.push_str(COMMENT_MARKER);
    out.push('\n');

    let noun = if total == 1 { "file" } else { "files" };
    match verdict.status {
        OverallStatus::Waiting => {
            let verb = if total == 1 && waiting == 1 {
                "still needs"
            } else {
                "still need"
            };
            out.push_str(&format!(
                "### \u{23f3} {waiting} of {total} {noun} {verb} an owner's approval\n"
            ));
        }
        OverallStatus::ApprovedParentOnly => {
            let verb = if total == 1 { "has" } else { "have" };
            out.push_str(&format!(
                "### \u{1f7e1} Approved, but {parent_only} of {total} {noun} {verb} no direct owner approval\n"
            ));
            out.push_str(
                "The ownership check passes. If you can, wait for a direct owner of each \u{1f7e1} row.\n",
            );
        }
        OverallStatus::Approved => {
            out.push_str("### \u{2705} Approved by owners\n");
        }
    }

    if let Some(note) = &verdict.self_approval_note {
        out.push_str(&format!(
            "\n> Self-approval does not count: {}\n",
            escape_text(note)
        ));
    }

    let groups = group_files(&verdict.files);
    if !groups.is_empty() {
        out.push('\n');
        out.push_str("| | Files | Direct owners | Approvers |\n");
        out.push_str("|---|---|---|---|\n");

        for group in groups.iter().take(MAX_VISIBLE_ROWS) {
            out.push_str(&format_row(group, pr_author, &requested_lower));
            out.push('\n');
        }

        if groups.len() > MAX_VISIBLE_ROWS {
            let hidden = &groups[MAX_VISIBLE_ROWS..];
            out.push_str(&format!(
                "\n<details>\n<summary>{} more file group(s)</summary>\n\n",
                hidden.len()
            ));
            out.push_str("| | Files | Direct owners | Approvers |\n");
            out.push_str("|---|---|---|---|\n");
            for group in hidden {
                out.push_str(&format_row(group, pr_author, &requested_lower));
                out.push('\n');
            }
            out.push_str("\n</details>\n");
        }
    }

    let all_parent_owners: BTreeSet<String> = verdict
        .files
        .iter()
        .flat_map(|f| f.parent_owners.iter().cloned())
        .collect();
    if !all_parent_owners.is_empty() {
        let names: Vec<String> = all_parent_owners
            .iter()
            .map(|u| format_login(u, &requested_lower))
            .collect();
        out.push_str(&format!(
            "\n<details>\n<summary>Parent owners who can approve</summary>\n\n{}\n\n</details>\n",
            names.join(", ")
        ));
    }

    if !verdict.warnings.is_empty() {
        out.push_str("\n<details>\n<summary>Warnings</summary>\n\n");
        for w in &verdict.warnings {
            out.push_str(&format!("- {}\n", escape_text(w)));
        }
        out.push_str("\n</details>\n");
    }

    if !verdict.files.is_empty() {
        let mut details = String::from("\n<details>\n<summary>All changed files</summary>\n\n");
        for f in &verdict.files {
            details.push_str(&format!(
                "- {} `{}`\n",
                state_icon(f.state),
                escape_code(&f.path)
            ));
        }
        details.push_str("\n</details>\n");

        if out.len() + details.len() <= MAX_COMMENT_BYTES {
            out.push_str(&details);
        } else {
            let truncated = format!(
                "\n<details>\n<summary>All changed files ({} files; list omitted to fit size limit)</summary>\n</details>\n",
                verdict.files.len()
            );
            if out.len() + truncated.len() <= MAX_COMMENT_BYTES {
                out.push_str(&truncated);
            }
        }
    }

    truncate_to_bytes(out, MAX_COMMENT_BYTES)
}

/// Formats an ownership check error as a GitHub PR comment in Markdown.
pub fn format_error_comment(error: &str) -> String {
    let mut out = String::new();
    out.push_str(COMMENT_MARKER);
    out.push('\n');
    out.push_str("### \u{274c} Couldn't check ownership\n\n");
    out.push_str(&escape_text(error));
    out.push('\n');
    truncate_to_bytes(out, MAX_COMMENT_BYTES)
}

/// Returns the commit status description expected by downstream merge checks.
pub fn status_description(verdict: &Verdict) -> &'static str {
    match verdict.status {
        OverallStatus::Approved | OverallStatus::ApprovedParentOnly => {
            "Every code owner group approved"
        }
        OverallStatus::Waiting => "Waiting for code owner approvals",
    }
}

fn group_files(files: &[FileDecision]) -> Vec<RowGroup<'_>> {
    let mut map: BTreeMap<RowKey, RowGroup<'_>> = BTreeMap::new();
    for file in files {
        let key = RowKey {
            state: file.state,
            direct_owners: file.direct_owners.clone(),
            direct_approvers: file.direct_approvers.clone(),
            parent_approvers: file.parent_approvers.clone(),
            author_approved: file.author_approved,
            change_requesters: file.change_requesters.clone(),
            wildcard_or_unowned_allowed: file.wildcard_or_unowned_allowed,
        };
        let entry = map.entry(key.clone()).or_insert_with(|| RowGroup {
            key,
            files: Vec::new(),
            parent_owners: BTreeSet::new(),
        });
        entry.files.push(file.path.as_str());
        entry
            .parent_owners
            .extend(file.parent_owners.iter().cloned());
    }
    map.into_values().collect()
}

fn format_row(group: &RowGroup<'_>, pr_author: &str, requested_lower: &BTreeSet<String>) -> String {
    let icon = state_icon(group.key.state);
    let files_col = format_files_cell(&group.files);

    let direct_col = if group.key.wildcard_or_unowned_allowed {
        "anyone".to_string()
    } else if group.key.direct_owners.is_empty() {
        if group.key.author_approved {
            format!("{} (author)", escape_name(pr_author))
        } else {
            "None".to_string()
        }
    } else {
        group
            .key
            .direct_owners
            .iter()
            .map(|u| format_login(u, requested_lower))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let approvers_col = format_approvers_cell(&group.key, pr_author, requested_lower);
    format!("| {icon} | {files_col} | {direct_col} | {approvers_col} |")
}

fn format_approvers_cell(
    key: &RowKey,
    pr_author: &str,
    requested_lower: &BTreeSet<String>,
) -> String {
    if key.wildcard_or_unowned_allowed {
        return "No review needed".to_string();
    }

    let mut items = Vec::new();
    for u in &key.direct_approvers {
        items.push(format_login(u, requested_lower));
    }
    if key.author_approved {
        items.push(format!("{} (author)", escape_name(pr_author)));
    }
    for u in &key.parent_approvers {
        items.push(format!("{} (parent)", escape_name(u)));
    }

    if items.is_empty() {
        if key.change_requesters.is_empty() {
            "None yet".to_string()
        } else {
            let names: Vec<_> = key
                .change_requesters
                .iter()
                .map(|u| escape_name(u))
                .collect();
            format!("None yet, changes requested by {}", names.join(", "))
        }
    } else {
        items.join(", ")
    }
}

fn format_files_cell(paths: &[&str]) -> String {
    if paths.len() == 1 {
        return format!("`{}`", escape_code(paths[0]));
    }
    let prefix = common_dir_prefix(paths);
    if prefix.is_empty() {
        format!("{} files", paths.len())
    } else {
        format!("`{}/` ({} files)", escape_code(&prefix), paths.len())
    }
}

fn common_dir_prefix(paths: &[&str]) -> String {
    let split_dirs: Vec<Vec<&str>> = paths
        .iter()
        .map(|p| match p.rsplit_once('/') {
            Some((dir, _)) => dir.split('/').collect(),
            None => Vec::new(),
        })
        .collect();
    let Some(first) = split_dirs.first() else {
        return String::new();
    };
    let mut len = first.len();
    for dirs in &split_dirs[1..] {
        let mut common = 0;
        while common < len && common < dirs.len() && first[common] == dirs[common] {
            common += 1;
        }
        len = common;
    }
    first[..len].join("/")
}

fn state_icon(state: FileState) -> &'static str {
    match state {
        FileState::ChangesRequested => "\u{274c}",
        FileState::NeedsApproval => "\u{23f3}",
        FileState::ApprovedParentOnly => "\u{1f7e1}",
        FileState::ApprovedDirect => "\u{2705}",
    }
}

fn format_login(login: &str, requested_lower: &BTreeSet<String>) -> String {
    let escaped = escape_name(login);
    if requested_lower.contains(&login.to_ascii_lowercase()) {
        format!("@{escaped}")
    } else {
        escaped
    }
}

/// Escapes untrusted text for Markdown table cells and prose so it cannot break tables,
/// inject HTML/markers, or ping users via `@`.
pub fn escape_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\r' | '\n' => out.push(' '),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '|' => out.push_str("&#124;"),
            '@' => out.push_str("&#64;"),
            '`' => out.push_str("\\`"),
            '[' => out.push_str("\\["),
            ']' => out.push_str("\\]"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_code(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\r' | '\n' => out.push(' '),
            '`' => out.push('\''),
            '|' => out.push_str("&#124;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '@' => out.push_str("&#64;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_name(raw: &str) -> String {
    escape_text(raw)
}

fn truncate_to_bytes(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let suffix = "\n\n_(comment truncated to fit GitHub size limit)_\n";
    let limit = max_bytes.saturating_sub(suffix.len());
    let mut idx = limit;
    while !s.is_char_boundary(idx) {
        idx -= 1;
    }
    s.truncate(idx);
    s.push_str(suffix);
    s
}

#[cfg(test)]
#[path = "report_test.rs"]
mod tests;
