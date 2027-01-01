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
// Modified for codeowned (ported from Gerrit's PathCodeOwnersTest and CodeOwnerConfigHierarchyTest).

use super::*;

fn resolve_users(files: &OwnershipFiles, config: &Config, path: &str) -> Result<Vec<String>> {
    let mut resolver = OwnershipResolver::new(files, config);
    let out = resolver.resolve(path)?;
    let mut users: Vec<String> = out
        .grants
        .into_iter()
        .map(|g| g.owner.to_string())
        .collect();
    users.sort();
    users.dedup();
    Ok(users)
}

#[test]
fn hierarchy_inherits_from_closest_dir_up_to_root() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@root\n");
    files.insert_regular("foo/OWNERS", "@foo\n");
    files.insert_regular("foo/bar/OWNERS", "@foobar\n");
    files.insert_regular("other/OWNERS", "@other\n");

    let cfg = Config::default();
    let mut resolver = OwnershipResolver::new(&files, &cfg);
    let out = resolver.resolve("foo/bar/baz.md").unwrap();
    let ordered: Vec<_> = out
        .grants
        .iter()
        .map(|g| (g.owner.to_string(), g.layer_index, g.owners_file.as_str()))
        .collect();
    assert_eq!(
        ordered,
        vec![
            ("@foobar".into(), 0, "foo/bar/OWNERS"),
            ("@foo".into(), 1, "foo/OWNERS"),
            ("@root".into(), 2, "OWNERS"),
        ]
    );
}

#[test]
fn set_noparent_stops_inheritance_at_file_or_matching_per_file() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@root\n");
    files.insert_regular("foo/OWNERS", "@foo\n");
    files.insert_regular("foo/bar/OWNERS", "set noparent\n@foobar\n");
    files.insert_regular("foo/bar/baz/OWNERS", "@baz\n");

    let cfg = Config::default();
    assert_eq!(
        resolve_users(&files, &cfg, "foo/bar/baz/readme.md").unwrap(),
        vec!["@baz", "@foobar"]
    );

    let mut files2 = OwnershipFiles::default();
    files2.insert_regular("OWNERS", "@root\n");
    files2.insert_regular(
        "foo/OWNERS",
        "@foo\nper-file *.md=set noparent\nper-file *.md=@md1\nper-file baz.md=@md2\n",
    );
    assert_eq!(
        resolve_users(&files2, &cfg, "foo/baz.md").unwrap(),
        vec!["@md1", "@md2"]
    );
    assert_eq!(
        resolve_users(&files2, &cfg, "foo/baz.txt").unwrap(),
        vec!["@foo", "@root"]
    );
}

#[test]
fn owners_files_follow_same_inheritance_as_any_other_file() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@root\n");
    files.insert_regular("a/OWNERS", "@a-owner\n");
    files.insert_regular("a/b/OWNERS", "@ab-owner\n");

    let cfg = Config::default();
    assert_eq!(
        resolve_users(&files, &cfg, "a/b/OWNERS").unwrap(),
        vec!["@a-owner", "@ab-owner", "@root"]
    );

    files.insert_regular("a/b/OWNERS", "set noparent\n@ab-owner\n");
    assert_eq!(
        resolve_users(&files, &cfg, "a/b/OWNERS").unwrap(),
        vec!["@ab-owner"]
    );
}

#[test]
fn file_import_brings_only_global_owners_and_include_brings_per_file_and_noparent() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "file:/bar/OWNERS\n@admin\n");
    files.insert_regular(
        "bar/OWNERS",
        "set noparent\n@global_bar\nper-file *.md=@md_bar\n",
    );

    let cfg = Config::default();
    assert_eq!(
        resolve_users(&files, &cfg, "foo.md").unwrap(),
        vec!["@admin", "@global_bar"]
    );

    files.insert_regular("OWNERS", "include /bar/OWNERS\n@admin\n");
    let mut resolver = OwnershipResolver::new(&files, &cfg);
    let out = resolver.resolve("foo.md").unwrap();
    assert!(out.noparent.is_some());
    let users: Vec<_> = out.grants.iter().map(|g| g.owner.to_string()).collect();
    assert!(users.contains(&"@admin".to_string()));
    assert!(users.contains(&"@global_bar".to_string()));
    assert!(users.contains(&"@md_bar".to_string()));
}

#[test]
fn per_file_rule_with_noparent_keeps_per_file_imported_owners_and_included_per_file_rules() {
    let mut files = OwnershipFiles::default();
    files.insert_regular(
        "OWNERS",
        "@admin\nper-file *.md=set noparent\nper-file *.md=file:/foo/OWNERS\n",
    );
    files.insert_regular("foo/OWNERS", "file:/bar/OWNERS\n");
    files.insert_regular("bar/OWNERS", "@bar_owner\n");

    let cfg = Config::default();
    assert_eq!(
        resolve_users(&files, &cfg, "readme.md").unwrap(),
        vec!["@bar_owner"]
    );

    let mut files2 = OwnershipFiles::default();
    files2.insert_regular(
        "OWNERS",
        "@admin\ninclude /bar/OWNERS\nper-file *.md=set noparent\nper-file *.md=@local_md\n",
    );
    files2.insert_regular("bar/OWNERS", "@bar_global\nper-file *.md=@bar_md\n");
    assert_eq!(
        resolve_users(&files2, &cfg, "readme.md").unwrap(),
        vec!["@bar_md", "@local_md"]
    );
}

#[test]
fn transitive_file_import_never_pulls_per_file_rules_even_if_inner_uses_include() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@admin\nfile:/bar/OWNERS\n");
    files.insert_regular("bar/OWNERS", "@bar\ninclude /baz/OWNERS\n");
    files.insert_regular("baz/OWNERS", "per-file foo.md=@baz_md\n@baz_global\n");

    let cfg = Config::default();
    assert_eq!(
        resolve_users(&files, &cfg, "foo.md").unwrap(),
        vec!["@admin", "@bar", "@baz_global"]
    );
}

#[test]
fn import_visits_tracked_per_file_and_mode() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "file:/shared/OWNERS\ninclude /shared/OWNERS\n");
    files.insert_regular("shared/OWNERS", "@shared\nper-file *.md=@shared_md\n");

    let cfg = Config::default();
    assert_eq!(
        resolve_users(&files, &cfg, "doc.md").unwrap(),
        vec!["@shared", "@shared_md"]
    );
}

#[test]
fn cyclic_imports_terminate_cleanly() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "include /bar/OWNERS\n@alice\n");
    files.insert_regular("bar/OWNERS", "include /OWNERS\n@bob\n");

    let cfg = Config::default();
    assert_eq!(
        resolve_users(&files, &cfg, "x.txt").unwrap(),
        vec!["@alice", "@bob"]
    );
}

#[test]
fn nested_relative_imports_resolve_against_importing_file_directory() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("a/OWNERS", "include b/OWNERS\n");
    files.insert_regular("a/b/OWNERS", "include c/OWNERS\n");
    files.insert_regular("a/b/c/OWNERS", "@deep\n");

    let cfg = Config::default();
    assert_eq!(
        resolve_users(&files, &cfg, "a/file.txt").unwrap(),
        vec!["@deep"]
    );
}

#[test]
fn import_escaping_root_or_missing_fails() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("a/OWNERS", "file:../../OWNERS\n");
    let cfg = Config::default();
    assert!(resolve_users(&files, &cfg, "a/file.txt").is_err());

    files.insert_regular("a/OWNERS", "file:/missing/OWNERS\n");
    let err = resolve_users(&files, &cfg, "a/file.txt").unwrap_err();
    assert!(err.to_string().contains("does not exist"));
}

#[test]
fn symlink_fails_instead_of_acting_missing() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@root\n");
    files.insert_non_regular("a/OWNERS", "symlink");

    let cfg = Config::default();
    let err = resolve_users(&files, &cfg, "a/file.txt").unwrap_err();
    assert!(err.to_string().contains("symlink"));
}

#[test]
fn restricted_overrides_inheritance_and_set_noparent_and_rejects_overlaps() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@root\n");
    files.insert_regular(
        "src/product/OWNERS",
        "set noparent\n@prod\nper-file *=@bypass\n",
    );
    files.insert_regular("owners/DATABASE_OWNERS", "@dba1\n@dba2\n");

    let cfg = Config::parse(
        r#"
[[restricted]]
files = ["src/product/**/*.sql"]
owners = "/owners/DATABASE_OWNERS"
"#,
    )
    .unwrap();

    let mut resolver = OwnershipResolver::new(&files, &cfg);
    let out = resolver.resolve("src/product/db/m.sql").unwrap();
    assert_eq!(out.restricted_by.as_deref(), Some("owners/DATABASE_OWNERS"));
    assert_eq!(
        out.grants
            .iter()
            .map(|g| g.owner.to_string())
            .collect::<Vec<_>>(),
        vec!["@dba1", "@dba2"]
    );
    // B3: zero directories under src/product/ also matches.
    let direct_sql = resolver.resolve("src/product/m.sql").unwrap();
    assert_eq!(
        direct_sql.restricted_by.as_deref(),
        Some("owners/DATABASE_OWNERS")
    );

    assert_eq!(
        resolve_users(&files, &cfg, "src/product/app.rs").unwrap(),
        vec!["@bypass", "@prod"]
    );

    let overlap_cfg = Config::parse(
        r#"
[[restricted]]
files = ["**/*.sql"]
owners = "/owners/DATABASE_OWNERS"

[[restricted]]
files = ["src/product/**"]
owners = "/OWNERS"
"#,
    )
    .unwrap();
    let err = resolve_users(&files, &overlap_cfg, "src/product/m.sql").unwrap_err();
    assert!(err.to_string().contains("overlaps are not allowed"));
}

#[test]
fn recovery_of_stuck_noparent_owners_file_via_restricted() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@root1\n@root2\n");
    files.insert_regular("a/b/OWNERS", "set noparent\n");
    files.insert_regular("owners/ROOT_OWNERS", "@root1\n@root2\n");

    let cfg_stuck = Config::default();
    assert!(resolve_users(&files, &cfg_stuck, "a/b/OWNERS")
        .unwrap()
        .is_empty());

    let cfg_recovery = Config::parse(
        r#"
[[restricted]]
files = ["a/b/OWNERS"]
owners = "/owners/ROOT_OWNERS"
"#,
    )
    .unwrap();
    assert_eq!(
        resolve_users(&files, &cfg_recovery, "a/b/OWNERS").unwrap(),
        vec!["@root1", "@root2"]
    );
}

#[test]
fn file_import_does_not_bring_in_set_noparent_but_include_does() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@root\n");
    files.insert_regular("shared/OWNERS", "set noparent\n@shared\n");
    files.insert_regular("a/OWNERS", "file:/shared/OWNERS\n");
    files.insert_regular("b/OWNERS", "include /shared/OWNERS\n");

    let users = |path| resolve_users(&files, &Config::default(), path).unwrap();
    assert_eq!(users("a/x.rs"), ["@root", "@shared"]);
    assert_eq!(users("b/x.rs"), ["@shared"]);
}
