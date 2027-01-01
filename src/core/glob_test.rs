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
// Modified for codeowned (ported from Gerrit's GlobMatcherTest and FindOwnersGlobMatcherTest).

use super::*;
use yare::parameterized;

// Ported from GlobMatcherTest.java

#[parameterized(
    exact_match = { "BUILD", "BUILD", true },
    other_file = { "BUILD", "README", false },
    prefix_mismatch = { "BUILD", "BUILD2", false },
    subdir_no_match_1 = { "BUILD", "foo/BUILD", false },
    subdir_no_match_2 = { "BUILD", "foo/bar/BUILD", false },
    ext_match_1 = { "*.md", "README.md", true },
    ext_match_2 = { "*.md", "config.md", true },
    ext_no_match_1 = { "*.md", "README", false },
    ext_no_match_2 = { "*.md", "README.md5", false },
    ext_subdir_no_match_1 = { "*.md", "foo/README.md", false },
    ext_subdir_no_match_2 = { "*.md", "foo/bar/README.md", false },
    any_depth_build_1 = { "{**/,}BUILD", "BUILD", true },
    any_depth_build_2 = { "{**/,}BUILD", "foo/BUILD", true },
    any_depth_build_3 = { "{**/,}BUILD", "foo/bar/BUILD", true },
    any_depth_build_no_1 = { "{**/,}BUILD", "README", false },
    any_depth_build_no_2 = { "{**/,}BUILD", "BUILD2", false },
    double_star_md_1 = { "**.md", "README.md", true },
    double_star_md_2 = { "**.md", "config.md", true },
    double_star_md_3 = { "**.md", "foo/README.md", true },
    double_star_md_4 = { "**.md", "foo/bar/README.md", true },
    double_star_md_no_1 = { "**.md", "README", false },
    double_star_md_no_2 = { "**.md", "README.md5", false },
    subfolder_match_1 = { "foo/**", "foo/README.md", true },
    subfolder_match_2 = { "foo/**", "foo/config.txt", true },
    subfolder_match_3 = { "foo/**", "foo/bar/README.md", true },
    subfolder_match_4 = { "foo/**", "foo/bar/baz/README.md", true },
    subfolder_no_match_1 = { "foo/**", "README", false },
    subfolder_no_match_2 = { "foo/**", "foo2/README", false },
    subfolder_no_match_3 = { "foo/**", "bar/README", false },
    subfolder_no_match_4 = { "foo/**", "bar/foo2/README", false },
    subfolder_no_match_5 = { "foo/**", "bar/foo/README.md", false },
    subfolder_no_match_6 = { "foo/**", "bar/foo/config.txt", false },
    subfolder_no_match_7 = { "foo/**", "bar/foo/bar/README.md", false },
    subfolder_no_match_8 = { "foo/**", "bar/foo/bar/baz/README.md", false },
    pattern_any_depth_1 = { "{**/,}foo-[1-4].txt", "foo-1.txt", true },
    pattern_any_depth_2 = { "{**/,}foo-[1-4].txt", "foo-2.txt", true },
    pattern_any_depth_3 = { "{**/,}foo-[1-4].txt", "sub/foo-3.txt", true },
    pattern_any_depth_4 = { "{**/,}foo-[1-4].txt", "sub/sub/foo-4.txt", true },
    pattern_any_depth_no_1 = { "{**/,}foo-[1-4].txt", "foo-5.txt", false },
    pattern_any_depth_no_2 = { "{**/,}foo-[1-4].txt", "foo-11.txt", false },
    pattern_root_1 = { "foo-[1-4].txt", "foo-1.txt", true },
    pattern_root_2 = { "foo-[1-4].txt", "foo-2.txt", true },
    pattern_root_no_1 = { "foo-[1-4].txt", "foo-5.txt", false },
    pattern_root_no_2 = { "foo-[1-4].txt", "foo-11.txt", false },
    pattern_root_no_3 = { "foo-[1-4].txt", "sub/foo-3.txt", false },
    pattern_root_no_4 = { "foo-[1-4].txt", "sub/sub/foo-4.txt", false },
)]
fn plain_glob_matches(pattern: &str, path: &str, expected: bool) {
    let glob = Glob::parse(pattern).unwrap();
    assert_eq!(glob.matches(path), expected);
}

// Ported from FindOwnersGlobMatcherTest.java

#[parameterized(
    ext_root_1 = { "*.md", "README.md", true },
    ext_root_2 = { "*.md", "config.md", true },
    ext_sub_1 = { "*.md", "foo/README.md", true },
    ext_sub_2 = { "*.md", "foo/bar/README.md", true },
    ext_no_1 = { "*.md", "README", false },
    ext_no_2 = { "*.md", "README.md5", false },
    build_root = { "BUILD", "BUILD", true },
    build_sub_1 = { "BUILD", "foo/BUILD", true },
    build_sub_2 = { "BUILD", "foo/bar/BUILD", true },
    build_no_1 = { "BUILD", "README", false },
    build_no_2 = { "BUILD", "BUILD2", false },
    sub_1 = { "foo/**", "foo/README.md", true },
    sub_2 = { "foo/**", "foo/config.txt", true },
    sub_3 = { "foo/**", "foo/bar/README.md", true },
    sub_4 = { "foo/**", "foo/bar/baz/README.md", true },
    sub_nested_1 = { "foo/**", "bar/foo/README.md", true },
    sub_nested_2 = { "foo/**", "bar/foo/config.txt", true },
    sub_nested_3 = { "foo/**", "bar/foo/bar/README.md", true },
    sub_nested_4 = { "foo/**", "bar/foo/bar/baz/README.md", true },
    sub_no_1 = { "foo/**", "README", false },
    sub_no_2 = { "foo/**", "foo2/README", false },
    sub_no_3 = { "foo/**", "bar/README", false },
    sub_no_4 = { "foo/**", "bar/foo2/README", false },
    pattern_braces_1 = { "{**/,}foo-[1-4].txt", "foo-1.txt", true },
    pattern_braces_2 = { "{**/,}foo-[1-4].txt", "foo-2.txt", true },
    pattern_braces_3 = { "{**/,}foo-[1-4].txt", "sub/foo-3.txt", true },
    pattern_braces_4 = { "{**/,}foo-[1-4].txt", "sub/sub/foo-4.txt", true },
    pattern_braces_no_1 = { "{**/,}foo-[1-4].txt", "foo-5.txt", false },
    pattern_braces_no_2 = { "{**/,}foo-[1-4].txt", "foo-11.txt", false },
    pattern_plain_1 = { "foo-[1-4].txt", "foo-1.txt", true },
    pattern_plain_2 = { "foo-[1-4].txt", "foo-2.txt", true },
    pattern_plain_3 = { "foo-[1-4].txt", "sub/foo-3.txt", true },
    pattern_plain_4 = { "foo-[1-4].txt", "sub/sub/foo-4.txt", true },
    pattern_plain_no_1 = { "foo-[1-4].txt", "foo-5.txt", false },
    pattern_plain_no_2 = { "foo-[1-4].txt", "foo-11.txt", false },
    double_star_gn = { "**.gn", "a/b/BUILD.gn", true },
    negated_class = { "foo[!0-9].txt", "fooa.txt", true },
    negated_class_digit = { "foo[!0-9].txt", "foo1.txt", false },
    negated_class_slash = { "foo[!0-9].txt", "foo/.txt", false },
    range_no_slash = { "a[.-0]b", "a/b", false },
    range_dot = { "a[.-0]b", "a.b", true },
    escaped_star = { r"a\*b", "a*b", true },
    escaped_star_no = { r"a\*b", "axb", false },
    question_mark = { "a?c", "abc", true },
    question_mark_no_slash = { "a?c", "a/c", false },
    caret_literal_in_class = { "[^a]", "^", true },
    caret_not_negation_in_class = { "[^a]", "b", false },
    tilde_in_class = { "foo[~~a]bar", "foo~bar", true },
    tilde_in_class_no = { "foo[~~a]bar", "fooxbar", false },
)]
fn find_owners_glob_matches(pattern: &str, path: &str, expected: bool) {
    let glob = Glob::parse_find_owners(pattern).unwrap();
    assert_eq!(glob.matches(path), expected);
}

#[parameterized(
    zero_dirs = { "src/product/**/*.sql", "src/product/a.sql", true },
    one_dir = { "src/product/**/*.sql", "src/product/db/a.sql", true },
    many_dirs = { "src/product/**/*.sql", "src/product/db/v1/a.sql", true },
    other_dir = { "src/product/**/*.sql", "src/other/a.sql", false },
    leading_globstar = { "**/*.sql", "a.sql", true },
    leading_globstar_sub = { "**/*.sql", "a/b.sql", true },
)]
fn root_glob_matches_zero_or_more_dirs(pattern: &str, path: &str, expected: bool) {
    let glob = Glob::parse_root(pattern).unwrap();
    assert_eq!(glob.matches(path), expected);
}

#[parameterized(
    unclosed_brace = { "{foo-[1-4].txt" },
    unmatched_close_brace = { "foo}" },
    unclosed_bracket = { "[abc" },
    empty_bracket = { "[]" },
    empty_negated_bracket = { "[!]" },
    slash_in_bracket = { "[a/b]" },
    inverted_range = { "[z-a]" },
    trailing_escape = { r"foo\" },
)]
fn invalid_globs_return_error(pattern: &str) {
    assert!(Glob::parse(pattern).is_err());
    assert!(Glob::parse_find_owners(pattern).is_err());
}

#[test]
fn hostile_patterns_run_in_linear_time() {
    let start = std::time::Instant::now();
    let hostile_stars = Glob::parse_find_owners(&format!("{}x", "**/**".repeat(20))).unwrap();
    assert!(!hostile_stars.matches(&format!("{}z", "a/".repeat(200))));

    let hostile_braces = Glob::parse_find_owners(&format!("{}x", "{a,aa}".repeat(25))).unwrap();
    assert!(!hostile_braces.matches(&format!("{}z", "a".repeat(50))));
    assert!(
        start.elapsed().as_secs_f64() < 1.0,
        "hostile glob matching took {:?}",
        start.elapsed()
    );
}
