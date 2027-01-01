use std::fs;
use std::path::Path;

#[test]
fn core_does_not_import_git_github_or_env() {
    let core_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/core");
    for entry in fs::read_dir(&core_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|s| s.to_str()) != Some("rs") {
            continue;
        }
        let name = path.file_name().unwrap().to_str().unwrap();
        if name.ends_with("_test.rs") {
            continue;
        }
        let content = fs::read_to_string(&path).unwrap();
        for forbidden in ["crate::git", "crate::github", "std::env", "std::process"] {
            assert!(
                !content.contains(forbidden),
                "{} must not reference {}",
                path.display(),
                forbidden
            );
        }
    }
}
