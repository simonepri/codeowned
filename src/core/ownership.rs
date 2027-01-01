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

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;

use crate::core::config::{Config, ResolvedOwner};
use crate::core::owners_file::{self, ImportMode, ImportRef, OwnerRef, OwnersFile};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileRead {
    Found(String),
    Missing,
    NotRegularFile { kind: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadError {
    pub path: String,
    pub message: String,
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "failed to read {}: {}", self.path, self.message)
    }
}

impl std::error::Error for ReadError {}

/// Single I/O boundary for reading repository files by repo-relative path.
pub trait FileReader {
    fn read_file(&self, repo_relative_path: &str) -> Result<FileRead, ReadError>;
}

/// In-memory `FileReader` for unit tests and simulations.
#[derive(Debug, Clone, Default)]
pub struct MemoryFiles {
    entries: BTreeMap<String, Result<FileRead, String>>,
}

impl MemoryFiles {
    pub fn insert(&mut self, path: impl Into<String>, content: impl Into<String>) {
        self.entries
            .insert(path.into(), Ok(FileRead::Found(content.into())));
    }

    pub fn insert_non_regular(&mut self, path: impl Into<String>, kind: impl Into<String>) {
        self.entries.insert(
            path.into(),
            Ok(FileRead::NotRegularFile { kind: kind.into() }),
        );
    }

    pub fn insert_error(&mut self, path: impl Into<String>, message: impl Into<String>) {
        self.entries.insert(path.into(), Err(message.into()));
    }
}

impl FileReader for MemoryFiles {
    fn read_file(&self, repo_relative_path: &str) -> Result<FileRead, ReadError> {
        match self.entries.get(repo_relative_path) {
            Some(Ok(res)) => Ok(res.clone()),
            Some(Err(message)) => Err(ReadError {
                path: repo_relative_path.to_string(),
                message: message.clone(),
            }),
            None => Ok(FileRead::Missing),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerGrant {
    pub owner: ResolvedOwner,
    pub owners_file: String,
    pub line: usize,
    pub imported_from: Option<String>,
    /// Directory distance from the target file (`0` = file's own folder, `usize::MAX` = root, or restriction).
    pub layer_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoParentStop {
    pub owners_file: String,
    pub line: Option<usize>,
    pub per_file: bool,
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

    /// Returns whether any rule covered this file (even if owners are unmapped or wildcard).
    pub fn is_covered(&self) -> bool {
        self.restricted_by.is_some() || !self.grants.is_empty() || self.noparent.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnershipError {
    pub path: String,
    pub message: String,
}

impl fmt::Display for OwnershipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

impl std::error::Error for OwnershipError {}

pub struct OwnershipResolver<'a, R: FileReader> {
    reader: &'a R,
    config: &'a Config,
    cache: HashMap<String, Option<OwnersFile>>,
}

impl<'a, R: FileReader> OwnershipResolver<'a, R> {
    pub fn new(reader: &'a R, config: &'a Config) -> Self {
        Self {
            reader,
            config,
            cache: HashMap::new(),
        }
    }

    pub fn resolve(&mut self, file_path: &str) -> Result<FileOwnership, OwnershipError> {
        let mut warnings = Vec::new();

        // Check `[[restricted]]` rules first; overlapping restrictions fail safely.
        let matching_restrictions: Vec<_> = self
            .config
            .restricted
            .iter()
            .filter(|rule| rule.files.iter().any(|g| g.matches(file_path)))
            .collect();

        if matching_restrictions.len() > 1 {
            let names: Vec<_> = matching_restrictions
                .iter()
                .map(|r| r.owners_path.as_str())
                .collect();
            return Err(OwnershipError {
                path: file_path.to_string(),
                message: format!(
                    "multiple [[restricted]] entries match this path ({}); overlaps are not allowed",
                    names.join(", ")
                ),
            });
        }

        if let Some(restriction) = matching_restrictions.first() {
            let grants = self.resolve_restricted_owners(&restriction.owners_path, &mut warnings)?;
            return Ok(FileOwnership {
                path: file_path.to_string(),
                restricted_by: Some(restriction.owners_path.clone()),
                grants,
                noparent: None,
                warnings,
            });
        }

        let mut grants = Vec::new();
        let mut noparent = None;
        let mut layer_index = 0usize;

        for dir in ancestor_dirs(file_path) {
            let owners_path = if dir.is_empty() {
                "OWNERS".to_string()
            } else {
                format!("{dir}/OWNERS")
            };
            let rel_target = if dir.is_empty() {
                file_path
            } else {
                file_path
                    .strip_prefix(&format!("{dir}/"))
                    .unwrap_or(file_path)
            };

            let Some(owners_file) = self.load_owners_file(&owners_path)? else {
                continue;
            };

            let resolved =
                self.resolve_owners_file(&owners_path, &owners_file, rel_target, layer_index)?;
            grants.extend(resolved.grants);
            warnings.extend(resolved.warnings);

            if let Some(stop) = resolved.noparent {
                noparent = Some(stop);
                break;
            }
            layer_index += 1;
        }

        Ok(FileOwnership {
            path: file_path.to_string(),
            restricted_by: None,
            grants,
            noparent,
            warnings,
        })
    }

    /// Resolves global owners (plus `include`/`file:` imports) of a single `OWNERS` file without
    /// directory inheritance. Used for `[[restricted]]` owner lists and `set noparent` checks.
    pub fn resolve_file_only_global(
        &mut self,
        owners_path: &str,
    ) -> Result<(Vec<OwnerGrant>, Vec<String>), OwnershipError> {
        let mut warnings = Vec::new();
        let Some(parsed) = self.load_owners_file(owners_path)? else {
            return Err(OwnershipError {
                path: owners_path.to_string(),
                message: "OWNERS file does not exist".to_string(),
            });
        };
        let resolved = self.resolve_owners_file(owners_path, &parsed, "", 0)?;
        warnings.extend(resolved.warnings);
        Ok((resolved.grants, warnings))
    }

    fn resolve_restricted_owners(
        &mut self,
        owners_path: &str,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<OwnerGrant>, OwnershipError> {
        let Some(parsed) = self.load_owners_file(owners_path)? else {
            return Err(OwnershipError {
                path: owners_path.to_string(),
                message: format!("restricted owners file '{owners_path}' does not exist"),
            });
        };
        let resolved = self.resolve_owners_file(owners_path, &parsed, "", 0)?;
        warnings.extend(resolved.warnings);
        Ok(resolved.grants)
    }

    fn load_owners_file(&mut self, path: &str) -> Result<Option<OwnersFile>, OwnershipError> {
        if let Some(cached) = self.cache.get(path) {
            return Ok(cached.clone());
        }

        let content = match self.reader.read_file(path) {
            Ok(FileRead::Found(text)) => text,
            Ok(FileRead::Missing) => {
                self.cache.insert(path.to_string(), None);
                return Ok(None);
            }
            Ok(FileRead::NotRegularFile { kind }) => {
                return Err(OwnershipError {
                    path: path.to_string(),
                    message: format!("OWNERS file is a {kind}, expected a regular file"),
                });
            }
            Err(err) => {
                return Err(OwnershipError {
                    path: path.to_string(),
                    message: err.message,
                });
            }
        };

        let parsed = owners_file::parse(path, &content).map_err(|err| OwnershipError {
            path: path.to_string(),
            message: format!("line {}: {}", err.line, err.message),
        })?;
        self.cache.insert(path.to_string(), Some(parsed.clone()));
        Ok(Some(parsed))
    }

    fn resolve_owners_file(
        &mut self,
        root_path: &str,
        root_file: &OwnersFile,
        rel_target: &str,
        layer_index: usize,
    ) -> Result<ResolvedFileLayer, OwnershipError> {
        let mut ignore_parent = root_file.ignore_parent;
        let mut noparent_stop = if root_file.ignore_parent {
            Some(NoParentStop {
                owners_file: root_path.to_string(),
                line: None,
                per_file: false,
            })
        } else {
            None
        };
        let mut ignore_global = false;
        let mut warnings = Vec::new();

        let mut global_grants = Vec::new();
        for g in &root_file.global_owners {
            global_grants.push(self.make_grant(
                &g.owner,
                root_path,
                g.line,
                None,
                layer_index,
                &mut warnings,
            )?);
        }

        let mut per_file_grants = Vec::new();
        let mut per_file_imports = Vec::new();
        for rule in &root_file.per_file {
            if !rel_target.is_empty() && rule.globs.iter().any(|g| g.matches(rel_target)) {
                if rule.ignore_parent {
                    ignore_global = true;
                    ignore_parent = true;
                    noparent_stop = Some(NoParentStop {
                        owners_file: root_path.to_string(),
                        line: Some(rule.line),
                        per_file: true,
                    });
                }
                for owner in &rule.owners {
                    per_file_grants.push(self.make_grant(
                        owner,
                        root_path,
                        rule.line,
                        None,
                        layer_index,
                        &mut warnings,
                    )?);
                }
                for imp in &rule.imports {
                    per_file_imports.push((root_path.to_string(), imp.clone()));
                }
            }
        }

        let global_imports: Vec<(String, ImportRef)> = root_file
            .imports
            .iter()
            .cloned()
            .map(|imp| (root_path.to_string(), imp))
            .collect();

        // Resolve global imports and per-file imports with separate cycle trackers so a file
        // imported via both cannot drop per-file owners when per-file set noparent is active.
        let imported_global = self.resolve_import_queue(
            root_path,
            global_imports,
            false,
            rel_target,
            layer_index,
            &mut ignore_global,
            &mut ignore_parent,
            &mut noparent_stop,
            &mut per_file_grants,
            &mut warnings,
        )?;
        global_grants.extend(imported_global);

        let imported_per_file = self.resolve_import_queue(
            root_path,
            per_file_imports,
            true,
            rel_target,
            layer_index,
            &mut false,
            &mut false,
            &mut None,
            &mut per_file_grants,
            &mut warnings,
        )?;
        per_file_grants.extend(imported_per_file);

        let mut grants = Vec::new();
        if !ignore_global {
            grants.extend(global_grants);
        }
        grants.extend(per_file_grants);

        let noparent = if ignore_parent { noparent_stop } else { None };
        Ok(ResolvedFileLayer {
            grants,
            noparent,
            warnings,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_import_queue(
        &mut self,
        root_path: &str,
        initial: Vec<(String, ImportRef)>,
        as_per_file: bool,
        rel_target: &str,
        layer_index: usize,
        ignore_global: &mut bool,
        ignore_parent: &mut bool,
        noparent_stop: &mut Option<NoParentStop>,
        per_file_grants: &mut Vec<OwnerGrant>,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<OwnerGrant>, OwnershipError> {
        let mut collected = Vec::new();
        let mut seen: HashSet<(String, ImportMode)> = HashSet::new();
        seen.insert((root_path.to_string(), ImportMode::All));

        let mut queue: VecDeque<ImportQueueItem> = initial
            .into_iter()
            .map(|(from_file, imp)| ImportQueueItem {
                mode: imp.mode,
                from_file,
                import_ref: imp,
                as_per_file,
            })
            .collect();

        while let Some(item) = queue.pop_front() {
            let resolved_path = resolve_import_path(&item.from_file, &item.import_ref.path)
                .map_err(|msg| OwnershipError {
                    path: item.from_file.clone(),
                    message: format!("line {}: {msg}", item.import_ref.line),
                })?;

            if !seen.insert((resolved_path.clone(), item.mode)) {
                continue;
            }

            let Some(imported) = self.load_owners_file(&resolved_path)? else {
                return Err(OwnershipError {
                    path: item.from_file,
                    message: format!(
                        "line {}: imported file '{}' does not exist",
                        item.import_ref.line, resolved_path
                    ),
                });
            };

            if item.mode == ImportMode::All && imported.ignore_parent {
                *ignore_parent = true;
                if noparent_stop.is_none() {
                    *noparent_stop = Some(NoParentStop {
                        owners_file: resolved_path.clone(),
                        line: None,
                        per_file: false,
                    });
                }
            }

            for g in &imported.global_owners {
                let grant = self.make_grant(
                    &g.owner,
                    &resolved_path,
                    g.line,
                    Some(root_path.to_string()),
                    layer_index,
                    warnings,
                )?;
                if item.as_per_file {
                    per_file_grants.push(grant);
                } else {
                    collected.push(grant);
                }
            }

            for rule in &imported.per_file {
                if item.mode == ImportMode::All
                    && !rel_target.is_empty()
                    && rule.globs.iter().any(|g| g.matches(rel_target))
                {
                    if rule.ignore_parent {
                        *ignore_global = true;
                        *ignore_parent = true;
                        *noparent_stop = Some(NoParentStop {
                            owners_file: resolved_path.clone(),
                            line: Some(rule.line),
                            per_file: true,
                        });
                    }
                    for owner in &rule.owners {
                        per_file_grants.push(self.make_grant(
                            owner,
                            &resolved_path,
                            rule.line,
                            Some(root_path.to_string()),
                            layer_index,
                            warnings,
                        )?);
                    }
                    for imp in &rule.imports {
                        queue.push_back(ImportQueueItem {
                            mode: ImportMode::GlobalOnly,
                            from_file: resolved_path.clone(),
                            import_ref: imp.clone(),
                            as_per_file: true,
                        });
                    }
                }
            }

            for imp in &imported.imports {
                // Transitive imports under a `file:` import stay `GlobalOnly`.
                let next_mode = if item.mode == ImportMode::GlobalOnly {
                    ImportMode::GlobalOnly
                } else {
                    imp.mode
                };
                queue.push_back(ImportQueueItem {
                    mode: next_mode,
                    from_file: resolved_path.clone(),
                    import_ref: imp.clone(),
                    as_per_file: item.as_per_file,
                });
            }
        }

        Ok(collected)
    }

    fn make_grant(
        &self,
        owner: &OwnerRef,
        owners_file: &str,
        line: usize,
        imported_from: Option<String>,
        layer_index: usize,
        warnings: &mut Vec<String>,
    ) -> Result<OwnerGrant, OwnershipError> {
        let resolved = self
            .config
            .resolve_owner(owner)
            .map_err(|message| OwnershipError {
                path: owners_file.to_string(),
                message: format!("line {line}: {message}"),
            })?;
        if let ResolvedOwner::UnmappedEmail(email) = &resolved {
            warnings.push(format!(
                "{owners_file}:{line}: email '{email}' has no GitHub mapping in owners.toml [identities]"
            ));
        }
        Ok(OwnerGrant {
            owner: resolved,
            owners_file: owners_file.to_string(),
            line,
            imported_from,
            layer_index,
        })
    }
}

struct ImportQueueItem {
    mode: ImportMode,
    from_file: String,
    import_ref: ImportRef,
    as_per_file: bool,
}

struct ResolvedFileLayer {
    grants: Vec<OwnerGrant>,
    noparent: Option<NoParentStop>,
    warnings: Vec<String>,
}

/// Resolves an import path relative to the importing file (or repo root if starting with `/`).
pub fn resolve_import_path(importing_file: &str, import_path: &str) -> Result<String, String> {
    let mut parts: Vec<&str> = if import_path.starts_with('/') {
        Vec::new()
    } else {
        match importing_file.rsplit_once('/') {
            Some((dir, _)) if !dir.is_empty() => dir.split('/').collect(),
            _ => Vec::new(),
        }
    };

    for seg in import_path.trim_start_matches('/').split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(format!(
                        "import path '{import_path}' escapes repository root"
                    ));
                }
            }
            _ => parts.push(seg),
        }
    }

    if parts.is_empty() {
        return Err(format!("invalid import path '{import_path}'"));
    }
    Ok(parts.join("/"))
}

/// Returns ancestor directories from the file's parent directory up to `""` (root).
pub fn ancestor_dirs(file_path: &str) -> Vec<String> {
    let mut dirs = Vec::new();
    let mut cur = match file_path.rsplit_once('/') {
        Some((dir, _)) => dir,
        None => "",
    };
    loop {
        dirs.push(cur.to_string());
        if cur.is_empty() {
            break;
        }
        cur = match cur.rsplit_once('/') {
            Some((parent, _)) => parent,
            None => "",
        };
    }
    dirs
}

#[cfg(test)]
#[path = "ownership_test.rs"]
mod tests;
