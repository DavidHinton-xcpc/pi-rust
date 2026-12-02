//! Tiny durable session registry.
//!
//! The native host owns the transcripts; this file only remembers which session
//! ids the workspace has seen, so the sidebar survives a bridge restart and a
//! session can be reopened with `--session-id`.
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionPreferences {
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryEntry {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "projectId", default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    /// Where `title` came from. `None` on older registries means the title was
    /// written before provenance existed, so it is treated like an automatic
    /// placeholder: only a user rename is final.
    #[serde(
        rename = "titleSource",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub title_source: Option<String>,
    #[serde(rename = "parentSessionId", default)]
    pub parent_session_id: Option<String>,
    #[serde(rename = "forkEntryId", default)]
    pub fork_entry_id: Option<String>,
    #[serde(default)]
    pub relation: Option<String>,
    #[serde(rename = "createdAt", default)]
    pub created_at: u64,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: u64,
    /// Unix milliseconds of the most recent authoritative run settlement.
    /// Unlike `updated_at`, ordinary activity, metadata edits and reads do not
    /// change this value. Older registries omit the field and are read as `None`.
    #[serde(rename = "lastTurnEndedAt", default)]
    pub last_turn_ended_at: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RegistryFile {
    sessions: Vec<RegistryEntry>,
    #[serde(default)]
    preferences: HashMap<String, SessionPreferences>,
    #[serde(default, deserialize_with = "resource_records")]
    resources: HashMap<String, crate::resources::ResourceConfiguration>,
    #[serde(default)]
    deletions: HashMap<String, crate::deletion::DeletionPlan>,
}

#[derive(Debug)]
pub struct Registry {
    path: PathBuf,
    entries: Vec<RegistryEntry>,
    attached: HashSet<String>,
    preferences: HashMap<String, SessionPreferences>,
    resources: HashMap<String, crate::resources::ResourceConfiguration>,
    deletions: HashMap<String, crate::deletion::DeletionPlan>,
    /// Latest authoritative turn end per session whose local save failed.
    pending_turn_ends: HashMap<String, u64>,
}

/// Default registry location, outside the project tree.
pub fn default_path() -> PathBuf {
    let base = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(".rpi-web").join("sessions.json")
}

impl Registry {
    pub fn load(path: PathBuf) -> Result<Self, String> {
        let data = match read_registry(&path) {
            Ok(raw) => serde_json::from_slice::<RegistryFile>(&raw)
                .map_err(|e| format!("cannot read session registry: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => RegistryFile::default(),
            Err(e) => return Err(format!("cannot read session registry: {e}")),
        };
        let mut ids = HashSet::new();
        if data.sessions.iter().any(|entry| {
            entry.session_id.trim().is_empty() || !ids.insert(entry.session_id.as_str())
        }) {
            return Err("session registry contains empty or duplicate session ids".into());
        }
        for (id, record) in &data.resources {
            if !ids.contains(id.as_str()) {
                return Err("resource record references unknown session".into());
            }
            record.validate_session(id).map_err(|e| e.to_string())?;
        }
        if data.deletions.len() > 128 {
            return Err("too many pending session deletions".into());
        }
        for (id, plan) in &data.deletions {
            if !ids.contains(id.as_str()) {
                return Err("deletion intent references unknown session".into());
            }
            plan.validate(id)?;
        }
        Ok(Self {
            path,
            entries: data.sessions,
            attached: HashSet::new(),
            preferences: data.preferences,
            resources: data.resources,
            deletions: data.deletions,
            pending_turn_ends: HashMap::new(),
        })
    }

    pub fn deletion(&self, id: &str) -> Option<&crate::deletion::DeletionPlan> {
        self.deletions.get(id)
    }

    /// A deletion intent is supplemental operation metadata, never a transcript.
    /// Persist before the first unlink and retain until all exact files are gone.
    pub fn begin_deletion(
        &mut self,
        id: &str,
        plan: crate::deletion::DeletionPlan,
    ) -> Result<(), String> {
        if self.get(id).is_none() {
            return Err("unknown session".into());
        }
        plan.validate(id)?;
        if self.deletions.contains_key(id) {
            return Err("session deletion is already pending".into());
        }
        if self.deletions.len() >= 128 {
            return Err("too many pending session deletions".into());
        }
        self.deletions.insert(id.to_owned(), plan);
        if let Err(error) = self.save_result() {
            self.deletions.remove(id);
            return Err(error);
        }
        Ok(())
    }

    pub fn resource_configuration(
        &self,
        id: &str,
    ) -> Option<&crate::resources::ResourceConfiguration> {
        self.resources.get(id)
    }

    /// Persist configuration under the existing registry owner. Creation can
    /// register metadata and selection together, before the first native launch.
    pub fn set_resource_configuration(
        &mut self,
        entry: RegistryEntry,
        record: crate::resources::ResourceConfiguration,
    ) -> Result<(), String> {
        record
            .validate_session(&entry.session_id)
            .map_err(|e| e.to_string())?;
        let previous_entries = self.entries.clone();
        let previous_resources = self.resources.clone();
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.session_id == entry.session_id)
        {
            // Configuration writes must not replace a concurrent rename or
            // project/relation metadata with a resource helper's placeholder.
            // A fully prepared publication may only refresh activity time.
            existing.updated_at = existing.updated_at.max(entry.updated_at);
            Self::merge_last_turn_ended_at(existing, entry.last_turn_ended_at);
        } else {
            self.entries.push(entry.clone());
        }
        self.resources.insert(entry.session_id, record);
        if let Err(error) = self.save_result() {
            self.entries = previous_entries;
            self.resources = previous_resources;
            return Err(error);
        }
        Ok(())
    }

    pub fn entries(&self) -> &[RegistryEntry] {
        &self.entries
    }

    pub fn get(&self, session_id: &str) -> Option<&RegistryEntry> {
        self.entries
            .iter()
            .find(|entry| entry.session_id == session_id)
    }

    pub fn preferences(&self, id: &str) -> SessionPreferences {
        self.preferences.get(id).cloned().unwrap_or_default()
    }

    fn update_preferences_in_memory(
        &mut self,
        id: &str,
        pinned: Option<bool>,
        archived: Option<bool>,
        tags: Option<Vec<String>>,
    ) -> (Option<SessionPreferences>, SessionPreferences) {
        let previous = self.preferences.get(id).cloned();
        let value = self.preferences.entry(id.into()).or_default();
        if let Some(pinned) = pinned {
            value.pinned = pinned;
        }
        if let Some(archived) = archived {
            value.archived = archived;
        }
        if let Some(tags) = tags {
            value.tags = tags;
        }
        (previous, value.clone())
    }

    fn restore_preferences(&mut self, id: &str, previous: Option<SessionPreferences>) {
        if let Some(previous) = previous {
            self.preferences.insert(id.into(), previous);
        } else {
            self.preferences.remove(id);
        }
    }

    pub fn update_preferences(
        &mut self,
        id: &str,
        pinned: Option<bool>,
        archived: Option<bool>,
        tags: Option<Vec<String>>,
    ) -> Result<SessionPreferences, String> {
        if self.get(id).is_none() {
            return Err("session not found".into());
        }
        let tags = tags.map(normalize_tags).transpose()?;
        let (previous, result) = self.update_preferences_in_memory(id, pinned, archived, tags);
        if self.attached.contains(id) {
            return Ok(result);
        }
        if let Err(error) = self.save_result() {
            self.restore_preferences(id, previous);
            return Err(error);
        }
        Ok(result)
    }

    /// Apply one metadata patch atomically. A batch containing standalone
    /// sessions persists the registry once. Attached-only batches stay in memory.
    pub fn update_preferences_bulk(
        &mut self,
        ids: &[String],
        pinned: Option<bool>,
        archived: Option<bool>,
        tags: Option<Vec<String>>,
    ) -> Result<Vec<SessionPreferences>, String> {
        let tags = tags.map(normalize_tags).transpose()?;
        if ids.iter().any(|id| self.get(id).is_none()) {
            return Err("session not found".into());
        }
        let mut previous = Vec::with_capacity(ids.len());
        let mut results = Vec::with_capacity(ids.len());
        for id in ids {
            let (old, value) =
                self.update_preferences_in_memory(id, pinned, archived, tags.clone());
            previous.push(old);
            results.push(value);
        }
        if ids.iter().all(|id| self.attached.contains(id)) {
            return Ok(results);
        }
        if let Err(error) = self.save_result() {
            for (id, old) in ids.iter().zip(previous).rev() {
                self.restore_preferences(id, old);
            }
            return Err(error);
        }
        Ok(results)
    }

    // Host areas are rediscovered on startup. An ordinary Web server sharing
    // this registry must never reopen an area Session as a standalone child.
    pub(crate) fn attach(&mut self, entry: RegistryEntry) -> Result<(), String> {
        if self.attached.contains(&entry.session_id) {
            return Ok(());
        }
        if self.get(&entry.session_id).is_some() {
            return Err("shared Host Session id conflicts with the Web registry".into());
        }
        self.attached.insert(entry.session_id.clone());
        self.entries.push(entry);
        Ok(())
    }

    pub fn upsert(&mut self, entry: RegistryEntry) -> Result<(), String> {
        let attached = self.attached.contains(&entry.session_id);
        let previous = match self
            .entries
            .iter_mut()
            .enumerate()
            .find(|(_, existing)| existing.session_id == entry.session_id)
        {
            Some((index, existing)) => {
                let previous = (!attached).then(|| (index, existing.clone()));
                if entry.project_id.is_some() {
                    existing.project_id = entry.project_id;
                }
                if entry.title.is_some() {
                    existing.title = entry.title;
                    existing.title_source = entry.title_source.or(existing.title_source.take());
                }
                if entry.parent_session_id.is_some() {
                    existing.parent_session_id = entry.parent_session_id;
                }
                if entry.fork_entry_id.is_some() {
                    existing.fork_entry_id = entry.fork_entry_id;
                }
                if entry.relation.is_some() {
                    existing.relation = entry.relation;
                }
                existing.updated_at = existing.updated_at.max(entry.updated_at);
                Self::merge_last_turn_ended_at(existing, entry.last_turn_ended_at);
                previous
            }
            None => {
                self.entries.push(entry);
                None
            }
        };
        if attached {
            return Ok(());
        }
        if let Err(error) = self.save_result() {
            if let Some((index, entry)) = previous {
                self.entries[index] = entry;
            } else {
                self.entries.pop();
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn remove(&mut self, session_id: &str) -> Result<bool, String> {
        let previous = self.entries.clone();
        let resources = self.resources.clone();
        let preferences = self.preferences.clone();
        let deletions = self.deletions.clone();
        let before = self.entries.len();
        self.entries.retain(|entry| entry.session_id != session_id);
        let removed = self.entries.len() != before;
        if removed {
            self.preferences.remove(session_id);
            self.resources.remove(session_id);
            self.deletions.remove(session_id);
            if let Err(error) = self.save_result() {
                self.deletions = deletions;
                self.resources = resources;
                self.entries = previous;
                self.preferences = preferences;
                return Err(error);
            }
            self.pending_turn_ends.remove(session_id);
        }
        Ok(removed)
    }

    /// Record the end of a completed run. The caller supplies the settlement
    /// time; the registry never fabricates one and never lets an older event
    /// move the timestamp backwards.
    pub fn note_turn_ended(&mut self, session_id: &str, ended_at: u64) -> Result<bool, String> {
        self.note_turn_ends([(session_id, ended_at)])
    }

    pub(crate) fn flush_turn_ends(
        &mut self,
        settlements: &[(String, u64)],
    ) -> Result<bool, String> {
        let pending = std::mem::take(&mut self.pending_turn_ends);
        self.note_turn_ends(
            pending
                .iter()
                .map(|(id, timestamp)| (id.as_str(), *timestamp))
                .chain(
                    settlements
                        .iter()
                        .map(|(id, timestamp)| (id.as_str(), *timestamp)),
                ),
        )
    }

    fn note_turn_ends<'a>(
        &mut self,
        settlements: impl IntoIterator<Item = (&'a str, u64)>,
    ) -> Result<bool, String> {
        let mut changes = Vec::new();
        let mut save = false;
        for (session_id, ended_at) in settlements {
            let Some((index, entry)) = self
                .entries
                .iter_mut()
                .enumerate()
                .find(|(_, entry)| entry.session_id == session_id)
            else {
                continue;
            };
            if entry
                .last_turn_ended_at
                .is_none_or(|previous| ended_at > previous)
            {
                changes.push((index, entry.last_turn_ended_at));
                entry.last_turn_ended_at = Some(ended_at);
                save |= !self.attached.contains(session_id);
            }
        }
        if save {
            if let Err(error) = self.save_result() {
                for (index, previous) in changes.into_iter().rev() {
                    let entry = &mut self.entries[index];
                    if let Some(timestamp) = entry.last_turn_ended_at {
                        let pending = self
                            .pending_turn_ends
                            .entry(entry.session_id.clone())
                            .or_default();
                        *pending = (*pending).max(timestamp);
                    }
                    entry.last_turn_ended_at = previous;
                }
                return Err(error);
            }
        }
        if !self.pending_turn_ends.is_empty() {
            for (index, _) in &changes {
                let entry = &self.entries[*index];
                if self
                    .pending_turn_ends
                    .get(&entry.session_id)
                    .is_some_and(|time| Some(*time) <= entry.last_turn_ended_at)
                {
                    self.pending_turn_ends.remove(&entry.session_id);
                }
            }
        }
        Ok(!changes.is_empty())
    }

    fn merge_last_turn_ended_at(existing: &mut RegistryEntry, incoming: Option<u64>) {
        if let Some(incoming) = incoming {
            if existing
                .last_turn_ended_at
                .map_or(true, |value| incoming > value)
            {
                existing.last_turn_ended_at = Some(incoming);
            }
        }
    }

    /// An explicit user rename. It is final: naming anchors never replace it.
    pub fn rename(&mut self, session_id: &str, title: String) -> Result<bool, String> {
        self.set_title(session_id, title, crate::naming::TITLE_SOURCE_USER)
    }

    /// Replace a non-user title with a generated one.
    pub fn auto_title(&mut self, session_id: &str, title: String) -> Result<bool, String> {
        self.set_title(session_id, title, crate::naming::TITLE_SOURCE_AUTO)
    }

    fn set_title(&mut self, session_id: &str, title: String, source: &str) -> Result<bool, String> {
        let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.session_id == session_id)
        else {
            return Ok(false);
        };
        let entry = &mut self.entries[index];
        // A user rename is final. An untitled entry, a prompt placeholder and an
        // earlier generated name are all replaceable by a newer anchor.
        if source == crate::naming::TITLE_SOURCE_AUTO
            && !crate::naming::replaceable(entry.title_source.as_deref())
        {
            return Ok(false);
        }
        let previous = entry.clone();
        entry.title = Some(title);
        entry.title_source = Some(source.into());
        entry.updated_at = unix_ms();
        // Area entries are excluded from the serialized registry.
        if self.attached.contains(session_id) {
            return Ok(true);
        }
        if let Err(error) = self.save_result() {
            self.entries[index] = previous;
            return Err(error);
        }
        Ok(true)
    }

    fn save_result(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let file = RegistryFile {
            sessions: self
                .entries
                .iter()
                .filter(|entry| !self.attached.contains(&entry.session_id))
                .cloned()
                .collect(),
            preferences: self
                .preferences
                .iter()
                .filter(|(id, _)| !self.attached.contains(*id))
                .map(|(id, value)| (id.clone(), value.clone()))
                .collect(),
            resources: self.resources.clone(),
            deletions: self.deletions.clone(),
        };
        let raw = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
        if raw.len() > MAX_REGISTRY_BYTES {
            return Err("session registry exceeds byte budget".into());
        }
        atomic_write_registry(&self.path, raw.as_bytes(), |_| Ok(())).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
pub(crate) fn atomic_write_resource_test(
    path: &std::path::Path,
    raw: &[u8],
    stage: u8,
) -> std::io::Result<()> {
    atomic_write_registry(path, raw, |at| {
        let matches = matches!(
            (stage, at),
            (0, RegistryWriteStage::BeforeWrite)
                | (1, RegistryWriteStage::BeforeRename)
                | (2, RegistryWriteStage::AfterRename)
        );
        if matches {
            Err(std::io::Error::other(
                "injected resource decision persistence failure",
            ))
        } else {
            Ok(())
        }
    })
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegistryWriteStage {
    BeforeWrite,
    BeforeRename,
    AfterRename,
}
fn atomic_write_registry(
    path: &std::path::Path,
    raw: &[u8],
    mut checkpoint: impl FnMut(RegistryWriteStage) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::Write;
    struct Temp<'a>(Option<&'a std::path::Path>);
    impl Drop for Temp<'_> {
        fn drop(&mut self) {
            if let Some(path) = self.0 {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    #[cfg(unix)]
    let parent = std::fs::File::open(
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new(".")),
    )?;
    let temp = path.with_extension("json.tmp");
    // Never truncate a stale/foreign temp, follow its link or infer success from
    // it. A crash-left temp needs deliberate owner inspection/removal.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let mut cleanup = Temp(Some(&temp));
    checkpoint(RegistryWriteStage::BeforeWrite)?;
    file.write_all(raw)?;
    file.sync_all()?;
    drop(file);
    checkpoint(RegistryWriteStage::BeforeRename)?;
    std::fs::rename(&temp, path)?;
    // Rename consumed the temporary path. A later writer can create it now.
    cleanup.0 = None;
    checkpoint(RegistryWriteStage::AfterRename)?;
    #[cfg(unix)]
    parent.sync_all()?;
    // Windows std has no portable directory sync. File contents are flushed
    // before rename; acknowledged process-crash persistence is not a claim of
    // power-loss durability for the parent directory/rename on that platform.
    Ok(())
}

const MAX_REGISTRY_BYTES: usize = 128 * 1024 * 1024;
fn read_registry(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut raw = Vec::new();
    file.take(MAX_REGISTRY_BYTES as u64 + 1)
        .read_to_end(&mut raw)?;
    if raw.len() > MAX_REGISTRY_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "session registry exceeds byte budget",
        ));
    }
    Ok(raw)
}
fn resource_records<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<String, crate::resources::ResourceConfiguration>, D::Error> {
    struct Records;
    impl<'de> serde::de::Visitor<'de> for Records {
        type Value = HashMap<String, crate::resources::ResourceConfiguration>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique resource session records")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut records = HashMap::new();
            while let Some((id, record)) =
                map.next_entry::<String, crate::resources::ResourceConfiguration>()?
            {
                if records.insert(id, record).is_some() {
                    return Err(serde::de::Error::custom(
                        "duplicate resource session record",
                    ));
                }
            }
            Ok(records)
        }
    }
    deserializer.deserialize_map(Records)
}

const MAX_TAGS: usize = 12;
const MAX_TAG_LENGTH: usize = 32;

pub(crate) fn normalize_tags(tags: Vec<String>) -> Result<Vec<String>, String> {
    let mut normalized = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        if tag.is_empty() {
            continue;
        }
        if tag.chars().count() > MAX_TAG_LENGTH {
            return Err(format!("tag is longer than {MAX_TAG_LENGTH} characters"));
        }
        if !normalized.iter().any(|item| item == tag) {
            normalized.push(tag.to_owned());
        }
        if normalized.len() > MAX_TAGS {
            return Err(format!("a session can have at most {MAX_TAGS} tags"));
        }
    }
    Ok(normalized)
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_write_does_not_remove_a_successor_temporary_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("registry.json");
        let temp = path.with_extension("json.tmp");

        atomic_write_registry(&path, b"current registry", |stage| {
            if stage == RegistryWriteStage::AfterRename {
                std::fs::write(&temp, b"next writer's temporary data")?;
            }
            Ok(())
        })
        .unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"current registry");
        assert_eq!(
            std::fs::read(&temp).unwrap(),
            b"next writer's temporary data"
        );
    }

    #[cfg(unix)]
    #[test]
    fn registry_write_checks_directory_access_before_replacing_the_file() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("registry");
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("registry.json");
        std::fs::write(
            &path,
            br#"{"sessions":[{"sessionId":"a","title":"Original"}]}"#,
        )
        .unwrap();
        let mut registry = Registry::load(path.clone()).unwrap();
        let original_permissions = std::fs::metadata(&directory).unwrap().permissions();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o300)).unwrap();

        // Privileged runners may bypass directory read permissions.
        if std::fs::File::open(&directory).is_ok() {
            std::fs::set_permissions(&directory, original_permissions).unwrap();
            return;
        }
        let result = registry.rename("a", "Replacement".into());
        std::fs::set_permissions(&directory, original_permissions).unwrap();

        assert!(result.is_err());
        let disk = Registry::load(path).unwrap();
        assert_eq!(
            registry.get("a").unwrap().title.as_deref(),
            Some("Original")
        );
        assert_eq!(disk.get("a").unwrap().title.as_deref(), Some("Original"));
    }

    #[test]
    fn synced_atomic_registry_faults_preserve_prior_bytes_or_report_commit_uncertainty() {
        let root =
            std::env::temp_dir().join(format!("registry-sync-fault-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("registry.json");
        for stage in [
            RegistryWriteStage::BeforeWrite,
            RegistryWriteStage::BeforeRename,
            RegistryWriteStage::AfterRename,
        ] {
            std::fs::write(&path, b"prior durable record").unwrap();
            let result = atomic_write_registry(&path, b"next durable record", |at| {
                if at == stage {
                    Err(std::io::Error::other("injected registry I/O failure"))
                } else {
                    Ok(())
                }
            });
            assert!(result.is_err());
            let expected: &[u8] = if stage == RegistryWriteStage::AfterRename {
                b"next durable record"
            } else {
                b"prior durable record"
            };
            assert_eq!(std::fs::read(&path).unwrap(), expected);
            assert!(!path.with_extension("json.tmp").exists());
        }
        atomic_write_registry(&path, b"acknowledged durable record", |_| Ok(())).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"acknowledged durable record"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn structurally_invalid_registries_are_rejected_without_being_rewritten() {
        let dir = std::env::temp_dir().join(format!("rpi-registry-shape-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("sessions.json");
        for raw in [
            r#"{}"#,
            r#"{"sessions":[{"sessionId":""}]}"#,
            r#"{"sessions":[{"sessionId":"same"},{"sessionId":"same"}]}"#,
        ] {
            std::fs::write(&file, raw).unwrap();
            assert!(Registry::load(file.clone()).is_err());
            assert_eq!(std::fs::read_to_string(&file).unwrap(), raw);
        }
        std::fs::write(&file, r#"{"sessions":[]}"#).unwrap();
        assert!(Registry::load(file).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn last_turn_ended_at_survives_legacy_loads_and_ignores_older_settlements() {
        let dir =
            std::env::temp_dir().join(format!("rpi-web-settle-time-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.json");
        std::fs::write(
            &path,
            r#"{"sessions":[{"sessionId":"legacy","createdAt":1,"updatedAt":9}]}"#,
        )
        .unwrap();
        let mut registry = Registry::load(path.clone()).unwrap();
        assert_eq!(registry.get("legacy").unwrap().last_turn_ended_at, None);

        assert!(registry.note_turn_ended("legacy", 12_000).unwrap());
        assert!(!registry.note_turn_ended("legacy", 11_000).unwrap());
        assert_eq!(
            registry.get("legacy").unwrap().last_turn_ended_at,
            Some(12_000)
        );
        assert!(!registry.note_turn_ended("missing", 13_000).unwrap());

        registry
            .upsert(RegistryEntry {
                session_id: "legacy".into(),
                project_id: None,
                title: None,
                title_source: None,
                parent_session_id: None,
                fork_entry_id: None,
                relation: None,
                created_at: 1,
                updated_at: 13_000,
                last_turn_ended_at: Some(10_000),
            })
            .unwrap();
        assert_eq!(
            registry.get("legacy").unwrap().last_turn_ended_at,
            Some(12_000)
        );
        let reloaded = Registry::load(path).unwrap();
        assert_eq!(
            reloaded.get("legacy").unwrap().last_turn_ended_at,
            Some(12_000)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn turn_end_batch_rolls_back_on_failure_and_retries_with_the_newest_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.json");
        std::fs::write(
            &path,
            r#"{"sessions":[{"sessionId":"a","lastTurnEndedAt":5},{"sessionId":"b"}]}"#,
        )
        .unwrap();
        let mut registry = Registry::load(path.clone()).unwrap();
        let updates = [("a", 10), ("a", 11), ("b", 20), ("b", 19)];

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(registry.note_turn_ends(updates).is_err());
        assert_eq!(registry.get("a").unwrap().last_turn_ended_at, Some(5));
        assert_eq!(registry.get("b").unwrap().last_turn_ended_at, None);

        std::fs::remove_dir(&path).unwrap();
        assert!(registry
            .flush_turn_ends(&[("a".into(), 8), ("b".into(), 21)])
            .unwrap());
        let reopened = Registry::load(path).unwrap();
        assert_eq!(reopened.get("a").unwrap().last_turn_ended_at, Some(11));
        assert_eq!(reopened.get("b").unwrap().last_turn_ended_at, Some(21));
    }

    #[test]
    fn upsert_merges_and_removes() {
        let dir = std::env::temp_dir().join(format!("rpi-web-registry-{}", uuid::Uuid::new_v4()));
        let mut registry = Registry::load(dir.join("sessions.json")).unwrap();
        registry
            .upsert(RegistryEntry {
                session_id: "a".into(),
                project_id: Some("project-a".into()),
                title: None,
                title_source: None,
                parent_session_id: None,
                fork_entry_id: None,
                relation: None,
                created_at: 1,
                updated_at: 1,
                last_turn_ended_at: None,
            })
            .unwrap();
        registry
            .upsert(RegistryEntry {
                session_id: "a".into(),
                project_id: None,
                title: Some("first prompt".into()),
                title_source: None,
                parent_session_id: None,
                fork_entry_id: None,
                relation: None,
                created_at: 1,
                updated_at: 5,
                last_turn_ended_at: None,
            })
            .unwrap();
        let entry = registry.get("a").unwrap();
        assert_eq!(entry.title.as_deref(), Some("first prompt"));
        assert_eq!(entry.updated_at, 5);
        assert_eq!(entry.project_id.as_deref(), Some("project-a"));
        registry
            .update_preferences(
                "a",
                Some(true),
                Some(true),
                Some(vec!["work".into(), "priority".into()]),
            )
            .unwrap();
        let reloaded = Registry::load(dir.join("sessions.json")).unwrap();
        assert!(reloaded.preferences("a").pinned && reloaded.preferences("a").archived);
        assert_eq!(reloaded.preferences("a").tags, ["work", "priority"]);
        registry
            .update_preferences("a", None, Some(false), None)
            .unwrap();
        assert!(registry.preferences("a").pinned && !registry.preferences("a").archived);
        assert!(registry.rename("a", "renamed".into()).unwrap());
        assert_eq!(registry.get("a").unwrap().title.as_deref(), Some("renamed"));
        assert!(registry.remove("a").unwrap());
        assert!(!registry.remove("a").unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn attached_titles_do_not_require_writing_the_registry() {
        let dir = std::env::temp_dir().join(format!("rpi-area-title-{}", uuid::Uuid::new_v4()));
        let path = dir.join("sessions.json");
        let mut registry = Registry::load(path.clone()).unwrap();
        let entry = RegistryEntry {
            session_id: "saved".into(),
            project_id: None,
            title: Some("Saved title".into()),
            title_source: None,
            parent_session_id: None,
            fork_entry_id: None,
            relation: None,
            created_at: 1,
            updated_at: 1,
            last_turn_ended_at: None,
        };
        registry.upsert(entry.clone()).unwrap();
        registry
            .attach(RegistryEntry {
                session_id: "area".into(),
                title: None,
                ..entry
            })
            .unwrap();
        let saved_bytes = std::fs::read(&path).unwrap();
        std::fs::create_dir(path.with_extension("json.tmp")).unwrap();

        let generated = registry.auto_title("area", "Generated".into());
        let renamed = registry.rename("area", "My area".into());
        let preserve_rename = registry.auto_title("area", "Another title".into());
        let failed_durable_rename = registry.rename("saved", "Unsaved".into());
        let current_bytes = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(dir).unwrap();

        assert_eq!(generated, Ok(true));
        assert_eq!(renamed, Ok(true));
        assert_eq!(preserve_rename, Ok(false));
        assert_eq!(
            registry.get("area").unwrap().title.as_deref(),
            Some("My area")
        );
        assert!(failed_durable_rename.is_err());
        assert_eq!(
            registry.get("saved").unwrap().title.as_deref(),
            Some("Saved title")
        );
        assert_eq!(current_bytes, saved_bytes);
    }

    #[test]
    fn reloads_persisted_entries() {
        let dir = std::env::temp_dir().join(format!("rpi-web-registry-{}", uuid::Uuid::new_v4()));
        let path = dir.join("sessions.json");
        let mut registry = Registry::load(path.clone()).unwrap();
        registry
            .upsert(RegistryEntry {
                session_id: "b".into(),
                project_id: Some("project-b".into()),
                title: Some("kept".into()),
                title_source: None,
                parent_session_id: None,
                fork_entry_id: None,
                relation: None,
                created_at: 2,
                updated_at: 2,
                last_turn_ended_at: None,
            })
            .unwrap();
        let reloaded = Registry::load(path).unwrap();
        assert_eq!(reloaded.entries().len(), 1);
        assert_eq!(reloaded.get("b").unwrap().title.as_deref(), Some("kept"));
        assert_eq!(
            reloaded.get("b").unwrap().project_id.as_deref(),
            Some("project-b")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn malformed_registry_is_reported_without_overwriting_it() {
        let dir = std::env::temp_dir().join(format!("rpi-web-registry-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sessions.json");
        std::fs::write(&file, "{damaged").unwrap();
        assert!(Registry::load(file.clone()).is_err());
        assert_eq!(std::fs::read_to_string(file).unwrap(), "{damaged");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn normalizes_and_limits_tags() {
        let dir = std::env::temp_dir().join(format!("rpi-web-tags-{}", uuid::Uuid::new_v4()));
        let mut registry = Registry::load(dir.join("sessions.json")).unwrap();
        registry
            .upsert(RegistryEntry {
                session_id: "tags".into(),
                project_id: None,
                title: None,
                title_source: None,
                parent_session_id: None,
                fork_entry_id: None,
                relation: None,
                created_at: 1,
                updated_at: 1,
                last_turn_ended_at: None,
            })
            .unwrap();
        registry
            .update_preferences(
                "tags",
                None,
                None,
                Some(vec![
                    " work ".into(),
                    "work".into(),
                    "priority".into(),
                    "".into(),
                ]),
            )
            .unwrap();
        assert_eq!(registry.preferences("tags").tags, ["work", "priority"]);
        assert!(registry
            .update_preferences(
                "tags",
                None,
                None,
                Some(vec!["x".repeat(MAX_TAG_LENGTH + 1)]),
            )
            .is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn attached_preferences_do_not_write_the_registry_and_mixed_batches_roll_back() {
        let dir = std::env::temp_dir().join(format!("rpi-area-prefs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("sessions.json");
        let saved_bytes = br#"{"sessions":[{"sessionId":"saved"}]}"#;
        std::fs::write(&path, saved_bytes).unwrap();
        let mut registry = Registry::load(path.clone()).unwrap();
        registry
            .attach(RegistryEntry {
                session_id: "area".into(),
                ..registry.get("saved").unwrap().clone()
            })
            .unwrap();
        std::fs::create_dir(path.with_extension("json.tmp")).unwrap();

        let pin = registry.update_preferences("area", Some(true), None, None);
        let tags = registry.update_preferences_bulk(
            &["area".into()],
            None,
            None,
            Some(vec!["work".into()]),
        );
        let mixed = registry.update_preferences_bulk(
            &["area".into(), "saved".into(), "saved".into()],
            Some(false),
            None,
            Some(vec!["unsaved".into()]),
        );
        let current_bytes = std::fs::read(path).unwrap();
        std::fs::remove_dir_all(dir).unwrap();

        assert!(pin.unwrap().pinned);
        assert_eq!(tags.unwrap()[0].tags, ["work"]);
        assert!(mixed.is_err());
        assert!(registry.preferences("area").pinned);
        assert_eq!(registry.preferences("area").tags, ["work"]);
        assert!(!registry.preferences.contains_key("saved"));
        assert_eq!(current_bytes, saved_bytes);
    }

    #[test]
    fn unknown_session_leaves_bulk_preferences_unchanged() {
        let dir = std::env::temp_dir().join(format!("rpi-bulk-prefs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("sessions.json");
        std::fs::write(&path, br#"{"sessions":[{"sessionId":"saved"}]}"#).unwrap();
        let mut registry = Registry::load(path).unwrap();
        let result = registry.update_preferences_bulk(
            &["saved".into(), "unknown".into()],
            Some(true),
            None,
            None,
        );
        std::fs::remove_dir_all(dir).unwrap();

        assert!(result.is_err());
        assert!(!registry.preferences.contains_key("saved"));
    }

    #[test]
    fn legacy_preferences_default_to_empty_tags() {
        let dir =
            std::env::temp_dir().join(format!("rpi-web-legacy-tags-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.json");
        std::fs::write(&path, r#"{"sessions":[{"sessionId":"legacy"}],"preferences":{"legacy":{"pinned":true,"archived":false}}}"#).unwrap();
        let registry = Registry::load(path).unwrap();
        assert!(registry.preferences("legacy").pinned);
        assert!(registry.preferences("legacy").tags.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_writes_roll_back_all_registry_mutations() {
        let dir = std::env::temp_dir().join(format!("rpi-web-registry-{}", uuid::Uuid::new_v4()));
        let path = dir.join("sessions.json");
        let mut registry = Registry::load(path.clone()).unwrap();
        let entry = RegistryEntry {
            session_id: "kept".into(),
            project_id: None,
            title: Some("Original".into()),
            title_source: None,
            parent_session_id: None,
            fork_entry_id: None,
            relation: None,
            created_at: 1,
            updated_at: 1,
            last_turn_ended_at: None,
        };
        registry.upsert(entry.clone()).unwrap();
        registry
            .update_preferences("kept", Some(true), None, None)
            .unwrap();
        std::fs::create_dir(path.with_extension("json.tmp")).unwrap();
        assert!(registry.rename("kept", "Unsaved".into()).is_err());
        assert!(registry.remove("kept").is_err());
        assert!(registry
            .update_preferences("kept", Some(false), Some(true), None)
            .is_err());
        assert!(registry
            .upsert(RegistryEntry {
                title: Some("Uncommitted replacement".into()),
                title_source: Some("user".into()),
                updated_at: 9,
                last_turn_ended_at: Some(8),
                ..entry.clone()
            })
            .is_err());
        let mut other = entry;
        other.session_id = "unsaved".into();
        assert!(registry.upsert(other).is_err());
        assert_eq!(registry.entries().len(), 1);
        assert_eq!(
            registry.get("kept").unwrap().title.as_deref(),
            Some("Original")
        );
        let kept = registry.get("kept").unwrap();
        assert_eq!(kept.title_source, None);
        assert_eq!(kept.updated_at, 1);
        assert_eq!(kept.last_turn_ended_at, None);
        assert!(registry.preferences("kept").pinned);
        assert!(!registry.preferences("kept").archived);
        assert_eq!(Registry::load(path).unwrap().entries().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
