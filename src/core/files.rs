use std::collections::BTreeMap;

use anyhow::{bail, Result};

use crate::core::owners_file::is_valid_owners_filename;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEntry {
    Regular(String),
    NotRegular(String),
}

/// All ownership files (`owners.toml`, `OWNERS`, `*_OWNERS`, `OWNERS_*`) loaded up front.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnershipFiles(BTreeMap<String, FileEntry>);

impl OwnershipFiles {
    pub fn insert_regular(&mut self, path: impl Into<String>, content: impl Into<String>) {
        self.0
            .insert(path.into(), FileEntry::Regular(content.into()));
    }

    pub fn insert_non_regular(&mut self, path: impl Into<String>, kind: impl Into<String>) {
        self.0
            .insert(path.into(), FileEntry::NotRegular(kind.into()));
    }

    pub fn get(&self, path: &str) -> Option<&FileEntry> {
        self.0.get(path)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &FileEntry)> {
        self.0.iter()
    }

    pub fn read_regular(&self, path: &str) -> Result<Option<&str>> {
        match self.0.get(path) {
            None => Ok(None),
            Some(FileEntry::Regular(text)) => Ok(Some(text.as_str())),
            Some(FileEntry::NotRegular(kind)) => {
                bail!("{path}: expected a regular file, found {kind}")
            }
        }
    }
}

pub fn is_ownership_path(path: &str) -> bool {
    path == "owners.toml" || is_valid_owners_filename(path)
}
