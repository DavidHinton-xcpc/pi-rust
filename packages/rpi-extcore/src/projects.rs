//! Persistent project catalog. Browser-created projects stay inside the managed root.
use crate::workspace::Project;
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize)]
struct SavedProject {
    name: String,
    path: PathBuf,
    #[serde(default)]
    archived: bool,
}

pub struct Projects {
    pub entries: Vec<Project>,
    pub root: PathBuf,
    file: PathBuf,
    saved: Vec<SavedProject>,
}

pub(crate) struct ProjectCreation {
    project: Project,
    init_git: bool,
}

impl ProjectCreation {
    pub(crate) async fn initialize(self) -> Result<Project, String> {
        if self.init_git {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                crate::process::background_command("git")
                    .args(["-c", "core.fsmonitor=false", "init", "--quiet"])
                    .arg(&self.project.root)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status(),
            )
            .await;
            if !matches!(result, Ok(Ok(status)) if status.success()) {
                return Err("Git initialization failed after creating the folder. Use Open folder to add it.".into());
            }
        }
        Ok(self.project)
    }
}

impl Projects {
    pub fn load(configured: Vec<Project>, root: PathBuf, file: PathBuf) -> Result<Self, String> {
        Self::load_with_fallback(configured, root, file, None)
    }

    pub(crate) fn load_for_registry(
        configured: Vec<Project>,
        root: PathBuf,
        registry: &Path,
    ) -> Result<Self, String> {
        let name = registry
            .file_name()
            .ok_or_else(|| "registry path must include a filename".to_string())?;
        let legacy = registry.with_file_name("projects.json");
        if name == "sessions.json" {
            return Self::load(configured, root, legacy);
        }
        let fallback = (name != "projects.json").then_some(legacy);
        let file = registry.with_file_name(".rpi-project-catalogs").join(name);
        Self::load_with_fallback(configured, root, file, fallback.as_deref())
    }

    fn load_with_fallback(
        configured: Vec<Project>,
        root: PathBuf,
        file: PathBuf,
        fallback: Option<&Path>,
    ) -> Result<Self, String> {
        std::fs::create_dir_all(&root)
            .map_err(|e| format!("cannot create projects directory: {e}"))?;
        let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
        let bytes = std::fs::read(&file).or_else(|error| match fallback {
            Some(legacy) if error.kind() == std::io::ErrorKind::NotFound => std::fs::read(legacy),
            _ => Err(error),
        });
        let saved: Vec<SavedProject> = match bytes {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("cannot read project catalog: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("cannot read project catalog: {e}")),
        };
        let mut entries = configured;
        for item in &saved {
            if let Ok(mut project) = Project::new(&item.path) {
                // Configured roots already have admission. The managed-root
                // check applies when loading an additional project.
                if let Some(existing) = entries.iter_mut().find(|p| p.root == project.root) {
                    existing.name = item.name.clone();
                    existing.archived = item.archived;
                } else if is_managed_project(&root, &project.root) {
                    project.name = item.name.clone();
                    project.archived = item.archived;
                    entries.push(project);
                }
            }
        }
        Ok(Self {
            entries,
            root,
            file,
            saved,
        })
    }

    pub async fn add(
        &mut self,
        name: &str,
        existing: Option<&str>,
        init_git: bool,
    ) -> Result<Project, String> {
        let project = self
            .prepare_add(name, existing, init_git)?
            .initialize()
            .await?;
        self.publish_add(project)
    }

    pub(crate) fn prepare_add(
        &self,
        name: &str,
        existing: Option<&str>,
        init_git: bool,
    ) -> Result<ProjectCreation, String> {
        let name = project_name(name)?;
        let path = if let Some(existing) = existing {
            let path = Path::new(existing);
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                self.root.join(path)
            };
            let canonical =
                std::fs::canonicalize(&path).map_err(|_| "directory does not exist".to_string())?;
            if !is_managed_project(&self.root, &canonical) {
                return Err("choose a folder inside the projects directory".into());
            }
            canonical
        } else {
            let target = self.root.join(&name);
            std::fs::create_dir(&target).map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    "a folder with this name already exists; use Open folder".into()
                } else {
                    format!("cannot create project: {e}")
                }
            })?;
            target
        };
        let mut project = Project::new(&path).map_err(|e| e.to_string())?;
        if self.entries.iter().any(|p| p.id == project.id) {
            return Err("this project is already in the workspace".into());
        }
        project.name = name;
        Ok(ProjectCreation {
            project,
            init_git: existing.is_none() && init_git,
        })
    }

    pub(crate) fn publish_add(&mut self, project: Project) -> Result<Project, String> {
        self.saved.push(SavedProject {
            name: project.name.clone(),
            path: project.root.clone(),
            archived: false,
        });
        if let Err(error) = self.save() {
            self.saved.pop();
            return Err(error);
        }
        self.entries.push(project.clone());
        Ok(project)
    }

    pub async fn rename(&mut self, id: &str, name: &str) -> Result<Project, String> {
        let name = project_name(name)?;
        let index = self
            .entries
            .iter()
            .position(|project| project.id == id)
            .ok_or_else(|| "project is not configured".to_string())?;
        let previous_name = self.entries[index].name.clone();
        let previous_saved = self.saved.clone();
        let path = self.entries[index].root.clone();
        self.entries[index].name = name.clone();
        if let Some(saved) = self.saved.iter_mut().find(|item| item.path == path) {
            saved.name = name;
        } else {
            self.saved.push(SavedProject {
                name: self.entries[index].name.clone(),
                path,
                archived: self.entries[index].archived,
            });
        }
        if let Err(error) = self.save() {
            self.entries[index].name = previous_name;
            self.saved = previous_saved;
            return Err(error);
        }
        Ok(self.entries[index].clone())
    }

    pub async fn set_archived(&mut self, id: &str, archived: bool) -> Result<Project, String> {
        let index = self
            .entries
            .iter()
            .position(|project| project.id == id)
            .ok_or_else(|| "project is not configured".to_string())?;
        let previous = self.entries[index].archived;
        let previous_saved = self.saved.clone();
        let path = self.entries[index].root.clone();
        self.entries[index].archived = archived;
        if let Some(saved) = self.saved.iter_mut().find(|item| item.path == path) {
            saved.archived = archived;
        } else {
            self.saved.push(SavedProject {
                name: self.entries[index].name.clone(),
                path,
                archived,
            });
        }
        if let Err(error) = self.save() {
            self.entries[index].archived = previous;
            self.saved = previous_saved;
            return Err(error);
        }
        Ok(self.entries[index].clone())
    }

    fn save(&self) -> Result<(), String> {
        let parent = self
            .file
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let bytes = serde_json::to_vec_pretty(&self.saved).map_err(|e| e.to_string())?;
        let staging = parent.join(format!(".rpi-projects-{}.tmp", uuid::Uuid::new_v4()));
        let mut writer = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
            .map_err(|e| format!("cannot stage project catalog: {e}"))?;
        let written = writer.write_all(&bytes).and_then(|()| writer.sync_all());
        drop(writer);
        let result = written.and_then(|()| std::fs::rename(&staging, &self.file));
        if result.is_err() {
            let _ = std::fs::remove_file(&staging);
        }
        result.map_err(|e| format!("cannot save project catalog: {e}"))
    }
}

fn is_managed_project(root: &Path, path: &Path) -> bool {
    path != root && path.starts_with(root)
}

fn project_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > 80
        || name
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
        || name.ends_with(['.', ' '])
        || name.starts_with('.')
        || Path::new(name)
            .components()
            .any(|p| !matches!(p, Component::Normal(_)))
    {
        return Err(
            "use 1–80 characters without path separators or reserved filename characters".into(),
        );
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    if [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ]
    .contains(&stem.as_str())
    {
        return Err("this name is reserved by the operating system".into());
    }
    Ok(name.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn catalog_write_failure_keeps_existing_projects_and_can_be_recovered() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("projects");
        let file = temp.path().join("projects.json");
        let mut store = Projects::load(Vec::new(), root.clone(), file.clone()).unwrap();
        let first = store.add("first", None, false).await.unwrap();
        let original = std::fs::read(&file).unwrap();
        let backup = temp.path().join("confirmed.json");
        std::fs::rename(&file, &backup).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(store.add("second", None, false).await.is_err());
        assert_eq!(store.entries.len(), 1);
        assert_eq!(store.saved.len(), 1);
        assert_eq!(std::fs::read(&backup).unwrap(), original);
        let mut names = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["confirmed.json", "projects", "projects.json"]);
        assert!(root.join("second").is_dir());
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(backup, &file).unwrap();
        let recovered = store.add("second", Some("second"), false).await.unwrap();
        let loaded = Projects::load(Vec::new(), root, file.clone()).unwrap();
        assert_eq!(loaded.entries.len(), 2);
        assert_eq!(loaded.entries[0].id, first.id);
        assert_eq!(loaded.entries[1].id, recovered.id);
        std::fs::write(&file, b"broken JSON").unwrap();
        assert!(Projects::load(Vec::new(), temp.path().join("projects"), file).is_err());
    }
    #[tokio::test]
    async fn configured_projects_restore_metadata_outside_the_managed_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("managed");
        let file = temp.path().join("projects.json");
        let configured_path = temp.path().join("configured");
        let removed_path = temp.path().join("previously-configured");
        std::fs::create_dir(&configured_path).unwrap();
        std::fs::create_dir(&removed_path).unwrap();
        let configured = Project::new(&configured_path).unwrap();
        let removed = Project::new(&removed_path).unwrap();

        let mut store = Projects::load(
            vec![configured.clone(), removed.clone()],
            root.clone(),
            file.clone(),
        )
        .unwrap();
        store
            .rename(&configured.id, "Configured display name")
            .await
            .unwrap();
        store.set_archived(&configured.id, true).await.unwrap();
        store
            .rename(&removed.id, "Previous display name")
            .await
            .unwrap();

        let loaded = Projects::load(vec![configured.clone()], root, file).unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].id, configured.id);
        assert_eq!(loaded.entries[0].name, "Configured display name");
        assert!(loaded.entries[0].archived);
    }

    #[tokio::test]
    async fn the_managed_root_itself_requires_explicit_configuration() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("managed");
        let child_path = root.join("configured-child");
        let file = temp.path().join("projects.json");
        std::fs::create_dir_all(&child_path).unwrap();
        let managed = Project::new(&root).unwrap();
        let child = Project::new(&child_path).unwrap();

        let mut store = Projects::load(vec![managed.clone()], root.clone(), file.clone()).unwrap();
        store
            .rename(&managed.id, "Managed display name")
            .await
            .unwrap();
        store.set_archived(&managed.id, true).await.unwrap();
        let added = store.add("saved-child", None, false).await.unwrap();

        let loaded = Projects::load(vec![child.clone()], root.clone(), file.clone()).unwrap();
        let ids: Vec<_> = loaded.entries.iter().map(|project| &project.id).collect();
        assert_eq!(ids, vec![&child.id, &added.id]);

        let explicitly_configured = Projects::load(vec![managed], root, file).unwrap();
        assert_eq!(
            explicitly_configured.entries[0].name,
            "Managed display name"
        );
        assert!(explicitly_configured.entries[0].archived);
    }

    #[tokio::test]
    async fn project_names_can_be_renamed_without_moving_the_directory() {
        let temp =
            std::env::temp_dir().join(format!("rpi-project-rename-{}", uuid::Uuid::new_v4()));
        let root = temp.join("projects");
        let file = temp.join("projects.json");
        let mut store = Projects::load(Vec::new(), root, file.clone()).unwrap();
        let project = store.add("before", None, false).await.unwrap();
        let renamed = store.rename(&project.id, "after").await.unwrap();
        assert_eq!(renamed.name, "after");
        assert_eq!(renamed.root, project.root);
        let loaded = Projects::load(
            vec![Project::new(&project.root).unwrap()],
            temp.join("projects"),
            file,
        )
        .unwrap();
        assert_eq!(loaded.entries[0].name, "after");
        assert_eq!(loaded.entries[0].root, project.root);
        std::fs::remove_dir_all(temp).unwrap();
    }
    #[tokio::test]
    async fn catalog_save_leaves_an_existing_staging_file_intact() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("projects");
        let file = temp.path().join("projects.json");
        let mut store = Projects::load(Vec::new(), root.clone(), file.clone()).unwrap();
        let staging = file.with_extension("json.tmp");
        std::fs::write(&staging, b"previous staging data").unwrap();
        let project = store.add("new project", None, false).await.unwrap();

        assert_eq!(
            std::fs::read(&staging).ok().as_deref(),
            Some(b"previous staging data".as_slice())
        );
        let loaded = Projects::load(Vec::new(), root, file).unwrap();
        assert_eq!(loaded.entries[0].id, project.id);
    }

    #[tokio::test]
    async fn project_archive_state_persists_across_catalog_reload() {
        let temp =
            std::env::temp_dir().join(format!("rpi-project-archive-{}", uuid::Uuid::new_v4()));
        let root = temp.join("projects");
        let file = temp.join("projects.json");
        let mut store = Projects::load(Vec::new(), root.clone(), file.clone()).unwrap();
        let project = store.add("archived", None, false).await.unwrap();
        let archived = store.set_archived(&project.id, true).await.unwrap();
        assert!(archived.archived);
        let loaded = Projects::load(Vec::new(), root, file).unwrap();
        assert!(loaded.entries[0].archived);
        std::fs::remove_dir_all(temp).unwrap();
    }
    #[tokio::test]
    async fn new_projects_persist_and_cannot_escape_the_managed_root() {
        let temp = std::env::temp_dir().join(format!("rpi-projects-{}", uuid::Uuid::new_v4()));
        let root = temp.join("projects");
        let file = temp.join("projects.json");
        let mut store = Projects::load(Vec::new(), root.clone(), file.clone()).unwrap();
        let project = store.add("我的项目", None, true).await.unwrap();
        assert!(project.root.join(".git").is_dir());
        assert!(store.add("我的项目", None, false).await.is_err());
        assert!(store
            .add("escape", Some(temp.to_str().unwrap()), false)
            .await
            .is_err());
        for bad in ["../escape", ".", "a/b", "CON", "NUL.txt", "a\\b"] {
            assert!(store.add(bad, None, false).await.is_err());
        }
        let loaded = Projects::load(Vec::new(), root, file).unwrap();
        assert_eq!(loaded.entries[0].id, project.id);
        std::fs::remove_dir_all(temp).unwrap();
    }
}
