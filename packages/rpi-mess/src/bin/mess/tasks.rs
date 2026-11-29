use super::{
    append_message, authorize, member_columns, message_row, next_seq, now, record_revision,
    validate_text, Error, Store, MESSAGE_SELECT,
};
use rpi_mess::wire::{
    ClaimTask, FinishTask, ListTasks, Member, MemberKind, Message, Page, Read, TaskEvent, TaskPage,
    TaskResult, TaskState, TaskSummary, MAX_PAGE,
};
use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use uuid::Uuid;

const LEASE_SECONDS: i64 = 180;

pub(super) fn state_column(row: &Row<'_>, index: usize) -> rusqlite::Result<TaskState> {
    match row.get_ref(index)?.as_str()? {
        "queued" => Ok(TaskState::Queued),
        "running" => Ok(TaskState::Running),
        "completed" => Ok(TaskState::Completed),
        "failed" => Ok(TaskState::Failed),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

pub(super) fn enqueue(
    conn: &Connection,
    room: &str,
    seq: i64,
    agent: Uuid,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO room_tasks(room, seq, assignee, state, last_event_seq)
         VALUES (?1, ?2, ?3, 'queued', ?2)",
        params![room, seq, agent.to_string()],
    )?;
    record_event(conn, room, seq, seq, TaskState::Queued)
}

fn record_event(
    conn: &Connection,
    room: &str,
    seq: i64,
    task: i64,
    state: TaskState,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO task_events(room, seq, task_seq, state) VALUES (?1, ?2, ?3, ?4)",
        params![room, seq, task, state.label()],
    )?;
    Ok(())
}

fn event(
    conn: &Connection,
    room: &str,
    task: i64,
    status: TaskState,
    agent: Member,
    text: String,
) -> Result<Message, Error> {
    let message = Message {
        seq: next_seq(conn, room)?,
        message_id: Uuid::new_v4(),
        sender: agent,
        text,
        sent_at: now(),
        mention: None,
        reply_to: matches!(status, TaskState::Completed | TaskState::Failed).then_some(task),
        task: Some(TaskEvent {
            task_seq: task,
            state: status,
        }),
    };
    append_message(conn, room, &message)?;
    record_event(conn, room, message.seq, task, status)?;
    Ok(message)
}

fn message(conn: &Connection, room: &str, seq: i64) -> Result<Message, Error> {
    Ok(conn.query_row(
        &format!("{MESSAGE_SELECT} WHERE m.room = ?1 AND m.seq = ?2"),
        params![room, seq],
        message_row,
    )?)
}

fn authorize_agent(conn: &Connection, room: Uuid, token: Uuid) -> Result<Member, Error> {
    let member = authorize(conn, room, token)?;
    if member.kind == MemberKind::Agent {
        Ok(member)
    } else {
        Err(Error::Denied)
    }
}

impl Store {
    pub fn list_tasks(&self, room: Uuid, token: Uuid, query: ListTasks) -> Result<TaskPage, Error> {
        let limit = query.limit.unwrap_or(20);
        if query.before.is_some_and(|seq| seq <= 0) || !(1..=MAX_PAGE).contains(&limit) {
            return Err(Error::Input(
                "before must be positive and limit must be between 1 and 50",
            ));
        }
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        authorize(&tx, room, token)?;
        let mut statement = tx.prepare(
            "SELECT t.seq, t.state, t.last_event_seq, substr(m.text, 1, 160), a.id, a.name, a.kind
             FROM room_tasks t JOIN messages m ON m.room=t.room AND m.seq=t.seq
             JOIN members a ON a.id=t.assignee
             WHERE t.room=?1 AND (?2 IS NULL OR t.seq < ?2)
             ORDER BY t.seq DESC LIMIT ?3",
        )?;
        let rows =
            statement.query_map(params![room.to_string(), query.before, limit + 1], |row| {
                Ok(TaskSummary {
                    seq: row.get(0)?,
                    state: state_column(row, 1)?,
                    last_event_seq: row.get(2)?,
                    preview: row.get(3)?,
                    assignee: member_columns(row, 4)?,
                })
            })?;
        let mut tasks = rows.collect::<Result<Vec<_>, _>>()?;
        let next_before = if tasks.len() > limit as usize {
            tasks.pop();
            tasks.last().map(|task| task.seq)
        } else {
            None
        };
        Ok(TaskPage { tasks, next_before })
    }

    pub fn task_thread(
        &self,
        room: Uuid,
        token: Uuid,
        seq: i64,
        query: Read,
    ) -> Result<Page, Error> {
        let limit = query.limit.unwrap_or(20);
        if seq <= 0 || query.after < 0 || !(1..=MAX_PAGE).contains(&limit) {
            return Err(Error::Input("invalid task sequence, cursor, or page size"));
        }
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        authorize(&tx, room, token)?;
        let room = room.to_string();
        let latest = tx
            .query_row(
                "SELECT last_event_seq FROM room_tasks WHERE room=?1 AND seq=?2",
                params![room, seq],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        let mut statement = tx.prepare(&format!(
            "{MESSAGE_SELECT} WHERE m.room=?1 AND e.room=?1 AND e.task_seq=?2 AND e.seq>?3
             ORDER BY e.seq LIMIT ?4"
        ))?;
        let entries =
            statement.query_map(params![room, seq, query.after, limit + 1], message_row)?;
        let mut messages = entries.collect::<Result<Vec<_>, _>>()?;
        let has_more = messages.len() > limit as usize;
        if has_more {
            messages.pop();
        }
        let next_after = messages.last().map_or(query.after, |message| message.seq);
        Ok(Page {
            messages,
            next_after,
            has_more,
            latest: Some(latest),
            latest_message_id: None,
        })
    }

    pub fn claim_task(
        &self,
        room: Uuid,
        token: Uuid,
        request: ClaimTask,
    ) -> Result<Option<Message>, Error> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let agent = authorize_agent(&tx, room, token)?;
        let room = room.to_string();
        let agent_id = agent.id.to_string();
        let attempt = request.attempt_id.to_string();
        let current = now();
        let existing = tx.query_row(
            "SELECT seq, assignee, state, lease_until FROM room_tasks WHERE room=?1 AND attempt=?2",
            params![room, attempt],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, state_column(row, 2)?,
                      row.get::<_, Option<i64>>(3)?)),
        ).optional()?;
        if let Some((seq, assignee, state, lease)) = existing {
            return if assignee == agent_id
                && state == TaskState::Running
                && lease.is_some_and(|until| until > current)
            {
                Ok(Some(message(&tx, &room, seq)?))
            } else {
                Ok(None)
            };
        }

        let active: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM room_tasks WHERE room=?1 AND assignee=?2
              AND state='running' AND lease_until > ?3)",
            params![room, agent_id, current],
            |row| row.get(0),
        )?;
        if active {
            return Ok(None);
        }
        let task = tx.query_row(
            "SELECT seq FROM room_tasks
             WHERE room=?1 AND assignee=?2 AND (state='queued' OR (state='running' AND lease_until <= ?3))
             ORDER BY seq LIMIT 1",
            params![room, agent_id, current],
            |row| row.get::<_, i64>(0),
        ).optional()?;
        let Some(task) = task else {
            return Ok(None);
        };
        let root = message(&tx, &room, task)?;
        let started = event(
            &tx,
            &room,
            task,
            TaskState::Running,
            agent,
            format!("Started task #{task}."),
        )?;
        tx.execute(
            "UPDATE room_tasks SET state='running', last_event_seq=?3, attempt=?4, lease_until=?5
             WHERE room=?1 AND seq=?2",
            params![room, task, started.seq, attempt, current + LEASE_SECONDS],
        )?;
        record_revision(&tx)?;
        tx.commit()?;
        Ok(Some(root))
    }

    pub fn finish_task(
        &self,
        room: Uuid,
        token: Uuid,
        task: i64,
        request: FinishTask,
    ) -> Result<Option<Message>, Error> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let agent = authorize_agent(&tx, room, token)?;
        let room = room.to_string();
        let current = tx.query_row(
            "SELECT state, last_event_seq, attempt FROM room_tasks WHERE room=?1 AND seq=?2 AND assignee=?3",
            params![room, task, agent.id.to_string()],
            |row| Ok((state_column(row, 0)?, row.get::<_, i64>(1)?, row.get::<_, Option<String>>(2)?)),
        ).optional()?.ok_or(Error::Missing)?;
        if current.2.as_deref() != Some(request.attempt_id.to_string().as_str()) {
            return Ok(None);
        }
        match current.0 {
            TaskState::Completed | TaskState::Failed => {
                return Ok(Some(message(&tx, &room, current.1)?))
            }
            TaskState::Queued => return Ok(None),
            TaskState::Running => {}
        }
        let (status, text) = match request.result {
            TaskResult::Completed { text } => {
                validate_text(&text)?;
                (TaskState::Completed, text)
            }
            TaskResult::Failed => (
                TaskState::Failed,
                format!("Agent could not complete task #{task}."),
            ),
        };
        let finished = event(&tx, &room, task, status, agent, text)?;
        tx.execute(
            "UPDATE room_tasks SET state=?3, last_event_seq=?4, lease_until=NULL WHERE room=?1 AND seq=?2",
            params![room, task, status.label(), finished.seq],
        )?;
        record_revision(&tx)?;
        tx.commit()?;
        Ok(Some(finished))
    }
}
