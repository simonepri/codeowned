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
    }];

    let cfg = Config::default();
    let teams = BTreeMap::new();

    let start = Instant::now();
    let verdict = evaluate(EvaluateInput {
        config: &cfg,
        files: &files,
        changed_files: &changed,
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
