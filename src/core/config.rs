use std::collections::BTreeMap;
use std::fmt;

use anyhow::{bail, Result};
use serde::Deserialize;

use crate::core::glob::Glob;
use crate::core::owners_file::OwnerRef;

/// Behavior when a changed file matches no `OWNERS` rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnownedPolicy {
    #[default]
    Allow,
    Deny,
}

/// Which owning layer receives review requests when a file awaits approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestReviews {
    #[default]
    Direct,
    All,
    None,
}

/// Repository configuration parsed from `owners.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Branches to check in addition to the default branch.
    pub branches: Vec<Glob>,
    pub default_domain: Option<String>,
    pub unowned: UnownedPolicy,
    pub self_approval: bool,
    pub request_reviews: RequestReviews,
    /// Whether a file needs a new approval when it changes after being approved.
    pub reapprove_changed_files: bool,
    pub trusted_pushers: Vec<String>,
    pub identities: BTreeMap<String, String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            branches: Vec::new(),
            default_domain: None,
            unowned: UnownedPolicy::Allow,
            self_approval: true,
            request_reviews: RequestReviews::Direct,
            reapprove_changed_files: false,
            trusted_pushers: Vec::new(),
            identities: BTreeMap::new(),
        }
    }
}

/// Owner identity after expanding short emails and `[identities]` mappings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ResolvedOwner {
    User(String),
    Team { org: String, slug: String },
    UnmappedEmail(String),
    Wildcard,
}

impl fmt::Display for ResolvedOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User(login) => write!(f, "@{login}"),
            Self::Team { org, slug } => write!(f, "@{org}/{slug}"),
            Self::UnmappedEmail(email) => write!(f, "{email}"),
            Self::Wildcard => write!(f, "*"),
        }
    }
}

impl Config {
    /// Parses and normalizes `owners.toml`, rejecting unknown keys and invalid patterns.
    pub fn parse(content: &str) -> Result<Self> {
        let mut config: Self =
            toml::from_str(content).map_err(|e| anyhow::anyhow!("invalid owners.toml: {e}"))?;
        if let Some(domain) = &mut config.default_domain {
            *domain = domain.to_ascii_lowercase();
            if domain.is_empty() || domain.contains('@') || domain.chars().any(char::is_whitespace)
            {
                bail!("invalid owners.toml: invalid default_domain {domain:?}");
            }
        }
        for pusher in &mut config.trusted_pushers {
            let normalized = pusher.trim().trim_start_matches('@').to_ascii_lowercase();
            if normalized.is_empty() || normalized.chars().any(char::is_whitespace) {
                bail!("invalid owners.toml: invalid trusted_pusher {pusher:?}");
            }
            *pusher = normalized;
        }
        config.identities = normalize_identities(config.identities)?;
        Ok(config)
    }

    pub fn resolve_owner(&self, owner: &OwnerRef) -> Result<ResolvedOwner> {
        match owner {
            OwnerRef::Wildcard => Ok(ResolvedOwner::Wildcard),
            OwnerRef::Handle(login) => Ok(ResolvedOwner::User(login.clone())),
            OwnerRef::Team { org, slug } => Ok(ResolvedOwner::Team {
                org: org.clone(),
                slug: slug.clone(),
            }),
            OwnerRef::ShortEmail(local) => {
                let domain = self.default_domain.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("cannot resolve '{local}@' without default_domain")
                })?;
                Ok(self.lookup_email(&format!("{local}@{domain}")))
            }
            OwnerRef::Email(email) => Ok(self.lookup_email(email)),
        }
    }

    pub fn lists_branch(&self, branch: &str) -> bool {
        self.branches.iter().any(|glob| glob.matches(branch))
    }

    pub fn is_trusted_pusher(&self, login: &str) -> bool {
        self.trusted_pushers.iter().any(|pusher| pusher == login)
    }

    fn lookup_email(&self, email: &str) -> ResolvedOwner {
        if let Some(login) = self.identities.get(email) {
            return ResolvedOwner::User(login.clone());
        }
        if let (Some(default_domain), Some((local, domain))) =
            (&self.default_domain, email.split_once('@'))
        {
            if domain == default_domain {
                if let Some(login) = self.identities.get(local) {
                    return ResolvedOwner::User(login.clone());
                }
            }
        }
        ResolvedOwner::UnmappedEmail(email.to_string())
    }
}

fn normalize_identities(raw: BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
    let mut normalized = BTreeMap::new();
    for (key, value) in raw {
        let key_lower = key.trim().to_ascii_lowercase();
        let value_lower = value.trim().trim_start_matches('@').to_ascii_lowercase();
        if key_lower.is_empty()
            || value_lower.is_empty()
            || value_lower.chars().any(char::is_whitespace)
        {
            bail!("invalid owners.toml: invalid identity mapping {key:?} = {value:?}");
        }
        normalized.insert(key_lower, value_lower);
    }
    Ok(normalized)
}

#[cfg(test)]
#[path = "config_test.rs"]
mod tests;
