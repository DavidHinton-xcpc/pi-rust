use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags, OptionalExtension,
};
use serde::Serialize;
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const APPLICATION_ID: i64 = 0x5250_494d; // RPIM
const SNAPSHOT_VERSION: i64 = 1;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub(super) path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) node_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) revision: Option<i64>,
    #[serde(skip)]
    pub(super) commit: Option<Uuid>,
    rooms: u64,
    messages: u64,
}

pub fn save(database: &Path, destination: &Path, quiescent: bool) -> Result<Snapshot, String> {
    let database = database
        .canonicalize()
        .map_err(|error| format!("open source room database: {error}"))?;
    let destination = absolute_entry(destination)?;
    require_new(&destination)?;
    let _locks = if quiescent {
        let server = super::server_lock(&database).map_err(|error| {
            format!("stop the source server before a migration backup: {error}")
        })?;
        let access = super::maintenance_lock(&database, true)?;
        Some((server, access))
    } else {
        None
    };
    copy(&database, &destination, false)
}

pub fn restore(source: &Path, destination: &Path) -> Result<Snapshot, String> {
    let source = source
        .canonicalize()
        .map_err(|error| format!("open backup: {error}"))?;
    require_no_sidecars(&source)?;
    let destination = absolute_entry(destination)?;
    require_new(&destination)?;
    copy(&source, &destination, true)
}

pub(super) fn absolute_entry(path: &Path) -> Result<PathBuf, String> {
    let name = path.file_name().ok_or("expected a file path")?;
    let parent = path
        .parent()
        .filter(|part| !part.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()
        .map_err(|error| format!("open database or backup parent directory: {error}"))?;
    Ok(parent.join(name))
}

fn require_absent(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(format!("path already exists: {}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("inspect {}: {error}", path.display())),
    }
}

pub(super) fn require_no_sidecars(path: &Path) -> Result<(), String> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut entry = path.as_os_str().to_owned();
        entry.push(suffix);
        require_absent(Path::new(&entry))?;
    }
    Ok(())
}

fn require_new(path: &Path) -> Result<(), String> {
    require_absent(path)?;
    require_no_sidecars(path)
}

fn copy(source: &Path, destination: &Path, restoring: bool) -> Result<Snapshot, String> {
    let mut input = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("open SQLite source: {error}"))?;
    input
        .busy_timeout(Duration::from_secs(2))
        .map_err(sql_error)?;
    input
        .pragma_update(None, "trusted_schema", false)
        .map_err(sql_error)?;
    let snapshot = input.transaction().map_err(sql_error)?;
    let application_id: i64 = snapshot
        .pragma_query_value(None, "application_id", |row| row.get(0))
        .map_err(sql_error)?;
    let version: i64 = snapshot
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(sql_error)?;
    if restoring {
        if application_id != APPLICATION_ID || version != SNAPSHOT_VERSION {
            return Err("expected an rpi-mess backup in snapshot format v1".into());
        }
    } else if !matches!(
        (application_id, version),
        (0, 0) | (APPLICATION_ID, SNAPSHOT_VERSION)
    ) {
        return Err("source does not have a supported rpi-mess database format".into());
    }
    verify_schema(&snapshot)?;

    let staged = tempfile::NamedTempFile::new_in(
        destination
            .parent()
            .ok_or("missing destination directory")?,
    )
    .map_err(|error| format!("create temporary SQLite snapshot: {error}"))?;
    let mut output = Connection::open(staged.path()).map_err(sql_error)?;
    output
        .pragma_update(None, "trusted_schema", false)
        .map_err(sql_error)?;
    let transfer = Backup::new(&snapshot, &mut output).map_err(sql_error)?;
    copy_pages(&transfer)?;
    drop(transfer);
    // Release the source's read snapshot before validating or syncing the copy.
    drop(snapshot);
    drop(input);

    let mode: String = output
        .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
        .map_err(sql_error)?;
    if mode != "delete" {
        return Err("could not make the snapshot a standalone SQLite file".into());
    }
    output
        .pragma_update(None, "application_id", APPLICATION_ID)
        .map_err(sql_error)?;
    output
        .pragma_update(None, "user_version", SNAPSHOT_VERSION)
        .map_err(sql_error)?;
    let summary = inspect(&output, destination)?;
    output.close().map_err(|(_, error)| sql_error(error))?;
    staged
        .as_file()
        .sync_all()
        .map_err(|error| format!("sync SQLite snapshot: {error}"))?;
    let _locks = if restoring {
        let server = super::server_lock(destination)?;
        let access = super::maintenance_lock(destination, true)?;
        Some((server, access))
    } else {
        None
    };
    require_new(destination)?;
    staged
        .persist_noclobber(destination)
        .map_err(|error| format!("publish SQLite snapshot: {}", error.error))?;
    sync_parent(destination)?;
    Ok(summary)
}

pub(super) fn sync_parent(destination: &Path) -> Result<(), String> {
    #[cfg(not(unix))]
    let _ = destination;
    #[cfg(unix)]
    if let Err(error) = fs::File::open(
        destination
            .parent()
            .ok_or("missing destination directory")?,
    )
    .and_then(|directory| directory.sync_all())
    {
        return Err(format!(
            "snapshot published at {} but directory sync failed: {error}",
            destination.display()
        ));
    }
    Ok(())
}

fn copy_pages(transfer: &Backup<'_, '_>) -> Result<(), String> {
    let mut last_progress = Instant::now();
    loop {
        match transfer.step(256).map_err(sql_error)? {
            StepResult::Done => return Ok(()),
            StepResult::More => {
                last_progress = Instant::now();
                thread::yield_now();
            }
            StepResult::Busy | StepResult::Locked => {
                if last_progress.elapsed() >= Duration::from_secs(5) {
                    return Err("SQLite source stayed busy during the snapshot".into());
                }
                thread::sleep(Duration::from_millis(25));
            }
            _ => return Err("unexpected SQLite snapshot progress".into()),
        }
    }
}

fn verify_schema(conn: &Connection) -> Result<(), String> {
    for (table, query) in [
        ("metadata", "SELECT key, value FROM metadata LIMIT 0"),
        ("rooms", "SELECT id, name FROM rooms LIMIT 0"),
        (
            "members",
            "SELECT id, room, name, kind, token_hash, revoked FROM members LIMIT 0",
        ),
        (
            "invites",
            "SELECT token_hash, room, kind, expires_at FROM invites LIMIT 0",
        ),
        (
            "messages",
            "SELECT room, seq, id, sender, text, sent_at FROM messages LIMIT 0",
        ),
    ] {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1 AND type='table')",
                [table],
                |row| row.get(0),
            )
            .map_err(sql_error)?;
        if !exists || conn.prepare(query).is_err() {
            return Err(format!(
                "not an rpi-mess database: invalid or missing {table} table"
            ));
        }
    }
    let unsupported: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type IN ('trigger', 'view')
         OR upper(sql) LIKE 'CREATE VIRTUAL TABLE %')",
            [],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if unsupported {
        return Err("unsupported SQL objects in room database".into());
    }
    Ok(())
}

pub(super) fn open_snapshot(path: &Path) -> Result<(Connection, Snapshot), String> {
    require_no_sidecars(path)?;
    let file = fs::symlink_metadata(path).map_err(|error| format!("inspect snapshot: {error}"))?;
    if !file.is_file() {
        return Err("snapshot must be a regular file".into());
    }
    let conn =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(sql_error)?;
    conn.pragma_update(None, "trusted_schema", false)
        .map_err(sql_error)?;
    let id: i64 = conn
        .pragma_query_value(None, "application_id", |row| row.get(0))
        .map_err(sql_error)?;
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(sql_error)?;
    if id != APPLICATION_ID || version != SNAPSHOT_VERSION {
        return Err("expected an rpi-mess backup in snapshot format v1".into());
    }
    let pages: u64 = conn
        .pragma_query_value(None, "page_count", |row| row.get(0))
        .map_err(sql_error)?;
    let page_size: u64 = conn
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .map_err(sql_error)?;
    if pages.checked_mul(page_size) != Some(file.len()) {
        return Err("snapshot length does not match the SQLite page count".into());
    }
    verify_schema(&conn)?;
    let summary = inspect(&conn, path)?;
    Ok((conn, summary))
}

fn inspect(conn: &Connection, path: &Path) -> Result<Snapshot, String> {
    let quick_check: String = conn
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .map_err(sql_error)?;
    if quick_check != "ok"
        || conn
            .prepare("PRAGMA foreign_key_check")
            .and_then(|mut query| query.exists([]))
            .map_err(sql_error)?
    {
        return Err("room database failed the SQLite integrity checks".into());
    }
    let node_id: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key='node_id'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    if node_id
        .as_deref()
        .is_some_and(|node_id| Uuid::parse_str(node_id).is_err())
    {
        return Err("room database has an invalid node ID".into());
    }
    let rooms = conn
        .query_row("SELECT COUNT(*) FROM rooms", [], |row| row.get(0))
        .map_err(sql_error)?;
    let messages = conn
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .map_err(sql_error)?;
    let stamp = super::store::replication_stamp(conn).map_err(|error| error.to_string())?;
    Ok(Snapshot {
        path: path.to_string_lossy().into_owned(),
        node_id,
        revision: stamp.map(|stamp| stamp.revision),
        commit: stamp.map(|stamp| stamp.commit),
        rooms,
        messages,
    })
}

fn sql_error(error: rusqlite::Error) -> String {
    format!("SQLite snapshot: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use rpi_mess::wire::{Join, ListTasks, MemberKind, Read, Send, TaskState};

    #[test]
    fn online_snapshot_preserves_node_memberships_messages_and_queued_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.sqlite3");
        let archive = dir.path().join("snapshot.sqlite3");
        let restored = dir.path().join("restored.sqlite3");
        let store = Store::open(&source).unwrap();
        let identity = store.identity().unwrap();
        let room = store.create("Engineering").unwrap();
        let human = store
            .join(Join {
                invite: store.invite(room.id, MemberKind::Human, 600).unwrap(),
                name: "Alice".into(),
            })
            .unwrap();
        let agent = store
            .join(Join {
                invite: store.invite(room.id, MemberKind::Agent, 600).unwrap(),
                name: "Helper".into(),
            })
            .unwrap();
        let revoked = store
            .join(Join {
                invite: store.invite(room.id, MemberKind::Human, 600).unwrap(),
                name: "Excluded".into(),
            })
            .unwrap();
        store.revoke(room.id, revoked.member.id).unwrap();
        let unused_invite = store.invite(room.id, MemberKind::Human, 600).unwrap();
        let mut assignment = Send::new(Uuid::new_v4(), "Review the draft".into());
        assignment.mention = Some(agent.member.id);
        assignment.task = true;
        let root = store.send(room.id, human.token, assignment).unwrap();
        let wal = dir.path().join("source.sqlite3-wal");
        assert!(fs::metadata(wal).unwrap().len() > 0);

        let saved = save(&source, &archive, false).unwrap();
        assert_eq!(saved.node_id.as_deref(), Some(identity.node_id.as_str()));
        assert_eq!((saved.rooms, saved.messages), (1, 1));
        store
            .send(
                room.id,
                human.token,
                Send::new(Uuid::new_v4(), "After backup".into()),
            )
            .unwrap();
        restore(&archive, &restored).unwrap();
        require_no_sidecars(&archive).unwrap();
        require_no_sidecars(&restored).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&archive).unwrap().permissions().mode() & 0o077,
                0
            );
            assert_eq!(
                fs::metadata(&restored).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        let recovered = Store::open(&restored).unwrap();
        let recovered_id = recovered.identity().unwrap();
        assert_eq!(recovered_id.node_id, identity.node_id);
        assert_ne!(recovered_id.owner_epoch, identity.owner_epoch);
        let page = recovered
            .read(room.id, human.token, Read::default())
            .unwrap();
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].seq, root.seq);
        assert_eq!(
            recovered
                .list_tasks(room.id, human.token, ListTasks::default())
                .unwrap()
                .tasks[0]
                .state,
            TaskState::Queued
        );
        assert!(recovered
            .read(room.id, revoked.token, Read::default())
            .is_err());
        assert!(recovered
            .join(Join {
                invite: unused_invite,
                name: "Bob".into()
            })
            .is_ok());
        let new_message = recovered
            .send(
                room.id,
                human.token,
                Send::new(Uuid::new_v4(), "Moved".into()),
            )
            .unwrap();
        assert_eq!(new_message.seq, root.seq + 1);
    }

    #[test]
    fn migration_and_restore_refuse_active_sources_existing_outputs_and_invalid_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.sqlite3");
        let archive = dir.path().join("snapshot.sqlite3");
        let restored = dir.path().join("restored.sqlite3");
        Store::open(&source).unwrap();
        let service = super::super::server_lock(&source).unwrap();
        assert!(save(&source, &archive, true)
            .unwrap_err()
            .contains("stop the source server"));
        assert!(!archive.exists());
        drop(service);
        let admin = super::super::maintenance_lock(&source, false).unwrap();
        assert!(save(&source, &archive, true)
            .unwrap_err()
            .contains("under maintenance"));
        assert!(!archive.exists());
        drop(admin);
        save(&source, &archive, true).unwrap();

        let untagged = dir.path().join("untagged.sqlite3");
        Connection::open(&untagged)
            .unwrap()
            .execute("CREATE TABLE unrelated(id INTEGER)", [])
            .unwrap();
        assert!(restore(&untagged, &restored)
            .unwrap_err()
            .contains("backup in snapshot format"));
        assert!(!restored.exists());
        let corrupt = dir.path().join("damaged.sqlite3");
        fs::write(&corrupt, b"this is not a database").unwrap();
        assert!(restore(&corrupt, &restored).is_err());
        assert!(!restored.exists());
        fs::write(&restored, b"existing file").unwrap();
        assert!(restore(&archive, &restored)
            .unwrap_err()
            .contains("already exists"));
        assert!(save(&source, &restored, false)
            .unwrap_err()
            .contains("already exists"));
        assert_eq!(fs::read(&restored).unwrap(), b"existing file");
        let stale = dir.path().join("unused.sqlite3");
        fs::write(stale.with_file_name("unused.sqlite3-wal"), b"stale sidecar").unwrap();
        assert!(restore(&archive, &stale)
            .unwrap_err()
            .contains("already exists"));
        assert!(!stale.exists());
    }
}
