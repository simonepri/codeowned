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
// Modified for codeowned (ported from Gerrit's PathCodeOwners and CodeOwnerConfigHierarchy).

use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::{bail, Result};

use crate::core::config::{Config, ResolvedOwner};
use crate::core::files::{FileEntry, OwnershipFiles};
use crate::core::owners_file::{self, ImportMode, OwnerRef, OwnersFile, PerFileRule};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerGrant {
    pub owner: ResolvedOwner,
    pub owners_file: String,
    pub line: usize,
    pub imported_from: Option<String>,
    pub layer_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoParentStop {
    pub owners_file: String,
    pub line: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOwnership {
    pub path: String,
    pub restricted_by: Option<String>,
    pub grants: Vec<OwnerGrant>,
    pub noparent: Option<NoParentStop>,
    pub warnings: Vec<String>,
}

impl FileOwnership {
    pub fn has_wildcard(&self) -> bool {
        self.grants
            .iter()
            .any(|g| matches!(g.owner, ResolvedOwner::Wildcard))
    }

    pub fn is_covered(&self) -> bool {
        self.restricted_by.is_some() || !self.grants.is_empty() || self.noparent.is_some()
    }
}

pub struct OwnershipResolver<'a> {
    files: &'a OwnershipFiles,
    config: &'a Config,
    cache: HashMap<String, Option<OwnersFile>>,
}

impl<'a> OwnershipResolver<'a> {
    pub fn new(files: &'a OwnershipFiles, config: &'a Config) -> Self {
        Self {
            files,
            config,
            cache: HashMap::new(),
        }
    }

    pub fn resolve(&mut self, file_path: &str) -> Result<FileOwnership> {
        let mut restricted = Vec::new();
        for r in &self.config.restricted {
            if r.files.iter().any(|g| g.0.matches(file_path)) {
                restricted.push(r.owners.as_str());
            }
        }
        if restricted.len() > 1 {
            let names = restricted.join(", ");
            bail!("{file_path}: multiple [[restricted]] entries match ({names}); overlaps are not allowed");
        }
        if let Some(&op) = restricted.first() {
            let parsed =
                self.require_owners(op, &format!("restricted owners file '{op}' does not exist"))?;
            let (grants, _, warnings) = self.resolve_layer(op, &parsed, "", 0)?;
            return Ok(FileOwnership {
                path: file_path.into(),
                restricted_by: Some(op.into()),
                grants,
                noparent: None,
                warnings,
            });
        }

        let (mut grants, mut noparent, mut warnings, mut layer) = (Vec::new(), None, Vec::new(), 0);
        let mut dir = file_path.rsplit_once('/').map_or("", |(d, _)| d);
        loop {
            let op = if dir.is_empty() {
                "OWNERS".into()
            } else {
                format!("{dir}/OWNERS")
            };
            let rel = if dir.is_empty() {
                file_path
            } else {
                &file_path[dir.len() + 1..]
            };
            if let Some(parsed) = self.load_owners(&op)? {
                let (g, np, w) = self.resolve_layer(&op, &parsed, rel, layer)?;
                grants.extend(g);
                warnings.extend(w);
                if np.is_some() {
                    noparent = np;
                    break;
                }
                layer += 1;
            }
            if dir.is_empty() {
                break;
            }
            dir = dir.rsplit_once('/').map_or("", |(p, _)| p);
        }
        Ok(FileOwnership {
            path: file_path.into(),
            restricted_by: None,
            grants,
            noparent,
            warnings,
        })
    }

    pub fn resolve_file_global(&mut self, path: &str) -> Result<Vec<OwnerGrant>> {
        let parsed = self.require_owners(path, &format!("{path}: OWNERS file does not exist"))?;
        Ok(self.resolve_layer(path, &parsed, "", 0)?.0)
    }

    pub fn collect_included_per_file(
        &mut self,
        path: &str,
        parsed: &OwnersFile,
    ) -> Result<Vec<(String, PerFileRule)>> {
        let (mut out, mut seen) = (Vec::new(), HashSet::from([path.to_string()]));
        let mut q = VecDeque::from([(path.to_string(), parsed.clone())]);
        while let Some((cur, f)) = q.pop_front() {
            for r in &f.per_file {
                out.push((cur.clone(), r.clone()));
            }
            for i in f.imports.iter().filter(|i| i.mode == ImportMode::All) {
                let t = resolve_import_path(&cur, &i.path)
                    .map_err(|m| anyhow::anyhow!("{cur}:{}: {m}", i.line))?;
                if seen.insert(t.clone()) {
                    let imp = self.require_owners(
                        &t,
                        &format!("{cur}:{}: imported file '{t}' does not exist", i.line),
                    )?;
                    q.push_back((t, imp));
                }
            }
        }
        Ok(out)
    }

    pub fn load_owners(&mut self, path: &str) -> Result<Option<OwnersFile>> {
        if let Some(cached) = self.cache.get(path) {
            return Ok(cached.clone());
        }
        let parsed = match self.files.get(path) {
            None => None,
            Some(FileEntry::NotRegular(k)) => {
                bail!("{path}: OWNERS file is a {k}, expected a regular file")
            }
            Some(FileEntry::Regular(text)) => Some(owners_file::parse(path, text)?),
        };
        self.cache.insert(path.into(), parsed.clone());
        Ok(parsed)
    }

    fn require_owners(&mut self, path: &str, missing_msg: &str) -> Result<OwnersFile> {
        self.load_owners(path)?
            .ok_or_else(|| anyhow::anyhow!("{missing_msg}"))
    }

    fn resolve_layer(
        &mut self,
        root_path: &str,
        root: &OwnersFile,
        rel_target: &str,
        layer_idx: usize,
    ) -> Result<(Vec<OwnerGrant>, Option<NoParentStop>, Vec<String>)> {
        let (mut globals, mut pfs, mut warnings) = (Vec::new(), Vec::new(), Vec::new());
        let (mut noparent, mut ignore_parent, mut ignore_global) = (None, false, false);
        let mut seen = HashSet::from([(root_path.to_string(), ImportMode::All, false)]);
        let mut q = VecDeque::from([(
            ImportMode::All,
            root_path.to_string(),
            false,
            root.clone(),
            false,
        )]);

        while let Some((mode, path, is_imp, parsed, as_pf)) = q.pop_front() {
            let from = is_imp.then(|| root_path.to_string());
            if !as_pf && mode == ImportMode::All && parsed.ignore_parent {
                ignore_parent = true;
                noparent.get_or_insert(NoParentStop {
                    owners_file: path.clone(),
                    line: None,
                });
            }
            for g in &parsed.global_owners {
                let gr = self.grant(
                    &g.owner,
                    &path,
                    g.line,
                    from.clone(),
                    layer_idx,
                    &mut warnings,
                )?;
                if as_pf {
                    pfs.push(gr);
                } else {
                    globals.push(gr);
                }
            }
            let mut next_imps = Vec::new();
            if mode == ImportMode::All && !rel_target.is_empty() {
                for r in parsed
                    .per_file
                    .iter()
                    .filter(|r| r.globs.iter().any(|g| g.matches(rel_target)))
                {
                    if r.ignore_parent && !as_pf {
                        (ignore_global, ignore_parent) = (true, true);
                        noparent = Some(NoParentStop {
                            owners_file: path.clone(),
                            line: Some(r.line),
                        });
                    }
                    for o in &r.owners {
                        pfs.push(self.grant(
                            o,
                            &path,
                            r.line,
                            from.clone(),
                            layer_idx,
                            &mut warnings,
                        )?);
                    }
                    for imp in &r.imports {
                        next_imps.push((ImportMode::GlobalOnly, imp, true));
                    }
                }
            }
            for imp in &parsed.imports {
                let nm = if mode == ImportMode::GlobalOnly {
                    ImportMode::GlobalOnly
                } else {
                    imp.mode
                };
                next_imps.push((nm, imp, as_pf));
            }
            for (nm, imp, pf) in next_imps {
                let t = resolve_import_path(&path, &imp.path)
                    .map_err(|m| anyhow::anyhow!("{path}:{}: {m}", imp.line))?;
                if seen.insert((t.clone(), nm, pf)) {
                    let f = self.require_owners(
                        &t,
                        &format!("{path}:{}: imported file '{t}' does not exist", imp.line),
                    )?;
                    q.push_back((nm, t, true, f, pf));
                }
            }
        }
        let mut grants = if ignore_global { Vec::new() } else { globals };
        grants.extend(pfs);
        Ok((
            grants,
            ignore_parent.then_some(noparent).flatten(),
            warnings,
        ))
    }

    fn grant(
        &self,
        owner: &OwnerRef,
        file: &str,
        line: usize,
        imported_from: Option<String>,
        layer_index: usize,
        warnings: &mut Vec<String>,
    ) -> Result<OwnerGrant> {
        let resolved = self
            .config
            .resolve_owner(owner)
            .map_err(|e| anyhow::anyhow!("{file}:{line}: {e}"))?;
        if let ResolvedOwner::UnmappedEmail(e) = &resolved {
            warnings.push(format!(
                "{file}:{line}: email '{e}' has no GitHub mapping in owners.toml [identities]"
            ));
        }
        Ok(OwnerGrant {
            owner: resolved,
            owners_file: file.into(),
            line,
            imported_from,
            layer_index,
        })
    }
}

pub fn resolve_import_path(from: &str, import: &str) -> std::result::Result<String, String> {
    let mut parts: Vec<&str> = if import.starts_with('/') {
        Vec::new()
    } else {
        from.rsplit_once('/')
            .filter(|(d, _)| !d.is_empty())
            .map_or(Vec::new(), |(d, _)| d.split('/').collect())
    };
    for seg in import.trim_start_matches('/').split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(format!("import path '{import}' escapes repository root"));
                }
            }
            _ => parts.push(seg),
        }
    }
    (!parts.is_empty())
        .then(|| parts.join("/"))
        .ok_or_else(|| format!("invalid import path '{import}'"))
}

#[cfg(test)]
#[path = "ownership_test.rs"]
mod tests;
