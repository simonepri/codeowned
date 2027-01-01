use super::*;

#[test]
fn empty_config_uses_safe_defaults() {
    let cfg = Config::parse("").unwrap();
    assert_eq!(cfg.identity, IdentityMode::Github);
    assert_eq!(cfg.unowned, UnownedPolicy::Deny);
    assert!(cfg.self_approval);
    assert_eq!(cfg.request_reviews, RequestReviews::Direct);
    assert!(cfg.trusted_pushers.is_empty());
    assert!(cfg.restricted.is_empty());
    assert!(cfg.identities.is_empty());
}

#[test]
fn full_config_parses() {
    let toml = r#"
identity = "email"
default_domain = "example.com"
unowned = "allow"
self_approval = false
request_reviews = "all"
trusted_pushers = ["My-Bot[bot]"]

[[restricted]]
files = ["src/product/**/*.sql"]
owners = "/owners/DATABASE_OWNERS"

[identities]
bob = "bob-gh"
"carol@other.org" = "@carol-gh"
"#;
    let cfg = Config::parse(toml).unwrap();
    assert_eq!(cfg.identity, IdentityMode::Email);
    assert_eq!(cfg.default_domain.as_deref(), Some("example.com"));
    assert_eq!(cfg.unowned, UnownedPolicy::Allow);
    assert!(!cfg.self_approval);
    assert_eq!(cfg.request_reviews, RequestReviews::All);
    assert_eq!(cfg.trusted_pushers, vec!["my-bot[bot]"]);
    assert!(cfg.is_trusted_pusher("my-bot[bot]"));
    assert!(cfg.is_trusted_pusher("MY-BOT[bot]"));
    assert_eq!(cfg.restricted.len(), 1);
    assert_eq!(cfg.restricted[0].owners_path, "owners/DATABASE_OWNERS");
    assert!(cfg.restricted[0].files[0].matches("src/product/a/b.sql"));
}

#[test]
fn unknown_keys_are_rejected() {
    let err = Config::parse("unknown_key = true\n").unwrap_err();
    assert!(err.to_string().contains("unknown field"));

    let err = Config::parse(
        r#"
[[restricted]]
files = ["*.sql"]
owners = "/OWNERS"
extra = 1
"#,
    )
    .unwrap_err();
    assert!(err.to_string().contains("unknown field"));
}

#[test]
fn invalid_restricted_entries_fail() {
    assert!(Config::parse(
        r#"
[[restricted]]
files = []
owners = "/OWNERS"
"#
    )
    .is_err());

    assert!(Config::parse(
        r#"
[[restricted]]
files = ["/abs/*.sql"]
owners = "/OWNERS"
"#
    )
    .is_err());

    assert!(Config::parse(
        r#"
[[restricted]]
files = ["*.sql"]
owners = "/README.md"
"#
    )
    .is_err());

    assert!(Config::parse(
        r#"
[[restricted]]
files = ["*.sql"]
owners = "../OWNERS"
"#
    )
    .is_err());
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
        cfg.resolve_owner(&OwnerRef::Email("BOB@Example.com".into()))
            .unwrap(),
        ResolvedOwner::User("bob-gh".into())
    );
    // bob@other.org must not match local-part "bob" from default_domain.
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
