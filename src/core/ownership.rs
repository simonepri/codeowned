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
// Modified for codeowned (ported from Gerrit's FindOwnersCodeOwnerConfigParser).

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use anyhow::{bail, Result};

use crate::core::config::{Config, ResolvedOwner};
use crate::core::files::{FileEntry, OwnershipFiles};
use crate::core::owners_file::{self, ImportMode, ImportRef, OwnerRef, OwnersFile, PerFileRule};

/// Single owner grant resolved for a target file from an `OWNERS` layer or import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerGrant {
    pub owner: ResolvedOwner,
    pub owners_file: String,
    pub line: usize,
    pub imported_from: Option<String>,
    pub layer_index: usize,
}

/// Records the `set noparent` directive that halted parent inheritance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoParentStop {
    pub owners_file: String,
    pub line: Option<usize>,
}

/// Resolved ownership details for a single repository file path.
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
            .any(|grant| matches!(grant.owner, ResolvedOwner::Wildcard))
    }

    pub fn is_covered(&self) -> bool {
        self.restricted_by.is_some() || !self.grants.is_empty() || self.noparent.is_some()
    }
}

/// Resolves `OWNERS` hierarchy, imports, and `[[restricted]]` overrides with a parse cache.
pub struct OwnershipResolver<'a> {
    files: &'a OwnershipFiles,
    config: &'a Config,
    cache: HashMap<String, Option<Rc<OwnersFile>>>,
}

#[derive(Default)]
struct LayerAccumulator {
    global_grants: Vec<OwnerGrant>,
    per_file_grants: Vec<OwnerGrant>,
    noparent: Option<NoParentStop>,
    ignore_parent: bool,
    ignore_global: bool,
    warnings: Vec<String>,
}

struct ImportVisit {
    mode: ImportMode,
    path: String,
    is_imported: bool,
    parsed: Rc<OwnersFile>,
    as_per_file: bool,
}

impl<'a> OwnershipResolver<'a> {
    pub fn new(files: &'a OwnershipFiles, config: &'a Config) -> Self {
        Self {
            files,
            config,
            cache: HashMap::new(),
        }
    }

    /// Resolves effective ownership for `file_path` from restrictions or ancestor `OWNERS` files.
    pub fn resolve(&mut self, file_path: &str) -> Result<FileOwnership> {
        if let Some(ownership) = self.resolve_restricted(file_path)? {
            return Ok(ownership);
        }
        let mut grants = Vec::new();
        let mut noparent = None;
        let mut warnings = Vec::new();
        let mut layer_index = 0usize;
        let mut dir = file_path.rsplit_once('/').map_or("", |(parent, _)| parent);
        loop {
            let owners_path = if dir.is_empty() {
                "OWNERS".into()
            } else {
                format!("{dir}/OWNERS")
            };
            let rel_target = if dir.is_empty() {
                file_path
            } else {
                &file_path[dir.len() + 1..]
            };
            if let Some(parsed) = self.load_owners(&owners_path)? {
                let layer = self.resolve_layer(&owners_path, &parsed, rel_target, layer_index)?;
                grants.extend(layer.global_grants);
                warnings.extend(layer.warnings);
                if layer.noparent.is_some() {
                    noparent = layer.noparent;
                    break;
                }
                layer_index += 1;
            }
            if dir.is_empty() {
                break;
            }
            dir = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
        Ok(FileOwnership {
            path: file_path.into(),
            restricted_by: None,
            grants,
            noparent,
            warnings,
        })
    }

    fn resolve_restricted(&mut self, file_path: &str) -> Result<Option<FileOwnership>> {
        let mut matched_paths = Vec::new();
        for rule in &self.config.restricted {
            if rule.files.iter().any(|glob| glob.0.matches(file_path)) {
                matched_paths.push(rule.owners.as_str());
            }
        }
        if matched_paths.len() > 1 {
            let names = matched_paths.join(", ");
            bail!("{file_path}: multiple [[restricted]] entries match ({names}); overlaps are not allowed");
        }
        let Some(&owners_path) = matched_paths.first() else {
            return Ok(None);
        };
        let parsed = self.require_owners(
            owners_path,
            &format!("restricted owners file '{owners_path}' does not exist"),
        )?;
        let layer = self.resolve_layer(owners_path, &parsed, "", 0)?;
        Ok(Some(FileOwnership {
            path: file_path.into(),
            restricted_by: Some(owners_path.into()),
            grants: layer.global_grants,
            noparent: None,
            warnings: layer.warnings,
        }))
    }

    /// Resolves global owners for `path` (ignoring `per-file` rules).
    pub fn resolve_file_global(&mut self, path: &str) -> Result<Vec<OwnerGrant>> {
        let parsed = self.require_owners(path, &format!("{path}: OWNERS file does not exist"))?;
        Ok(self.resolve_layer(path, &parsed, "", 0)?.global_grants)
    }

    /// Collects all `per-file` rules declared in `path` or transitively `include`d files.
    pub fn collect_included_per_file(
        &mut self,
        path: &str,
        parsed: &Rc<OwnersFile>,
    ) -> Result<Vec<(String, PerFileRule)>> {
        let mut rules = Vec::new();
        let mut seen = HashSet::from([path.to_string()]);
        let mut queue = VecDeque::from([(path.to_string(), Rc::clone(parsed))]);
        while let Some((current_path, current_file)) = queue.pop_front() {
            for rule in &current_file.per_file {
                rules.push((current_path.clone(), rule.clone()));
            }
            for import in current_file
                .imports
                .iter()
                .filter(|imp| imp.mode == ImportMode::All)
            {
                let target = resolve_import_path(&current_path, &import.path)
                    .map_err(|msg| anyhow::anyhow!("{current_path}:{}: {msg}", import.line))?;
                if seen.insert(target.clone()) {
                    let msg = format!(
                        "{current_path}:{}: imported file '{target}' does not exist",
                        import.line
                    );
                    let imported = self.require_owners(&target, &msg)?;
                    queue.push_back((target, imported));
                }
            }
        }
        Ok(rules)
    }

    /// Parses and caches an `OWNERS` file from `OwnershipFiles`.
    pub fn load_owners(&mut self, path: &str) -> Result<Option<Rc<OwnersFile>>> {
        if let Some(cached) = self.cache.get(path) {
            return Ok(cached.clone());
        }
        let parsed = match self.files.get(path) {
            None => None,
            Some(FileEntry::NotRegular(kind)) => {
                bail!("{path}: OWNERS file is a {kind}, expected a regular file")
            }
            Some(FileEntry::Regular(text)) => Some(Rc::new(owners_file::parse(path, text)?)),
        };
        self.cache.insert(path.into(), parsed.clone());
        Ok(parsed)
    }

    fn require_owners(&mut self, path: &str, missing_msg: &str) -> Result<Rc<OwnersFile>> {
        self.load_owners(path)?
            .ok_or_else(|| anyhow::anyhow!("{missing_msg}"))
    }

    fn resolve_layer(
        &mut self,
        root_path: &str,
        root: &Rc<OwnersFile>,
        rel_target: &str,
        layer_index: usize,
    ) -> Result<LayerAccumulator> {
        let mut acc = LayerAccumulator::default();
        let mut seen = HashSet::from([(root_path.to_string(), ImportMode::All, false)]);
        let mut queue = VecDeque::from([ImportVisit {
            mode: ImportMode::All,
            path: root_path.to_string(),
            is_imported: false,
            parsed: Rc::clone(root),
            as_per_file: false,
        }]);
        while let Some(visit) = queue.pop_front() {
            let mut next_imports = Vec::new();
            self.process_visit(
                root_path,
                rel_target,
                layer_index,
                &visit,
                &mut acc,
                &mut next_imports,
            )?;
            for (next_mode, imp, next_as_per_file) in next_imports {
                self.enqueue_import(
                    &visit.path,
                    imp,
                    next_mode,
                    next_as_per_file,
                    &mut seen,
                    &mut queue,
                )?;
            }
        }
        let mut grants = if acc.ignore_global {
            Vec::new()
        } else {
            acc.global_grants
        };
        grants.extend(acc.per_file_grants);
        acc.global_grants = grants;
        acc.per_file_grants = Vec::new();
        acc.noparent = acc.ignore_parent.then_some(acc.noparent).flatten();
        Ok(acc)
    }

    fn process_visit(
        &self,
        root_path: &str,
        rel_target: &str,
        layer_index: usize,
        visit: &ImportVisit,
        acc: &mut LayerAccumulator,
        next_imports: &mut Vec<(ImportMode, ImportRef, bool)>,
    ) -> Result<()> {
        let imported_from = visit.is_imported.then(|| root_path.to_string());
        if !visit.as_per_file && visit.mode == ImportMode::All && visit.parsed.ignore_parent {
            acc.ignore_parent = true;
            acc.noparent.get_or_insert(NoParentStop {
                owners_file: visit.path.clone(),
                line: None,
            });
        }
        for global in &visit.parsed.global_owners {
            let grant = self.make_grant(
                &global.owner,
                &visit.path,
                global.line,
                imported_from.clone(),
                layer_index,
                &mut acc.warnings,
            )?;
            if visit.as_per_file {
                acc.per_file_grants.push(grant);
            } else {
                acc.global_grants.push(grant);
            }
        }
        if visit.mode == ImportMode::All && !rel_target.is_empty() {
            for rule in visit
                .parsed
                .per_file
                .iter()
                .filter(|rule| rule.globs.iter().any(|glob| glob.matches(rel_target)))
            {
                if rule.ignore_parent && !visit.as_per_file {
                    acc.ignore_global = true;
                    acc.ignore_parent = true;
                    acc.noparent = Some(NoParentStop {
                        owners_file: visit.path.clone(),
                        line: Some(rule.line),
                    });
                }
                for owner in &rule.owners {
                    acc.per_file_grants.push(self.make_grant(
                        owner,
                        &visit.path,
                        rule.line,
                        imported_from.clone(),
                        layer_index,
                        &mut acc.warnings,
                    )?);
                }
                for imp in &rule.imports {
                    next_imports.push((ImportMode::GlobalOnly, imp.clone(), true));
                }
            }
        }
        for imp in &visit.parsed.imports {
            let next_mode = if visit.mode == ImportMode::GlobalOnly {
                ImportMode::GlobalOnly
            } else {
                imp.mode
            };
            next_imports.push((next_mode, imp.clone(), visit.as_per_file));
        }
        Ok(())
    }

    fn enqueue_import(
        &mut self,
        from_path: &str,
        import: ImportRef,
        mode: ImportMode,
        as_per_file: bool,
        seen: &mut HashSet<(String, ImportMode, bool)>,
        queue: &mut VecDeque<ImportVisit>,
    ) -> Result<()> {
        let target = resolve_import_path(from_path, &import.path)
            .map_err(|msg| anyhow::anyhow!("{from_path}:{}: {msg}", import.line))?;
        if seen.insert((target.clone(), mode, as_per_file)) {
            let msg = format!(
                "{from_path}:{}: imported file '{target}' does not exist",
                import.line
            );
            let parsed = self.require_owners(&target, &msg)?;
            queue.push_back(ImportVisit {
                mode,
                path: target,
                is_imported: true,
                parsed,
                as_per_file,
            });
        }
        Ok(())
    }

    fn make_grant(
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
        if let ResolvedOwner::UnmappedEmail(email) = &resolved {
            warnings.push(format!(
                "{file}:{line}: email '{email}' has no GitHub mapping in owners.toml [identities]"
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

/// Resolves an `include` or `file:` path against `from_file`, rejecting escapes above repo root.
pub fn resolve_import_path(from_file: &str, import: &str) -> std::result::Result<String, String> {
    let mut parts: Vec<&str> = if import.starts_with('/') {
        Vec::new()
    } else {
        from_file
            .rsplit_once('/')
            .filter(|(dir, _)| !dir.is_empty())
            .map_or(Vec::new(), |(dir, _)| dir.split('/').collect())
    };
    for segment in import.trim_start_matches('/').split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(format!("import path '{import}' escapes repository root"));
                }
            }
            _ => parts.push(segment),
        }
    }
    (!parts.is_empty())
        .then(|| parts.join("/"))
        .ok_or_else(|| format!("invalid import path '{import}'"))
}

#[cfg(test)]
#[path = "ownership_test.rs"]
mod tests;
