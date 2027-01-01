use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Instant;

use codeowned::core::config::Config;
use codeowned::core::files::OwnershipFiles;
use codeowned::core::verdict::{evaluate, EvaluateInput, ReviewDecision, ReviewInput};
use codeowned::report::format_verdict_comment;

#[test]
fn benchmark_3000_changed_files_under_one_second() {
    let mut files = OwnershipFiles::default();
    files.insert_regular("OWNERS", "@root1\n@root2\n");

    let mut write_access = HashSet::new();
    write_access.insert("root1".into());
    write_access.insert("root2".into());
    write_access.insert("author".into());

    for area in 0..50 {
        let owner = format!("owner{area}");
        write_access.insert(owner.clone());
        files.insert_regular(
            format!("area_{area}/OWNERS"),
            format!("@{owner}\nper-file *.md=*\n"),
        );
        files.insert_regular(
            format!("area_{area}/sub/OWNERS"),
            format!("file:/area_{area}/OWNERS\nper-file *.sql=@{owner}\n"),
        );
    }

    let mut changed = Vec::with_capacity(3000);
    for i in 0..3000 {
        let area = i % 50;
        let ext = match i % 3 {
            0 => "rs",
            1 => "md",
            _ => "sql",
        };
        changed.push(format!("area_{area}/sub/mod_{}/file_{i}.{ext}", i % 10));
    }

    let reviews = vec![ReviewInput {
        reviewer: "root1".into(),
        decision: ReviewDecision::Approved,
        has_write_access: true,
        files_at_commit: Some(changed.iter().cloned().collect::<BTreeSet<_>>()),
        changed_since: BTreeSet::new(),
    }];

    let cfg = Config::default();
    let teams = BTreeMap::new();

    let start = Instant::now();
    let verdict = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
        added_noparent: &Default::default(),
        pr_author: "author",
        self_approval_allowed: true,
        self_approval_note: None,
        reviews: &reviews,
        team_members: &teams,
        write_access: &write_access,
    })
    .unwrap();
    let comment = format_verdict_comment(&verdict, "author");
    let elapsed = start.elapsed();

    println!("3000-file evaluation + comment took {:?}", elapsed);
    assert!(!comment.is_empty());
    assert!(
        elapsed.as_secs_f64() < 1.0,
        "3000-file check took {:?}, expected < 1s",
        elapsed
    );
}

#[test]
fn benchmark_22000_files_migration_comparison_under_two_seconds() {
    use codeowned::migrate::{codeowners_plus, compare, format_report};

    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("codeowners.toml"),
        "ignore = [\"vendor\", \"third_party\"]\nallow_self_approval = true\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".codeowners"),
        "* @root\n*.md @docs\n&*.lock @sec\n",
    )
    .unwrap();

    let mut tracked = Vec::with_capacity(22_000);
    for dir in 0..100 {
        let dir_path = root.join(format!("pkg_{dir}"));
        std::fs::create_dir_all(&dir_path).unwrap();
        std::fs::write(
            dir_path.join(".codeowners"),
            format!("* @owner{dir}\n*.rs @rust{dir}\n/exact.json @cfg{dir}\n"),
        )
        .unwrap();
    }
    for i in 0..22_000 {
        let dir = i % 100;
        let name = match i % 5 {
            0 => format!("pkg_{dir}/sub_{}/file_{i}.rs", i % 10),
            1 => format!("pkg_{dir}/exact.json"),
            2 => format!("pkg_{dir}/doc_{i}.md"),
            3 => format!("vendor/dep_{i}.c"),
            _ => format!("pkg_{dir}/misc_{i}.txt"),
        };
        tracked.push(name);
    }

    let start = Instant::now();
    let migration = codeowners_plus::convert(root, &tracked).unwrap();
    let report = compare(&migration).unwrap();
    let text = format_report(&report, &migration);
    let elapsed = start.elapsed();

    println!("22000-file migration comparison took {:?}", elapsed);
    assert!(!text.is_empty());
    assert!(
        elapsed.as_secs_f64() < 2.0,
        "22000-file migration comparison took {:?}, expected < 2s",
        elapsed
    );
}
