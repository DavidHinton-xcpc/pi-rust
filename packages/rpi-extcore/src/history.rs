//! Read native transcript branches without projecting a client protocol.
pub mod page;
pub(crate) mod saved;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
};
/// Maximum first-line bytes inspected for native workspace metadata (including newline).
pub const MAX_METADATA_HEADER_BYTES: usize = 64 * 1024;

/// Read-only metadata from the authoritative native v4 transcript header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSessionMetadata {
    pub cwd: PathBuf,
}

/// Read only a bounded first line, validating the native format and exact identity.
/// No branch/messages are parsed or retained; callers may retry after a read error.
/// This is a metadata snapshot, not protection against concurrent local rewrites.
pub fn saved_session_metadata(path: &Path, id: &str) -> Result<SavedSessionMetadata, String> {
    let header = read_saved_header(path, id, MAX_METADATA_HEADER_BYTES)?;
    let cwd = header["cwd"]
        .as_str()
        .ok_or("invalid saved session cwd metadata")?;
    Ok(SavedSessionMetadata { cwd: cwd.into() })
}

/// Reject repeated top-level keys before deserializing a native header.
pub(crate) fn validate_native_header_keys(line: &[u8]) -> Result<(), serde_json::Error> {
    use serde::{
        de::{self, IgnoredAny, MapAccess, Visitor},
        Deserializer as _,
    };
    struct UniqueObjectKeys;
    impl<'de> Visitor<'de> for UniqueObjectKeys {
        type Value = ();

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object with unique keys")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut keys = HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !keys.insert(key) {
                    return Err(de::Error::custom("duplicate JSON object key"));
                }
                map.next_value::<IgnoredAny>()?;
            }
            Ok(())
        }
    }
    let mut deserializer = serde_json::Deserializer::from_slice(line);
    deserializer.deserialize_map(UniqueObjectKeys)?;
    deserializer.end()
}

fn read_saved_header(path: &Path, id: &str, limit: usize) -> Result<Value, String> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    read_saved_header_from(&mut file, id, limit)
}

pub(crate) fn read_saved_header_from(
    file: &mut std::fs::File,
    id: &str,
    limit: usize,
) -> Result<Value, String> {
    // Put the limit below buffering so even read-ahead cannot exceed it.
    let mut reader = BufReader::new(file.take(limit as u64 + 1));
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    if line.len() > limit {
        return Err("saved session header exceeds byte budget".into());
    }
    validate_native_header_keys(line.as_bytes()).map_err(|_| "invalid saved session header")?;
    let header: Value =
        serde_json::from_str(&line).map_err(|_| "invalid saved session header".to_string())?;
    if header["kind"] != "header" || header["version"] != 4 || header["id"] != id {
        return Err("invalid saved session header".into());
    }
    Ok(header)
}

pub fn find_saved_session(directory: &Path, id: &str) -> Result<PathBuf, String> {
    let mut budget = saved::DiscoveryBudget::new();
    let suffix = format!("_{id}.jsonl");
    let mut found = None;
    let directories = std::fs::read_dir(directory)
        .map_err(|_| "unknown sessionId: no saved native session".to_string())?;
    for entry in directories {
        let entry = entry.map_err(|e| e.to_string())?;
        let directory = entry.file_type().map_err(|e| e.to_string())?.is_dir();
        budget.record(directory).map_err(|error| error.message)?;
        if !directory {
            continue;
        }
        for file in std::fs::read_dir(entry.path()).map_err(|e| e.to_string())? {
            budget.record(false).map_err(|error| error.message)?;
            let file = file.map_err(|e| e.to_string())?;
            if !file.file_name().to_string_lossy().ends_with(&suffix)
                || !file.file_type().map_err(|e| e.to_string())?.is_file()
            {
                continue;
            }
            let path = file.path();
            // Older native headers may omit workspace metadata. Retain the
            // compatible header budget for callers that need only identity.
            read_saved_header(&path, id, page::MAX_PAGE_BYTES)?;
            if found.replace(path).is_some() {
                return Err("multiple saved files for sessionId".into());
            }
        }
    }
    budget.check_deadline().map_err(|error| error.message)?;
    found.ok_or_else(|| "unknown sessionId: no saved native session".into())
}

pub fn branch_messages(path: &Path, leaf: Option<&str>) -> Result<Vec<Value>, String> {
    let reader = BufReader::new(std::fs::File::open(path).map_err(|e| e.to_string())?);
    let mut entries = HashMap::new();
    for line in reader.lines().skip(1) {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: Value =
            serde_json::from_str(&line).map_err(|e| format!("invalid session history: {e}"))?;
        if entry["kind"] == "entry" {
            let id = entry["id"]
                .as_str()
                .ok_or("history entry has no id")?
                .to_owned();
            if entries.insert(id, entry).is_some() {
                return Err("duplicate history entry id".into());
            }
        }
    }
    take_branch_messages(entries, leaf)
}

pub fn branch_messages_from_entries<'a>(
    entries: &'a HashMap<String, Value>,
    leaf: Option<&'a str>,
) -> Result<Vec<Value>, String> {
    branch_message_ids(entries, leaf)?
        .into_iter()
        .map(|id| with_entry_id(entries[id]["message"].clone(), id.to_owned()))
        .collect()
}

fn take_branch_messages(
    mut entries: HashMap<String, Value>,
    leaf: Option<&str>,
) -> Result<Vec<Value>, String> {
    let ids: Vec<_> = branch_message_ids(&entries, leaf)?
        .into_iter()
        .map(str::to_owned)
        .collect();
    ids.into_iter()
        .map(|id| {
            let mut entry = entries.remove(&id).expect("validated branch message entry");
            let message = entry
                .get_mut("message")
                .ok_or("invalid saved session message")?;
            with_entry_id(message.take(), id)
        })
        .collect()
}

fn branch_message_ids<'a>(
    entries: &'a HashMap<String, Value>,
    mut leaf: Option<&'a str>,
) -> Result<Vec<&'a str>, String> {
    let mut ids = Vec::new();
    let mut visited = HashSet::new();
    while let Some(id) = leaf {
        if !visited.insert(id) {
            return Err("cycle in saved session history".into());
        }
        let entry = entries
            .get(id)
            .ok_or("saved session history is missing a branch entry")?;
        if entry["type"] == "message" {
            ids.push(id);
        }
        leaf = entry["parentId"].as_str();
    }
    ids.reverse();
    Ok(ids)
}

fn with_entry_id(mut message: Value, id: String) -> Result<Value, String> {
    let fields = message
        .as_object_mut()
        .ok_or("invalid saved session message")?;
    // Identity belongs to the native entry, never to a provider field
    // or a value embedded inside message content.
    fields.insert("entryId".into(), Value::String(id));
    Ok(message)
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use serde_json::json;

    struct HeaderFile(PathBuf);
    impl HeaderFile {
        fn new() -> Self {
            Self(
                std::env::temp_dir()
                    .join(format!("cwd-worker-header-{}.jsonl", uuid::Uuid::new_v4())),
            )
        }
        fn write(&self, value: &Value) {
            std::fs::write(
                &self.0,
                format!("{value}\ninvalid branch JSON is not read\n"),
            )
            .unwrap();
        }
    }
    impl Drop for HeaderFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn legacy_discovery_requires_a_unique_match_within_the_directory_budget() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let archive = root.path().join("archive");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&archive).unwrap();
        let saved = project.join("time_session.jsonl");
        std::fs::write(
            &saved,
            b"{\"kind\":\"header\",\"version\":4,\"id\":\"session\"}\n",
        )
        .unwrap();
        let duplicate = archive.join("other_session.jsonl");
        std::fs::copy(&saved, &duplicate).unwrap();
        assert_eq!(
            find_saved_session(root.path(), "session").unwrap_err(),
            "multiple saved files for sessionId"
        );
        std::fs::remove_file(duplicate).unwrap();

        for index in 2..saved::MAX_DISCOVERY_DIRECTORIES {
            std::fs::create_dir(root.path().join(format!("archive-{index}"))).unwrap();
        }
        assert_eq!(find_saved_session(root.path(), "session").unwrap(), saved);
        std::fs::create_dir(root.path().join("one-extra-directory")).unwrap();
        assert_eq!(
            find_saved_session(root.path(), "session").unwrap_err(),
            "saved directory discovery budget exceeded"
        );
    }

    #[test]
    fn metadata_reads_only_validated_v4_header() {
        let file = HeaderFile::new();
        let header = json!({"kind":"header","version":4,"id":"expected","createdAt":0,"cwd":"workspace","metadata":{}});
        file.write(&header);
        assert_eq!(
            saved_session_metadata(&file.0, "expected").unwrap().cwd,
            PathBuf::from("workspace")
        );
        assert!(saved_session_metadata(&file.0, "other").is_err());
        for (key, value) in [
            ("kind", json!("entry")),
            ("version", json!(3)),
            ("cwd", json!(null)),
            ("cwd", json!(42)),
        ] {
            let mut bad = header.clone();
            bad[key] = value;
            file.write(&bad);
            assert!(
                saved_session_metadata(&file.0, "expected").is_err(),
                "{key}"
            );
        }
        let mut missing = header.clone();
        missing.as_object_mut().unwrap().remove("cwd");
        file.write(&missing);
        assert!(saved_session_metadata(&file.0, "expected").is_err());
        // Retrying after repair has no stale cache/cursor or transcript sidecar.
        file.write(&header);
        assert!(saved_session_metadata(&file.0, "expected").is_ok());
    }

    #[test]
    fn metadata_rejects_duplicate_native_header_keys() {
        let file = HeaderFile::new();
        let header =
            json!({"kind":"header","version":4,"id":"expected","cwd":"workspace","metadata":{}});
        let text = header.to_string();
        let duplicate = format!("{{\"metadata\":{{}},{}\n", &text[1..]);
        std::fs::write(&file.0, duplicate).unwrap();
        assert_eq!(
            saved_session_metadata(&file.0, "expected").unwrap_err(),
            "invalid saved session header"
        );
        file.write(&header);
        assert!(saved_session_metadata(&file.0, "expected").is_ok());
    }

    #[test]
    fn metadata_header_budget_is_limit_plus_one_and_retryable() {
        let file = HeaderFile::new();
        let mut header = json!({"kind":"header","version":4,"id":"expected","createdAt":0,"cwd":"","padding":""});
        let overhead = serde_json::to_vec(&header).unwrap().len() + 1;
        header["padding"] = json!("x".repeat(MAX_METADATA_HEADER_BYTES - overhead));
        file.write(&header);
        assert!(saved_session_metadata(&file.0, "expected").is_ok());
        header["padding"] = json!("x".repeat(MAX_METADATA_HEADER_BYTES - overhead + 1));
        file.write(&header);
        assert_eq!(
            saved_session_metadata(&file.0, "expected").unwrap_err(),
            "saved session header exceeds byte budget"
        );
    }
}
