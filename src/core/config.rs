use std::collections::BTreeMap;
use std::fmt;

use serde::Deserialize;

use crate::core::glob::Glob;
use crate::core::owners_file::{is_valid_owners_filename, OwnerRef};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IdentityMode {
    #[default]
    Github,
    Email,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnownedPolicy {
    Allow,
    #[default]
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestReviews {
    #[default]
    Direct,
    All,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRestrictedRule {
    files: Vec<String>,
    owners: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct RawConfig {
    identity: IdentityMode,
    default_domain: Option<String>,
    unowned: UnownedPolicy,
    self_approval: bool,
    request_reviews: RequestReviews,
    trusted_pushers: Vec<String>,
    restricted: Vec<RawRestrictedRule>,
    identities: BTreeMap<String, String>,
}

impl Default for RawConfig {
    fn default() -> Self {
        Self {
            identity: IdentityMode::Github,
            default_domain: None,
            unowned: UnownedPolicy::Deny,
            self_approval: true,
            request_reviews: RequestReviews::Direct,
            trusted_pushers: Vec::new(),
            restricted: Vec::new(),
            identities: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestrictedRule {
    pub files: Vec<Glob>,
    pub owners_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub identity: IdentityMode,
    pub default_domain: Option<String>,
    pub unowned: UnownedPolicy,
    pub self_approval: bool,
    pub request_reviews: RequestReviews,
    pub trusted_pushers: Vec<String>,
    pub restricted: Vec<RestrictedRule>,
    pub identities: BTreeMap<String, String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            identity: IdentityMode::Github,
            default_domain: None,
            unowned: UnownedPolicy::Deny,
            self_approval: true,
            request_reviews: RequestReviews::Direct,
            trusted_pushers: Vec::new(),
            restricted: Vec::new(),
            identities: BTreeMap::new(),
        }
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid owners.toml: {}", self.message)
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    pub fn parse(content: &str) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(content).map_err(|err| ConfigError {
            message: err.to_string(),
        })?;

        if let Some(domain) = &raw.default_domain {
            if domain.is_empty() || domain.contains('@') || domain.chars().any(char::is_whitespace)
            {
                return Err(ConfigError {
                    message: format!("invalid default_domain: {domain:?}"),
                });
            }
        }

        let mut trusted_pushers = Vec::with_capacity(raw.trusted_pushers.len());
        for pusher in raw.trusted_pushers {
            let normalized = pusher.trim().trim_start_matches('@');
            if normalized.is_empty() || normalized.chars().any(char::is_whitespace) {
                return Err(ConfigError {
                    message: format!("invalid trusted_pusher: {pusher:?}"),
                });
            }
            trusted_pushers.push(normalized.to_ascii_lowercase());
        }

        let mut restricted = Vec::with_capacity(raw.restricted.len());
        for (idx, entry) in raw.restricted.into_iter().enumerate() {
            if entry.files.is_empty() {
                return Err(ConfigError {
                    message: format!("restricted[{idx}].files cannot be empty"),
                });
            }
            let mut globs = Vec::with_capacity(entry.files.len());
            for pattern in entry.files {
                if pattern.starts_with('/') {
                    return Err(ConfigError {
                        message: format!(
                            "restricted[{idx}].files pattern {pattern:?} must be repository-relative without a leading '/'"
                        ),
                    });
                }
                let glob = Glob::parse(&pattern).map_err(|err| ConfigError {
                    message: format!("restricted[{idx}].files: {err}"),
                })?;
                globs.push(glob);
            }
            let owners_path = normalize_repo_path(&entry.owners).map_err(|err| ConfigError {
                message: format!("restricted[{idx}].owners: {err}"),
            })?;
            if !is_valid_owners_filename(&owners_path) {
                return Err(ConfigError {
                    message: format!(
                        "restricted[{idx}].owners must name OWNERS, <PREFIX>_OWNERS, or OWNERS_<suffix>: {:?}",
                        entry.owners
                    ),
                });
            }
            restricted.push(RestrictedRule {
                files: globs,
                owners_path,
            });
        }

        let mut identities = BTreeMap::new();
        for (key, value) in raw.identities {
            let k = key.trim().to_ascii_lowercase();
            let v = value.trim().trim_start_matches('@').to_string();
            if k.is_empty() || v.is_empty() || v.chars().any(char::is_whitespace) {
                return Err(ConfigError {
                    message: format!("invalid identity mapping {key:?} = {value:?}"),
                });
            }
            identities.insert(k, v);
        }

        Ok(Self {
            identity: raw.identity,
            default_domain: raw.default_domain,
            unowned: raw.unowned,
            self_approval: raw.self_approval,
            request_reviews: raw.request_reviews,
            trusted_pushers,
            restricted,
            identities,
        })
    }

    pub fn resolve_owner(&self, owner: &OwnerRef) -> Result<ResolvedOwner, String> {
        match owner {
            OwnerRef::Wildcard => Ok(ResolvedOwner::Wildcard),
            OwnerRef::Handle(login) => Ok(ResolvedOwner::User(login.clone())),
            OwnerRef::Team { org, slug } => Ok(ResolvedOwner::Team {
                org: org.clone(),
                slug: slug.clone(),
            }),
            OwnerRef::ShortEmail(local) => {
                let Some(domain) = &self.default_domain else {
                    return Err(format!(
                        "cannot resolve '{local}@' without default_domain in owners.toml"
                    ));
                };
                let full = format!("{local}@{domain}");
                Ok(self.lookup_email(&full))
            }
            OwnerRef::Email(email) => Ok(self.lookup_email(email)),
        }
    }

    pub fn is_trusted_pusher(&self, login: &str) -> bool {
        let lower = login.to_ascii_lowercase();
        self.trusted_pushers.iter().any(|p| p == &lower)
    }

    fn lookup_email(&self, email: &str) -> ResolvedOwner {
        let lower = email.to_ascii_lowercase();
        if let Some(login) = self.identities.get(&lower) {
            return ResolvedOwner::User(login.clone());
        }
        if let (Some(default_domain), Some((local, domain))) =
            (&self.default_domain, lower.split_once('@'))
        {
            if domain.eq_ignore_ascii_case(default_domain) {
                if let Some(login) = self.identities.get(local) {
                    return ResolvedOwner::User(login.clone());
                }
            }
        }
        ResolvedOwner::UnmappedEmail(email.to_string())
    }
}

pub fn normalize_repo_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err(format!("invalid path {raw:?}"));
    }
    let mut parts = Vec::new();
    for seg in trimmed.trim_start_matches('/').split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(format!("path {raw:?} escapes repository root"));
                }
            }
            _ => parts.push(seg),
        }
    }
    if parts.is_empty() {
        return Err(format!("empty path {raw:?}"));
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
#[path = "config_test.rs"]
mod tests;
