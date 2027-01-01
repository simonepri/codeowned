use super::*;

#[test]
fn empty_config_uses_safe_defaults() {
    let cfg = Config::parse("").unwrap();
    assert_eq!(cfg.unowned, UnownedPolicy::Allow);
    assert!(cfg.self_approval);
    assert_eq!(cfg.request_reviews, RequestReviews::Direct);
    assert!(cfg.branches.is_empty());
    assert!(cfg.trusted_pushers.is_empty());
    assert!(cfg.restricted.is_empty());
    assert!(cfg.identities.is_empty());
}

#[test]
fn full_config_parses_and_lowercases() {
    let toml = r#"
default_domain = "Example.COM"
unowned = "deny"
self_approval = false
request_reviews = "all"
trusted_pushers = ["My-Bot[bot]"]

[[restricted]]
files = ["src/product/**/*.sql"]
owners = "/owners/DATABASE_OWNERS"

[identities]
Bob = "Bob-GH"
"Carol@Other.org" = "@Carol-GH"
"#;
    let cfg = Config::parse(toml).unwrap();
    assert_eq!(cfg.default_domain.as_deref(), Some("example.com"));
    assert_eq!(cfg.unowned, UnownedPolicy::Deny);
    assert!(!cfg.self_approval);
    assert_eq!(cfg.request_reviews, RequestReviews::All);
    assert!(cfg.is_trusted_pusher("my-bot[bot]"));
    assert_eq!(cfg.restricted.len(), 1);
    assert_eq!(cfg.restricted[0].owners, "owners/DATABASE_OWNERS");
    // Root glob **/*.sql matches both direct children and nested files.
    assert!(cfg.restricted[0].files[0].0.matches("src/product/a.sql"));
    assert!(cfg.restricted[0].files[0].0.matches("src/product/a/b.sql"));
}

#[test]
fn branches_are_globs() {
    let cfg = Config::parse("branches = [\"next\", \"release/*\"]").unwrap();
    assert!(cfg.lists_branch("next"));
    assert!(cfg.lists_branch("release/1.0"));
    assert!(!cfg.lists_branch("release/1.0/fix"));
    assert!(!cfg.lists_branch("my-next"));
    assert!(Config::parse("branches = [\"release/[\"]").is_err());
}

#[test]
fn unknown_keys_and_identity_mode_are_rejected() {
    assert!(Config::parse("unknown_key = true\n").is_err());
    assert!(Config::parse("identity = \"email\"\n").is_err());
    assert!(Config::parse(
        r#"
[[restricted]]
files = ["**/*.sql"]
owners = "/OWNERS"
extra = 1
"#,
    )
    .is_err());
}

#[test]
fn invalid_restricted_entries_fail() {
    for bad in [
        "[[restricted]]\nfiles = []\nowners = \"/OWNERS\"\n",
        "[[restricted]]\nfiles = [\"/abs/*.sql\"]\nowners = \"/OWNERS\"\n",
        "[[restricted]]\nfiles = [\"**/*.sql\"]\nowners = \"/README.md\"\n",
        "[[restricted]]\nfiles = [\"**/*.sql\"]\nowners = \"../OWNERS\"\n",
    ] {
        assert!(Config::parse(bad).is_err(), "expected error for {bad}");
    }
    let root_glob_err =
        Config::parse("[[restricted]]\nfiles = [\"*.sql\"]\nowners = \"/OWNERS\"\n")
            .unwrap_err()
            .to_string();
    assert!(root_glob_err.contains("\"**/*.sql\""), "{root_glob_err}");
}

#[test]
fn resolve_owner_handles_identities_and_default_domain() {
    let cfg = Config::parse(
        r#"
default_domain = "example.com"

[identities]
bob = "bob-gh"
"carol@other.org" = "carol-gh"
"#,
    )
    .unwrap();

    assert_eq!(
        cfg.resolve_owner(&OwnerRef::ShortEmail("bob".into()))
            .unwrap(),
        ResolvedOwner::User("bob-gh".into())
    );
    assert_eq!(
        cfg.resolve_owner(&OwnerRef::Email("bob@example.com".into()))
            .unwrap(),
        ResolvedOwner::User("bob-gh".into())
    );
    assert_eq!(
        cfg.resolve_owner(&OwnerRef::Email("bob@other.org".into()))
            .unwrap(),
        ResolvedOwner::UnmappedEmail("bob@other.org".into())
    );
    assert_eq!(
        cfg.resolve_owner(&OwnerRef::Email("carol@other.org".into()))
            .unwrap(),
        ResolvedOwner::User("carol-gh".into())
    );
    assert_eq!(
        cfg.resolve_owner(&OwnerRef::Handle("alice".into()))
            .unwrap(),
        ResolvedOwner::User("alice".into())
    );
}

#[test]
fn short_email_without_default_domain_fails() {
    let cfg = Config::default();
    assert!(cfg
        .resolve_owner(&OwnerRef::ShortEmail("bob".into()))
        .is_err());
}
