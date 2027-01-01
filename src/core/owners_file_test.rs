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
// Modified for codeowned (ported from Gerrit's FindOwnersCodeOwnerConfigParserTest).

use super::*;
use yare::parameterized;

const EMAIL_1: &str = "admin@example.com";
const EMAIL_2: &str = "jdoe@example.com";
const EMAIL_3: &str = "jroe@example.com";

#[test]
fn empty_and_comments_only() {
    assert_eq!(parse("OWNERS", "").unwrap(), OwnersFile::default());
    assert_eq!(
        parse("OWNERS", "# comment\n  \t \n# another\n").unwrap(),
        OwnersFile::default()
    );
}

#[test]
fn global_emails_handles_teams_and_star() {
    let content = "\
admin@example.com
jdoe@example.com # some comment
bob@
@alice
@my-org/backend-team
@my-bot[bot]
* #{LAST_RESORT_SUGGESTION}
";
    let parsed = parse("OWNERS", content).unwrap();
    assert!(!parsed.ignore_parent);
    assert_eq!(
        parsed
            .global_owners
            .iter()
            .map(|g| (&g.owner, g.line))
            .collect::<Vec<_>>(),
        vec![
            (&OwnerRef::Email(EMAIL_1.into()), 1),
            (&OwnerRef::Email(EMAIL_2.into()), 2),
            (&OwnerRef::ShortEmail("bob".into()), 3),
            (&OwnerRef::Handle("alice".into()), 4),
            (
                &OwnerRef::Team {
                    org: "my-org".into(),
                    slug: "backend-team".into()
                },
                5
            ),
            (&OwnerRef::Handle("my-bot[bot]".into()), 6),
            (&OwnerRef::Wildcard, 7),
        ]
    );
}

#[test]
fn line_endings_and_whitespace() {
    let content = format!(" \t{EMAIL_1} \t\r\n\r\n{EMAIL_2}\r{EMAIL_3}\n");
    let parsed = parse("OWNERS", &content).unwrap();
    assert_eq!(parsed.global_owners.len(), 3);
    assert_eq!(
        parsed.global_owners[0].owner,
        OwnerRef::Email(EMAIL_1.into())
    );
    assert_eq!(
        parsed.global_owners[1].owner,
        OwnerRef::Email(EMAIL_2.into())
    );
    assert_eq!(
        parsed.global_owners[2].owner,
        OwnerRef::Email(EMAIL_3.into())
    );
}

#[test]
fn set_noparent_variants() {
    let parsed = parse("OWNERS", "set noparent # comment\nset   noparent\n").unwrap();
    assert!(parsed.ignore_parent);
    assert!(parsed.global_owners.is_empty());
}

#[test]
fn global_imports() {
    let content = "\
include /foo/bar/OWNERS # comment
file: ../baz/OWNERS_DB
file:/shared/TEAM_OWNERS #{LAST_RESORT_SUGGESTION}
";
    let parsed = parse("src/OWNERS", content).unwrap();
    assert_eq!(
        parsed.imports,
        vec![
            ImportRef {
                mode: ImportMode::All,
                path: "/foo/bar/OWNERS".into(),
                line: 1,
            },
            ImportRef {
                mode: ImportMode::GlobalOnly,
                path: "../baz/OWNERS_DB".into(),
                line: 2,
            },
            ImportRef {
                mode: ImportMode::GlobalOnly,
                path: "/shared/TEAM_OWNERS".into(),
                line: 3,
            },
        ]
    );
}

#[test]
fn per_file_rules_and_space_after_comma_trimmed() {
    let content = format!(
        "\
{EMAIL_1}
per-file docs.config, *.md = {EMAIL_2}, {EMAIL_3} # inline comment
per-file BUILD=set noparent
per-file BUILD=@alice,@my-org/build
per-file *.sql=file:/owners/DB_OWNERS
per-file *.txt=*
"
    );
    let parsed = parse("OWNERS", &content).unwrap();
    assert_eq!(parsed.global_owners.len(), 1);
    assert_eq!(parsed.per_file.len(), 5);

    assert_eq!(
        parsed.per_file[0]
            .globs
            .iter()
            .map(Glob::as_str)
            .collect::<Vec<_>>(),
        vec!["docs.config", "*.md"]
    );
    assert_eq!(
        parsed.per_file[0].owners,
        vec![
            OwnerRef::Email(EMAIL_2.into()),
            OwnerRef::Email(EMAIL_3.into()),
        ]
    );
    assert!(parsed.per_file[1].ignore_parent);
    assert_eq!(
        parsed.per_file[2].owners,
        vec![
            OwnerRef::Handle("alice".into()),
            OwnerRef::Team {
                org: "my-org".into(),
                slug: "build".into()
            }
        ]
    );
    assert_eq!(
        parsed.per_file[3].imports,
        vec![ImportRef {
            mode: ImportMode::GlobalOnly,
            path: "/owners/DB_OWNERS".into(),
            line: 5
        }]
    );
    assert_eq!(parsed.per_file[4].owners, vec![OwnerRef::Wildcard]);
}

#[test]
fn per_file_include_is_an_error() {
    let err = parse("a/OWNERS", "per-file foo=include /foo/bar/OWNERS").unwrap_err();
    let msg = err.to_string();
    assert!(msg.starts_with("a/OWNERS:1:"), "{msg}");
    assert!(msg.contains("include"), "{msg}");
}

#[parameterized(
    at_domain = { "@example.com" },
    double_at = { "admin@example@com" },
    bare_at = { "@" },
    leading_hyphen_handle = { "@-alice" },
    trailing_hyphen_handle = { "@alice-" },
    empty_team_org = { "@/team" },
    empty_team_slug = { "@org/" },
    dot_in_team = { "@org/my.team" },
    random_word = { "INVALID" },
    not_an_email = { "NOT_AN_EMAIL" },
    per_file_missing_equals = { "per-file *.md @alice" },
    per_file_empty_rhs = { "per-file *.md = # comment" },
    per_file_empty_lhs = { "per-file = @alice" },
    per_file_trailing_comma_lhs = { "per-file *.md, = @alice" },
    per_file_whitespace_in_glob = { "per-file foo bar = @alice" },
    per_file_bad_glob = { "per-file {foo-[1-4].txt = @alice" },
    per_file_invalid_import_keyword = { "per-file foo=import /foo/bar/OWNERS" },
    per_file_bad_owner = { "per-file foo=@example.com" },
    cross_repo_import = { "file:other-repo:/OWNERS" },
    non_owners_import = { "file:/foo/README.md" },
    owners_prefix_only = { "file:_OWNERS" },
    owners_suffix_only = { "file:OWNERS_" },
)]
fn invalid_lines_fail_with_file_and_line(bad_line: &str) {
    let content = format!("{EMAIL_1}\n{bad_line}\n{EMAIL_2}\n");
    let err = parse("sub/OWNERS", &content).unwrap_err();
    assert!(err.to_string().starts_with("sub/OWNERS:2:"), "{err}");
}

#[parameterized(
    empty = { "", vec![] },
    comma_only = { ",", vec!["", ""] },
    single = { "BUILD", vec!["BUILD"] },
    ext = { "*.md", vec!["*.md"] },
    sub = { "foo/*", vec!["foo/*"] },
    braces = { "{foo,bar}", vec!["{foo,bar}"] },
    braces_sub = { "{foo,bar}/**", vec!["{foo,bar}/**"] },
    nested_braces = { "{{foo,bar}}", vec!["{{foo,bar}}"] },
    char_class = { "foo[1-5]", vec!["foo[1-5]"] },
    comma_in_class = { "a[,]b", vec!["a[,]b"] },
    nested_bracket_comma = { "a[[,]]b", vec!["a[[,]]b"] },
    multiple = { "BUILD,*.md,foo/*", vec!["BUILD", "*.md", "foo/*"] },
    multiple_with_spaces = { "BUILD, *.md , foo/*", vec!["BUILD", "*.md", "foo/*"] },
    multiple_braces = { "{foo,bar},{foo,bar}/**,{{foo,bar}}", vec!["{foo,bar}", "{foo,bar}/**", "{{foo,bar}}"] },
    multiple_classes = { "foo[1-5],a[,]b,a[[,]]b", vec!["foo[1-5]", "a[,]b", "a[[,]]b"] },
    mixed = { "a[,]b,{foo,bar}", vec!["a[,]b", "{foo,bar}"] },
    unclosed_brace = { "{foo,bar", vec!["{foo,bar"] },
    unclosed_bracket = { "[abc,", vec!["[abc,"] },
    unclosed_mixed = { "{foo,bar,a[,]b", vec!["{foo,bar,a[,]b"] },
)]
fn split_globs_cases(input: &str, expected: Vec<&str>) {
    let actual = split_globs(input);
    let expected: Vec<String> = expected.into_iter().map(str::to_string).collect();
    assert_eq!(actual, expected);
}

#[parameterized(
    plain = { "OWNERS", true },
    nested = { "a/b/OWNERS", true },
    prefixed = { "a/DB_OWNERS", true },
    suffixed = { "a/OWNERS_DB", true },
    bad_prefix = { "a/_OWNERS", false },
    bad_suffix = { "a/OWNERS_", false },
    other = { "a/README.md", false },
    dot = { ".", false },
    dotdot = { "..", false },
    trailing_slash = { "a/", false },
)]
fn valid_owners_filenames(path: &str, expected: bool) {
    assert_eq!(is_valid_owners_filename(path), expected);
}

#[test]
fn noparent_without_a_comment_is_recorded() {
    let text = "\
# Keys: only security can judge these.
per-file *.key=set noparent
per-file *.key=@alice,@bob
per-file *.pem=set noparent

per-file *.sql=set noparent
@carol # lead
set noparent
per-file *.ts=set noparent # generated
#
set noparent
";
    let parsed = parse("OWNERS", text).unwrap();
    assert_eq!(parsed.unexplained_noparent, [6, 8, 11]);
}
