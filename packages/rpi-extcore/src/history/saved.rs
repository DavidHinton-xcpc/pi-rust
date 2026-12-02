//! Owner-resolved bounded location followed by the negotiated canonical native
//! reader. This module never decodes a transcript branch itself.
use crate::resources::*;
#[cfg(test)]
mod tests;
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
const MAX_DISCOVERY_ENTRIES: usize = 32_768;
pub(super) const MAX_DISCOVERY_DIRECTORIES: usize = 256;

pub(super) struct DiscoveryBudget {
    deadline: Instant,
    entries: usize,
    directories: usize,
}

impl DiscoveryBudget {
    pub(super) fn new() -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(2),
            entries: 0,
            directories: 0,
        }
    }

    pub(super) fn record(&mut self, is_directory: bool) -> ResourceResult<()> {
        let (count, limit, message) = if is_directory {
            (
                &mut self.directories,
                MAX_DISCOVERY_DIRECTORIES,
                "saved directory discovery budget exceeded",
            )
        } else {
            (
                &mut self.entries,
                MAX_DISCOVERY_ENTRIES,
                "saved session discovery budget exceeded",
            )
        };
        *count += 1;
        if *count > limit || Instant::now() >= self.deadline {
            return Err(ResourceError::new(
                ResourceErrorKind::LimitExceeded,
                message,
            ));
        }
        Ok(())
    }

    pub(super) fn check_deadline(&self) -> ResourceResult<()> {
        if Instant::now() >= self.deadline {
            return Err(ResourceError::new(
                ResourceErrorKind::LimitExceeded,
                "saved session discovery budget exceeded",
            ));
        }
        Ok(())
    }
}

pub(crate) fn locate(root: &Path, id: &str) -> ResourceResult<PathBuf> {
    let mut budget = DiscoveryBudget::new();
    let root = std::fs::canonicalize(root).map_err(ResourceError::unavailable)?;
    let suffix = format!("_{id}.jsonl");
    let mut found = None;
    let mut inspect = |entry: std::fs::DirEntry| -> ResourceResult<()> {
        if !entry.file_name().to_string_lossy().ends_with(&suffix) {
            return Ok(());
        }
        if !entry
            .file_type()
            .map_err(ResourceError::unavailable)?
            .is_file()
        {
            return Err(ResourceError::conflict(
                "saved session candidate is not a regular native file",
            ));
        }
        let path = std::fs::canonicalize(entry.path()).map_err(ResourceError::unavailable)?;
        if !path.starts_with(&root) || path == root {
            return Err(ResourceError::conflict(
                "saved native session escaped its owner root",
            ));
        }
        super::read_saved_header(&path, id, super::MAX_METADATA_HEADER_BYTES)
            .map_err(ResourceError::unavailable)?;
        if found.replace(path).is_some() {
            return Err(ResourceError::conflict(
                "ambiguous saved native session identity",
            ));
        }
        Ok(())
    };
    for entry in std::fs::read_dir(&root).map_err(ResourceError::unavailable)? {
        let entry = entry.map_err(ResourceError::unavailable)?;
        let directory = entry
            .file_type()
            .map_err(ResourceError::unavailable)?
            .is_dir();
        budget.record(directory)?;
        if directory {
            let path = std::fs::canonicalize(entry.path()).map_err(ResourceError::unavailable)?;
            if !path.starts_with(&root) || path == root {
                return Err(ResourceError::conflict(
                    "saved directory escaped native root",
                ));
            }
            for file in std::fs::read_dir(path).map_err(ResourceError::unavailable)? {
                budget.record(false)?;
                inspect(file.map_err(ResourceError::unavailable)?)?;
            }
        } else {
            inspect(entry)?;
        }
    }
    budget.check_deadline()?;
    found.ok_or_else(|| ResourceError::conflict("no owner-resolved saved native session"))
}
pub(crate) async fn read(
    bin: PathBuf,
    project: PathBuf,
    configured: Option<PathBuf>,
    id: String,
    query: ResourceHistoryRequest,
) -> ResourceResult<crate::resources::saved::SavedReadLease> {
    query.validate()?;
    let resolve_id = id.clone();
    let resolve_project = project.clone();
    let (root, path) = tokio::task::spawn_blocking(move || {
        let root = crate::run_timing::session_root(&resolve_project, configured).map_err(
            |(_, body)| {
                ResourceError::unavailable(
                    body["error"]
                        .as_str()
                        .unwrap_or("cannot resolve native session root"),
                )
            },
        )?;
        let root = std::fs::canonicalize(root).map_err(ResourceError::unavailable)?;
        let path = locate(&root, &resolve_id)?;
        Ok::<_, ResourceError>((root, path))
    })
    .await
    .map_err(|_| ResourceError::unavailable("saved location owner failed"))??;
    crate::resources::saved::read(bin, project, root, path, id, query).await
}
