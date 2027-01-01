use std::collections::BTreeMap;
use std::fmt;

use anyhow::{bail, Result};
use serde::Deserialize;

use crate::core::glob::Glob;
use crate::core::owners_file::{is_valid_owners_filename, OwnerRef};
use crate::core::ownership::resolve_import_path;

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
    #[default]
    Allow,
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
#[serde(try_from = "String")]
pub struct RootGlob(pub Glob);

impl TryFrom<String> for RootGlob {
    type Error = String;
    fn try_from(pat: String) -> std::result::Result<Self, String> {
        if pat.starts_with('/') {
            return Err(format!(
                "restricted pattern {pat:?} must not start with '/'"
            ));
        }
        Glob::parse_root(&pat).map(Self).map_err(|e| e.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestrictedRule {
    pub files: Vec<RootGlob>,
    pub owners: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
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
            unowned: UnownedPolicy::Allow,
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
            Self::User(u) => write!(f, "@{u}"),
            Self::Team { org, slug } => write!(f, "@{org}/{slug}"),
            Self::UnmappedEmail(e) => write!(f, "{e}"),
            Self::Wildcard => write!(f, "*"),
        }
    }
}

impl Config {
    pub fn parse(content: &str) -> Result<Self> {
        let mut cfg: Self =
            toml::from_str(content).map_err(|e| anyhow::anyhow!("invalid owners.toml: {e}"))?;
        if let Some(d) = &mut cfg.default_domain {
            *d = d.to_ascii_lowercase();
            if d.is_empty() || d.contains('@') || d.chars().any(char::is_whitespace) {
                bail!("invalid owners.toml: invalid default_domain {d:?}");
            }
        }
        for p in &mut cfg.trusted_pushers {
            let norm = p.trim().trim_start_matches('@').to_ascii_lowercase();
            if norm.is_empty() || norm.chars().any(char::is_whitespace) {
                bail!("invalid owners.toml: invalid trusted_pusher {p:?}");
            }
            *p = norm;
        }
        for (i, r) in cfg.restricted.iter_mut().enumerate() {
            if r.files.is_empty() {
                bail!("invalid owners.toml: restricted[{i}].files cannot be empty");
            }
            let norm = normalize_repo_path(&r.owners).map_err(|e| anyhow::anyhow!("{e}"))?;
            if !is_valid_owners_filename(&norm) {
                bail!("invalid owners.toml: restricted[{i}].owners must be an OWNERS file");
            }
            r.owners = norm;
        }
        let mut ids = BTreeMap::new();
        for (k, v) in cfg.identities {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim().trim_start_matches('@').to_ascii_lowercase();
            if kl.is_empty() || vl.is_empty() || vl.chars().any(char::is_whitespace) {
                bail!("invalid owners.toml: invalid identity mapping {k:?} = {v:?}");
            }
            ids.insert(kl, vl);
        }
        cfg.identities = ids;
        Ok(cfg)
    }

    pub fn resolve_owner(&self, owner: &OwnerRef) -> Result<ResolvedOwner> {
        match owner {
            OwnerRef::Wildcard => Ok(ResolvedOwner::Wildcard),
            OwnerRef::Handle(u) => Ok(ResolvedOwner::User(u.clone())),
            OwnerRef::Team { org, slug } => Ok(ResolvedOwner::Team {
                org: org.clone(),
                slug: slug.clone(),
            }),
            OwnerRef::ShortEmail(local) => {
                let d = self.default_domain.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("cannot resolve '{local}@' without default_domain")
                })?;
                Ok(self.lookup_email(&format!("{local}@{d}")))
            }
            OwnerRef::Email(e) => Ok(self.lookup_email(e)),
        }
    }

    pub fn is_trusted_pusher(&self, login: &str) -> bool {
        self.trusted_pushers.iter().any(|p| p == login)
    }

    fn lookup_email(&self, email: &str) -> ResolvedOwner {
        if let Some(u) = self.identities.get(email) {
            return ResolvedOwner::User(u.clone());
        }
        if let (Some(dd), Some((local, dom))) = (&self.default_domain, email.split_once('@')) {
            if dom == dd {
                if let Some(u) = self.identities.get(local) {
                    return ResolvedOwner::User(u.clone());
                }
            }
        }
        ResolvedOwner::UnmappedEmail(email.to_string())
    }
}

pub fn normalize_repo_path(raw: &str) -> std::result::Result<String, String> {
    let t = raw.trim();
    if t.is_empty() || t.chars().any(char::is_whitespace) {
        return Err(format!("invalid path {raw:?}"));
    }
    resolve_import_path("", &format!("/{t}"))
}

#[cfg(test)]
#[path = "config_test.rs"]
mod tests;
