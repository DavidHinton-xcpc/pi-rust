use super::backup::{self, Snapshot};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdout, Command},
};
use uuid::Uuid;

const STANDBY_FILE: &str = "latest.sqlite3";
pub const DEFAULT_MAX_BYTES: u64 = 1024 * 1024 * 1024;

pub fn backup_stream(
    database: &Path,
    quiescent: bool,
    mut output: impl Write,
) -> Result<(), String> {
    let stage = tempfile::tempdir().map_err(io_error)?;
    let file = stage.path().join("stream.sqlite3");
    let summary = backup::save(database, &file, quiescent)?;
    if summary.node_id.is_none() || summary.revision.is_none() {
        return Err("start the source with this rpi-mess build before exporting a replica".into());
    }
    let mut input = File::open(file).map_err(io_error)?;
    io::copy(&mut input, &mut output).map_err(io_error)?;
    output.flush().map_err(io_error)
}

struct Destination {
    path: PathBuf,
    // Follow holds this lock for its lifetime, including transfers.
    _access: File,
}

impl Destination {
    fn acquire(dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(io_error)?;
        let path = dir.canonicalize().map_err(io_error)?.join(STANDBY_FILE);
        let lock = super::lock_file(&path, ".replica.lock").map_err(io_error)?;
        fs2::FileExt::try_lock_exclusive(&lock)
            .map_err(|error| format!("another process owns this standby directory: {error}"))?;
        Ok(Self {
            path,
            _access: lock,
        })
    }

    fn stage(&self) -> Result<NamedTempFile, String> {
        NamedTempFile::new_in(self.path.parent().ok_or("missing standby directory")?)
            .map_err(io_error)
    }

    fn publish(&self, staged: NamedTempFile, node: Uuid) -> Result<Publication, String> {
        let (candidate, mut summary) = backup::open_snapshot(staged.path())?;
        let (revision, commit) = require_source(&summary, node)?;
        let _server = super::server_lock(&self.path)?;
        let _maintenance = super::maintenance_lock(&self.path, true)?;
        let had_previous = match fs::symlink_metadata(&self.path) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(io_error(error)),
        };
        backup::require_no_sidecars(&self.path)?;
        if had_previous {
            let (previous, current) = backup::open_snapshot(&self.path)?;
            let (previous_revision, previous_commit) = require_source(&current, node)?;
            if revision < previous_revision {
                return Err(format!(
                    "replica revision moved backwards from {previous_revision} to {revision}"
                ));
            }
            if revision == previous_revision {
                if commit != previous_commit {
                    return Err("different source commits share the same replica revision".into());
                }
                return Ok(Publication {
                    status: "unchanged",
                    snapshot: current,
                });
            }
            verify_forward(&previous, &candidate)?;
        }
        drop(candidate);
        staged.as_file().sync_all().map_err(io_error)?;
        if had_previous {
            staged
                .persist(&self.path)
                .map_err(|error| io_error(error.error))?;
        } else {
            staged
                .persist_noclobber(&self.path)
                .map_err(|error| io_error(error.error))?;
        }
        backup::sync_parent(&self.path)?;
        summary.path = self.path.to_string_lossy().into_owned();
        Ok(Publication {
            status: "updated",
            snapshot: summary,
        })
    }
}

#[derive(Serialize)]
pub struct Publication {
    status: &'static str,
    #[serde(flatten)]
    snapshot: Snapshot,
}

fn require_source(snapshot: &Snapshot, expected: Uuid) -> Result<(i64, Uuid), String> {
    let node = snapshot
        .node_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok());
    if node != Some(expected) {
        return Err("snapshot does not belong to the configured source node".into());
    }
    snapshot
        .revision
        .zip(snapshot.commit)
        .ok_or_else(|| "snapshot has no replication revision".into())
}

fn verify_forward(previous: &Connection, incoming: &Connection) -> Result<(), String> {
    // Every room and membership is permanent. A stored message tip must still
    // identify the same ledger entry, and revoked credentials stay revoked.
    let mut rooms = previous
        .prepare(
            "SELECT r.id, m.seq, m.id, m.sender
         FROM rooms r LEFT JOIN messages m ON m.room=r.id AND m.seq=(
             SELECT MAX(seq) FROM messages WHERE room=r.id
         )",
        )
        .map_err(sql_error)?;
    let mut tips = rooms.query([]).map_err(sql_error)?;
    let mut check_tip = incoming.prepare(
        "SELECT EXISTS(SELECT 1 FROM rooms WHERE id=?1)
         AND (?2 IS NULL OR EXISTS(SELECT 1 FROM messages WHERE room=?1 AND seq=?2 AND id=?3 AND sender=?4))",
    ).map_err(sql_error)?;
    while let Some(tip) = tips.next().map_err(sql_error)? {
        let preserved: bool = check_tip
            .query_row(
                params![
                    tip.get::<_, String>(0).map_err(sql_error)?,
                    tip.get::<_, Option<i64>>(1).map_err(sql_error)?,
                    tip.get::<_, Option<String>>(2).map_err(sql_error)?,
                    tip.get::<_, Option<String>>(3).map_err(sql_error)?,
                ],
                |row| row.get(0),
            )
            .map_err(sql_error)?;
        if !preserved {
            return Err("source has diverged from an already replicated room history".into());
        }
    }

    let mut members = previous
        .prepare("SELECT id, room, token_hash, revoked, kind FROM members")
        .map_err(sql_error)?;
    let mut members = members.query([]).map_err(sql_error)?;
    let mut check_member = incoming.prepare(
        "SELECT EXISTS(SELECT 1 FROM members WHERE id=?1 AND room=?2 AND token_hash=?3 AND revoked>=?4 AND kind=?5)",
    ).map_err(sql_error)?;
    while let Some(member) = members.next().map_err(sql_error)? {
        let preserved: bool = check_member
            .query_row(
                params![
                    member.get::<_, String>(0).map_err(sql_error)?,
                    member.get::<_, String>(1).map_err(sql_error)?,
                    member.get::<_, Vec<u8>>(2).map_err(sql_error)?,
                    member.get::<_, i64>(3).map_err(sql_error)?,
                    member.get::<_, i64>(4).map_err(sql_error)?,
                ],
                |row| row.get(0),
            )
            .map_err(sql_error)?;
        if !preserved {
            return Err(
                "source has diverged from already replicated memberships or revocations".into(),
            );
        }
    }
    Ok(())
}

fn byte_limit(max_bytes: u64) -> Result<u64, String> {
    if max_bytes == 0 || max_bytes == u64::MAX {
        return Err("snapshot size limit must be positive and below u64::MAX".into());
    }
    Ok(max_bytes + 1)
}

pub fn receive(
    dir: &Path,
    node: Uuid,
    max_bytes: u64,
    input: impl Read,
) -> Result<Publication, String> {
    let limit = byte_limit(max_bytes)?;
    let destination = Destination::acquire(dir)?;
    let mut staged = destination.stage()?;
    let bytes = io::copy(&mut input.take(limit), staged.as_file_mut()).map_err(io_error)?;
    check_size(bytes, max_bytes)?;
    destination.publish(staged, node)
}

pub fn status(dir: &Path) -> Result<Snapshot, String> {
    let path = dir.canonicalize().map_err(io_error)?.join(STANDBY_FILE);
    let (_, snapshot) = backup::open_snapshot(&path)?;
    if snapshot.node_id.is_none() || snapshot.revision.is_none() {
        return Err("stored standby file does not have replica metadata".into());
    }
    Ok(snapshot)
}

pub async fn follow(
    dir: &Path,
    node: Uuid,
    ssh_target: &str,
    interval: Duration,
    timeout: Duration,
    max_bytes: u64,
    once: bool,
) -> Result<(), String> {
    if ssh_target.is_empty()
        || ssh_target.starts_with('-')
        || !ssh_target.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'_' | b'.' | b'@' | b':' | b'[' | b']')
        })
    {
        return Err("expected an SSH host alias, address, or user@host".into());
    }
    if interval.is_zero() || timeout.is_zero() {
        return Err("replica interval and timeout must be positive".into());
    }
    byte_limit(max_bytes)?;
    let destination = Destination::acquire(dir)?;
    let stop = super::shutdown_signal();
    tokio::pin!(stop);
    loop {
        let mut child = Command::new("ssh")
            .args([
                "-T",
                "-a",
                "-x",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "PermitLocalCommand=no",
                "--",
                ssh_target,
                "rpi-mess",
                "backup-stream",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("start SSH for standby: {error}"))?;
        let stdout = child.stdout.take().ok_or("cannot read SSH output")?;
        let collected = tokio::select! {
            signal = &mut stop => {
                let _ = child.kill().await;
                return signal.map_err(io_error);
            }
            result = tokio::time::timeout(timeout, transfer(&destination, &mut child, stdout, max_bytes)) => {
                result.unwrap_or_else(|_| Err("standby transfer deadline exceeded".into()))
            }
        };
        let result = match collected {
            Ok(staged) => destination.publish(staged, node),
            Err(error) => {
                let _ = child.kill().await;
                Err(error)
            }
        };
        match result {
            Ok(published) => super::print(published)?,
            Err(error) if once => return Err(error),
            Err(error) => eprintln!("rpi-mess standby: {error}"),
        }
        if once {
            return Ok(());
        }
        tokio::select! {
            signal = &mut stop => return signal.map_err(io_error),
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

async fn transfer(
    destination: &Destination,
    child: &mut Child,
    stdout: ChildStdout,
    max_bytes: u64,
) -> Result<NamedTempFile, String> {
    let staged = destination.stage()?;
    let mut output = tokio::fs::File::from_std(staged.reopen().map_err(io_error)?);
    let mut input = stdout.take(byte_limit(max_bytes)?);
    let bytes = tokio::io::copy(&mut input, &mut output)
        .await
        .map_err(io_error)?;
    check_size(bytes, max_bytes)?;
    output.flush().await.map_err(io_error)?;
    let status = child.wait().await.map_err(io_error)?;
    if !status.success() {
        return Err(format!("SSH snapshot command failed with {status}"));
    }
    Ok(staged)
}

fn check_size(bytes: u64, max_bytes: u64) -> Result<(), String> {
    if bytes == 0 {
        Err("standby received no snapshot bytes".into())
    } else if bytes > max_bytes {
        Err("snapshot exceeds the configured standby size limit".into())
    } else {
        Ok(())
    }
}

fn sql_error(error: rusqlite::Error) -> String {
    format!("compare standby snapshots: {error}")
}

fn io_error(error: io::Error) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use rpi_mess::wire::{Join, MemberKind, Read, Send};

    fn export(db: &Path) -> Vec<u8> {
        let mut bytes = Vec::new();
        backup_stream(db, false, &mut bytes).unwrap();
        bytes
    }

    #[test]
    fn validates_snapshots_before_replacing_the_last_usable_replica() {
        let root = tempfile::tempdir().unwrap();
        let primary = root.path().join("primary.sqlite3");
        let replica = root.path().join("standby");
        let store = Store::open(&primary).unwrap();
        let node = Uuid::parse_str(&store.identity().unwrap().node_id).unwrap();
        let room = store.create("Engineering").unwrap();
        let member = store
            .join(Join {
                invite: store.invite(room.id, MemberKind::Human, 60).unwrap(),
                name: "Alice".into(),
            })
            .unwrap();
        let early = export(&primary);
        let first = receive(&replica, node, DEFAULT_MAX_BYTES, early.as_slice()).unwrap();
        assert_eq!(first.status, "updated");
        assert_eq!(
            receive(&replica, node, DEFAULT_MAX_BYTES, early.as_slice())
                .unwrap()
                .status,
            "unchanged"
        );

        store
            .send(
                room.id,
                member.token,
                Send::new(Uuid::new_v4(), "Copied".into()),
            )
            .unwrap();
        let current = export(&primary);
        let update = receive(&replica, node, DEFAULT_MAX_BYTES, current.as_slice()).unwrap();
        assert_eq!(update.status, "updated");
        assert!(update.snapshot.revision.unwrap() > first.snapshot.revision.unwrap());

        let errors = [
            receive(
                &replica,
                node,
                DEFAULT_MAX_BYTES,
                &current[..current.len() - 1],
            ),
            receive(&replica, node, current.len() as u64 - 1, current.as_slice()),
            receive(
                &replica,
                Uuid::new_v4(),
                DEFAULT_MAX_BYTES,
                current.as_slice(),
            ),
            receive(&replica, node, DEFAULT_MAX_BYTES, early.as_slice()),
        ];
        for error in errors {
            assert!(error.is_err());
        }
        assert_eq!(status(&replica).unwrap().revision, update.snapshot.revision);
        assert_eq!(fs::read(replica.join(STANDBY_FILE)).unwrap(), current);

        let moved = root.path().join("recovered.sqlite3");
        backup::restore(&replica.join(STANDBY_FILE), &moved).unwrap();
        let recovered = Store::open(&moved).unwrap();
        assert_eq!(
            recovered
                .read(room.id, member.token, Read::default())
                .unwrap()
                .messages[0]
                .text,
            "Copied"
        );
    }

    #[test]
    fn rejects_same_version_forks_and_higher_revisions_that_retract_revocations() {
        let root = tempfile::tempdir().unwrap();
        let primary = root.path().join("primary.sqlite3");
        let store = Store::open(&primary).unwrap();
        let node = Uuid::parse_str(&store.identity().unwrap().node_id).unwrap();
        let room = store.create("Engineering").unwrap();
        let member = store
            .join(Join {
                invite: store.invite(room.id, MemberKind::Human, 60).unwrap(),
                name: "Alice".into(),
            })
            .unwrap();
        let source_snapshot = root.path().join("old.sqlite3");
        backup::save(&primary, &source_snapshot, false).unwrap();
        let fork_path = root.path().join("fork.sqlite3");
        backup::restore(&source_snapshot, &fork_path).unwrap();
        let fork = Store::open(&fork_path).unwrap();

        let replica = root.path().join("standby");
        store.revoke(room.id, member.member.id).unwrap();
        let accepted = export(&primary);
        receive(&replica, node, DEFAULT_MAX_BYTES, accepted.as_slice()).unwrap();

        fork.invite(room.id, MemberKind::Human, 60).unwrap();
        let same_revision = export(&fork_path);
        assert!(
            receive(&replica, node, DEFAULT_MAX_BYTES, same_revision.as_slice())
                .err()
                .unwrap()
                .contains("same replica revision")
        );
        fork.invite(room.id, MemberKind::Human, 60).unwrap();
        let newer = export(&fork_path);
        assert!(receive(&replica, node, DEFAULT_MAX_BYTES, newer.as_slice())
            .err()
            .unwrap()
            .contains("memberships or revocations"));
        assert_eq!(fs::read(replica.join(STANDBY_FILE)).unwrap(), accepted);
    }
}
