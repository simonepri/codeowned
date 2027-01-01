//! Google-style `OWNERS` enforcement for GitHub pull requests.
//!
//! Evaluation pipeline:
//! 1. [`core::files::OwnershipFiles`] holds all `owners.toml` and `OWNERS`-family files loaded up
//!    front from a commit ([`git::BareRepo`]) or local checkout ([`git::load_from_checkout`]).
//! 2. [`core::config::Config`] and [`core::owners_file::parse`] parse configuration and syntax.
//! 3. [`core::ownership::OwnershipResolver`] resolves effective grants and imports per path.
//! 4. [`core::validate::inspect`] reports syntax, import, glob, empty-file, and `set noparent` issues.
//! 5. [`approvals`] works out what each approval covers, including after a rebase or new base.
//! 6. [`core::verdict::evaluate`] and [`report::format_verdict_comment`] compute and render PR decisions.

pub mod approvals;
pub mod commands;
pub mod core;
pub mod git;
pub mod github;
pub mod migrate;
pub mod report;
pub mod templates;
