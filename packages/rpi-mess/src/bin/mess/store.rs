use rpi_mess::wire::{
    Join, Joined, Member, MemberKind, Message, Page, Read, Room, Send, TaskEvent, TaskState,
    MAX_PAGE, MAX_TEXT,
};
use rpi_node_core::NodeIdentity;
use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub struct Store(Mutex<Connection>);

#[path = "tasks.rs"]
mod tasks;

#[derive(Debug)]
pub enum Error {
    Input(&'static str),
    Denied,
    Missing,
    Conflict,
    CursorConflict,
    Database(rusqlite::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Input(message) => f.write_str(message),
            Self::Denied => f.write_str("valid room credentials or invitation required"),
            Self::Missing => f.write_str("room or member not found"),
            Self::Conflict => f.write_str("message ID was already used with a different payload"),
            Self::CursorConflict => f.write_str(rpi_mess::wire::DIVERGED_CURSOR),
            Self::Database(error) => write!(f, "database error: {error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn hash(token: Uuid) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn name(value: &str) -> Result<&str, Error> {
    let value = value.trim();
    if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
        return Err(Error::Input(
            "name must contain 1 to 128 UTF-8 bytes of printable text",
        ));
    }
    Ok(value)
}

fn uuid_column(row: &Row<'_>, column: usize) -> rusqlite::Result<Uuid> {
    let value = row.get_ref(column)?.as_str()?;
    Uuid::parse_str(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn kind_value(kind: MemberKind) -> i64 {
    match kind {
        MemberKind::Human => 0,
        MemberKind::Agent => 1,
    }
}

fn member_columns(row: &Row<'_>, start: usize) -> rusqlite::Result<Member> {
    Ok(Member {
        id: uuid_column(row, start)?,
        name: row.get(start + 1)?,
        kind: if row.get::<_, i64>(start + 2)? == 0 {
            MemberKind::Human
        } else {
            MemberKind::Agent
        },
    })
}

fn message_row(row: &Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        seq: row.get(0)?,
        message_id: uuid_column(row, 1)?,
        text: row.get(2)?,
        sent_at: row.get(3)?,
        sender: member_columns(row, 4)?,
        mention: match row.get::<_, Option<String>>(7)? {
            Some(_) => Some(uuid_column(row, 7)?),
            None => None,
        },
        reply_to: row.get(8)?,
        task: row
            .get::<_, Option<i64>>(9)?
            .map(|seq| {
                Ok::<_, rusqlite::Error>(TaskEvent {
                    task_seq: seq,
                    state: tasks::state_column(row, 10)?,
                })
            })
            .transpose()?,
    })
}

const MESSAGE_SELECT: &str =
    "SELECT m.seq, m.id, m.text, m.sent_at, s.id, s.name, s.kind, l.mention, l.reply_to, e.task_seq, e.state
     FROM messages m JOIN members s ON s.id = m.sender
     LEFT JOIN message_links l ON l.room = m.room AND l.seq = m.seq
     LEFT JOIN task_events e ON e.room = m.room AND e.seq = m.seq";

fn authorize(conn: &Connection, room: Uuid, token: Uuid) -> Result<Member, Error> {
    conn.query_row(
        "SELECT id, name, kind FROM members WHERE room = ?1 AND token_hash = ?2 AND revoked = 0",
        params![room.to_string(), hash(token)],
        |row| member_columns(row, 0),
    )
    .optional()?
    .ok_or(Error::Denied)
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, Error> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(2))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS rooms (id TEXT PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS members (
                 id TEXT PRIMARY KEY, room TEXT NOT NULL REFERENCES rooms(id),
                 name TEXT NOT NULL, kind INTEGER NOT NULL, token_hash BLOB NOT NULL UNIQUE,
                 revoked INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS invites (
                 token_hash BLOB PRIMARY KEY, room TEXT NOT NULL REFERENCES rooms(id),
                 kind INTEGER NOT NULL, expires_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS messages (
                 room TEXT NOT NULL REFERENCES rooms(id), seq INTEGER NOT NULL,
                 id TEXT NOT NULL, sender TEXT NOT NULL REFERENCES members(id),
                 text TEXT NOT NULL, sent_at INTEGER NOT NULL,
                 PRIMARY KEY (room, seq), UNIQUE (room, sender, id)
             );
             CREATE TABLE IF NOT EXISTS message_links (
                 room TEXT NOT NULL, seq INTEGER NOT NULL, mention TEXT REFERENCES members(id),
                 reply_to INTEGER,
                 PRIMARY KEY (room, seq), UNIQUE (room, reply_to),
                 FOREIGN KEY (room, seq) REFERENCES messages(room, seq),
                 FOREIGN KEY (room, reply_to) REFERENCES messages(room, seq)
             );
             CREATE TABLE IF NOT EXISTS room_tasks (
                 room TEXT NOT NULL, seq INTEGER NOT NULL, assignee TEXT NOT NULL REFERENCES members(id),
                 state TEXT NOT NULL, last_event_seq INTEGER NOT NULL, attempt TEXT, lease_until INTEGER,
                 PRIMARY KEY (room, seq), UNIQUE (room, attempt),
                 FOREIGN KEY (room, seq) REFERENCES messages(room, seq),
                 FOREIGN KEY (room, last_event_seq) REFERENCES messages(room, seq)
             );
             CREATE INDEX IF NOT EXISTS room_tasks_queue ON room_tasks(room, assignee, state, seq);
             CREATE TABLE IF NOT EXISTS task_events (
                 room TEXT NOT NULL, seq INTEGER NOT NULL, task_seq INTEGER NOT NULL, state TEXT NOT NULL,
                 PRIMARY KEY (room, seq),
                 FOREIGN KEY (room, seq) REFERENCES messages(room, seq),
                 FOREIGN KEY (room, task_seq) REFERENCES room_tasks(room, seq)
             );
             CREATE INDEX IF NOT EXISTS task_events_thread ON task_events(room, task_seq, seq);",
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO metadata(key, value) VALUES ('replication_stamp', ?1)",
            [format!("0:{}", Uuid::new_v4())],
        )?;
        Ok(Self(Mutex::new(conn)))
    }

    pub fn identity(&self) -> Result<NodeIdentity, Error> {
        let conn = self.0.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO metadata(key, value) VALUES ('node_id', ?1)",
            [Uuid::new_v4().to_string()],
        )?;
        let node_id = conn.query_row(
            "SELECT value FROM metadata WHERE key = 'node_id'",
            [],
            |row| row.get(0),
        )?;
        Ok(NodeIdentity {
            node_id,
            owner_epoch: Uuid::new_v4().to_string(),
        })
    }

    pub fn create(&self, label: &str) -> Result<Room, Error> {
        let room = Room {
            id: Uuid::new_v4(),
            name: name(label)?.to_owned(),
        };
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO rooms(id, name) VALUES (?1, ?2)",
            params![room.id.to_string(), room.name],
        )?;
        record_revision(&tx)?;
        tx.commit()?;
        Ok(room)
    }

    pub fn rooms(&self) -> Result<Vec<Room>, Error> {
        let conn = self.0.lock().unwrap();
        let mut statement = conn.prepare("SELECT id, name FROM rooms ORDER BY name, id")?;
        let rows = statement.query_map([], |row| {
            Ok(Room {
                id: uuid_column(row, 0)?,
                name: row.get(1)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn members(&self, room: Uuid) -> Result<Vec<Member>, Error> {
        let conn = self.0.lock().unwrap();
        let mut statement = conn.prepare(
            "SELECT id, name, kind FROM members WHERE room = ?1 AND revoked = 0 ORDER BY name, id",
        )?;
        let rows = statement.query_map([room.to_string()], |row| member_columns(row, 0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn invite(&self, room: Uuid, kind: MemberKind, ttl: u32) -> Result<Uuid, Error> {
        if !(1..=604_800).contains(&ttl) {
            return Err(Error::Input(
                "invite lifetime must be between 1 and 604800 seconds",
            ));
        }
        let token = Uuid::new_v4();
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM invites WHERE expires_at <= ?1", [now()])?;
        let inserted = tx.execute(
            "INSERT INTO invites(token_hash, room, kind, expires_at)
             SELECT ?1, id, ?2, ?3 FROM rooms WHERE id = ?4",
            params![
                hash(token),
                kind_value(kind),
                now() + i64::from(ttl),
                room.to_string()
            ],
        )?;
        if inserted == 0 {
            return Err(Error::Missing);
        }
        record_revision(&tx)?;
        tx.commit()?;
        Ok(token)
    }

    pub fn join(&self, request: Join) -> Result<Joined, Error> {
        let label = name(&request.name)?;
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let digest = hash(request.invite);
        let (room, kind) = tx
            .query_row(
                "SELECT r.id, r.name, i.kind FROM invites i JOIN rooms r ON r.id = i.room
             WHERE i.token_hash = ?1 AND i.expires_at > ?2",
                params![digest, now()],
                |row| {
                    Ok((
                        Room {
                            id: uuid_column(row, 0)?,
                            name: row.get(1)?,
                        },
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?
            .ok_or(Error::Denied)?;
        let token = Uuid::new_v4();
        let member = Member {
            id: Uuid::new_v4(),
            name: label.to_owned(),
            kind: if kind == 0 {
                MemberKind::Human
            } else {
                MemberKind::Agent
            },
        };
        tx.execute("DELETE FROM invites WHERE token_hash = ?1", [digest])?;
        tx.execute(
            "INSERT INTO members(id, room, name, kind, token_hash) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                member.id.to_string(),
                room.id.to_string(),
                member.name,
                kind,
                hash(token)
            ],
        )?;
        record_revision(&tx)?;
        tx.commit()?;
        Ok(Joined {
            room,
            member,
            token,
        })
    }

    pub fn revoke(&self, room: Uuid, member: Uuid) -> Result<(), Error> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE members SET revoked = 1 WHERE room = ?1 AND id = ?2",
            params![room.to_string(), member.to_string()],
        )?;
        if updated == 0 {
            return Err(Error::Missing);
        }
        record_revision(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn send(&self, room: Uuid, token: Uuid, request: Send) -> Result<Message, Error> {
        validate_text(&request.text)?;
        if request.task && (request.mention.is_none() || request.reply_to.is_some()) {
            return Err(Error::Input("a task must name one agent assignee"));
        }
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sender = authorize(&tx, room, token)?;
        let room_id = room.to_string();
        let sender_id = sender.id.to_string();
        let message_id = request.message_id.to_string();
        let existing = tx
            .query_row(
                &format!("{MESSAGE_SELECT} WHERE m.room = ?1 AND m.sender = ?2 AND m.id = ?3"),
                params![room_id, sender_id, message_id],
                message_row,
            )
            .optional()?;
        if let Some(existing) = existing {
            return if existing.text == request.text
                && existing.mention == request.mention
                && existing.reply_to == request.reply_to
                && existing
                    .task
                    .as_ref()
                    .is_some_and(|event| event.state == TaskState::Queued)
                    == request.task
            {
                Ok(existing)
            } else {
                Err(Error::Conflict)
            };
        }

        match (request.mention, request.reply_to) {
            (None, None) => {}
            (Some(mention), None) if sender.kind == MemberKind::Human => {
                let valid: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM members WHERE id = ?1 AND room = ?2 AND kind = 1 AND revoked = 0)",
                    params![mention.to_string(), room_id],
                    |row| row.get(0),
                )?;
                if !valid {
                    return Err(Error::Input(
                        "mention must target an active agent in this room",
                    ));
                }
            }
            (None, Some(reply_to)) if sender.kind == MemberKind::Agent => {
                let addressed: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM message_links l
                     WHERE l.room = ?1 AND l.seq = ?2 AND l.mention = ?3
                     AND NOT EXISTS (SELECT 1 FROM room_tasks t WHERE t.room = l.room AND t.seq = l.seq))",
                    params![room_id, reply_to, sender_id],
                    |row| row.get(0),
                )?;
                if !addressed {
                    return Err(Error::Input(
                        "reply must target an ordinary mention addressed to this agent",
                    ));
                }
                if let Some(previous) = tx.query_row(
                    &format!("{MESSAGE_SELECT} WHERE m.room = ?1 AND m.sender = ?2 AND l.reply_to = ?3"),
                    params![room_id, sender_id, reply_to],
                    message_row,
                ).optional()? {
                    return Ok(previous);
                }
            }
            _ => {
                return Err(Error::Input(
                    "a human can mention an agent; only that agent can reply",
                ))
            }
        }
        let seq = next_seq(&tx, &room_id)?;
        let message = Message {
            seq,
            sent_at: now(),
            message_id: request.message_id,
            text: request.text,
            sender,
            mention: request.mention,
            reply_to: request.reply_to,
            task: request.task.then_some(TaskEvent {
                task_seq: seq,
                state: TaskState::Queued,
            }),
        };
        append_message(&tx, &room_id, &message)?;
        if let (Some(assignee), Some(_)) = (message.mention, &message.task) {
            tasks::enqueue(&tx, &room_id, seq, assignee)?;
        }
        record_revision(&tx)?;
        tx.commit()?;
        Ok(message)
    }

    pub fn read(&self, room: Uuid, token: Uuid, request: Read) -> Result<Page, Error> {
        self.read_anchored(room, token, request, None)
    }

    pub fn read_anchored(
        &self,
        room: Uuid,
        token: Uuid,
        request: Read,
        anchor: Option<Uuid>,
    ) -> Result<Page, Error> {
        let limit = request.limit.unwrap_or(MAX_PAGE);
        if request.after < 0 || !(1..=MAX_PAGE).contains(&limit) {
            return Err(Error::Input(
                "after must be nonnegative and limit must be between 1 and 50",
            ));
        }
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        authorize(&tx, room, token)?;
        let room = room.to_string();
        if let Some(anchor) = anchor {
            let saved: Option<Uuid> = tx
                .query_row(
                    "SELECT id FROM messages WHERE room=?1 AND seq=?2",
                    params![room, request.after],
                    |row| uuid_column(row, 0),
                )
                .optional()?;
            if saved != Some(anchor) {
                return Err(Error::CursorConflict);
            }
        }
        let newest = tx
            .query_row(
                "SELECT seq, id FROM messages WHERE room=?1 ORDER BY seq DESC LIMIT 1",
                [&room],
                |row| Ok((row.get::<_, i64>(0)?, uuid_column(row, 1)?)),
            )
            .optional()?;
        let mut statement = tx.prepare(&format!(
            "{MESSAGE_SELECT} WHERE m.room = ?1 AND m.seq > ?2 ORDER BY m.seq LIMIT ?3"
        ))?;
        let rows = statement.query_map(params![room, request.after, limit + 1], message_row)?;
        let mut messages = rows.collect::<Result<Vec<_>, _>>()?;
        let has_more = messages.len() > limit as usize;
        if has_more {
            messages.pop();
        }
        let next_after = messages.last().map_or(request.after, |message| message.seq);
        Ok(Page {
            messages,
            next_after,
            has_more,
            latest: Some(newest.map_or(0, |head| head.0)),
            latest_message_id: newest.map(|head| head.1),
        })
    }

    pub fn agents(
        &self,
        room: Uuid,
        token: Uuid,
        label: Option<&str>,
    ) -> Result<Vec<Member>, Error> {
        let label = label.map(name).transpose()?;
        let limit = if label.is_some() { 2 } else { 50 };
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        authorize(&tx, room, token)?;
        let mut statement = tx.prepare(
            "SELECT id, name, kind FROM members WHERE room = ?1 AND revoked = 0 AND kind = 1
             AND (?2 IS NULL OR name = ?2) ORDER BY name, id LIMIT ?3",
        )?;
        let rows = statement.query_map(params![room.to_string(), label, limit], |row| {
            member_columns(row, 0)
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

fn latest(conn: &Connection, room: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(seq), 0) FROM messages WHERE room = ?1",
        [room],
        |row| row.get(0),
    )
}

fn next_seq(conn: &Connection, room: &str) -> Result<i64, Error> {
    latest(conn, room)?
        .checked_add(1)
        .ok_or(Error::Input("room sequence exhausted"))
}

fn validate_text(text: &str) -> Result<(), Error> {
    if text.trim().is_empty()
        || text.len() > MAX_TEXT
        || text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
    {
        Err(Error::Input(
            "message must contain 1 to 4096 UTF-8 bytes of text",
        ))
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct ReplicationStamp {
    pub revision: i64,
    pub commit: Uuid,
}

pub(super) fn replication_stamp(conn: &Connection) -> Result<Option<ReplicationStamp>, Error> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key='replication_stamp'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    value
        .map(|value| {
            let invalid = Error::Input("invalid room database replication stamp");
            let (number, commit) = value.split_once(':').ok_or(invalid)?;
            let revision = number
                .parse()
                .ok()
                .filter(|number: &i64| *number >= 0)
                .ok_or(Error::Input("invalid room database replication revision"))?;
            let commit = Uuid::parse_str(commit)
                .map_err(|_| Error::Input("invalid room database replication commit"))?;
            Ok(ReplicationStamp { revision, commit })
        })
        .transpose()
}

fn record_revision(conn: &Connection) -> Result<(), Error> {
    let revision = replication_stamp(conn)?
        .and_then(|stamp| stamp.revision.checked_add(1))
        .ok_or(Error::Input(
            "missing or exhausted room database replication revision",
        ))?;
    conn.execute(
        "UPDATE metadata SET value=?1 WHERE key='replication_stamp'",
        [format!("{revision}:{}", Uuid::new_v4())],
    )?;
    Ok(())
}

fn append_message(conn: &Connection, room: &str, message: &Message) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO messages(room, seq, id, sender, text, sent_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![room, message.seq, message.message_id.to_string(), message.sender.id.to_string(), message.text, message.sent_at],
    )?;
    if message.mention.is_some() || message.reply_to.is_some() {
        conn.execute(
            "INSERT INTO message_links(room, seq, mention, reply_to) VALUES (?1, ?2, ?3, ?4)",
            params![
                room,
                message.seq,
                message.mention.map(|id| id.to_string()),
                message.reply_to
            ],
        )?;
    }
    Ok(())
}
