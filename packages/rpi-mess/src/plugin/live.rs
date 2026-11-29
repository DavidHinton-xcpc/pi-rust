use super::runtime;
use crate::{
    client::{self, Client, Membership, WatchError},
    wire::{MemberKind, Message, Read, DIVERGED_CURSOR},
};
use rpi_plugin_sdk::{guard_or, PluginApi, RuntimeActionId};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::c_void,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::watch;
use uuid::Uuid;

const FEED: &str = "rpi-mess-feed";
const FOOTER: &str = "rpi-mess-unread";
const PREVIEWS: usize = 6;
const MAX_ROOMS: usize = 8;

static OWNERS: Mutex<Vec<Arc<Owner>>> = Mutex::new(Vec::new());

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|error| error.into_inner())
}

pub struct Owner {
    api: PluginApi,
    closing: AtomicBool,
    subscriptions: Mutex<BTreeMap<Uuid, Subscription>>,
    board: Arc<Mutex<Board>>,
}

#[derive(Default)]
struct Board {
    selected: Option<Uuid>,
    rooms: BTreeMap<Uuid, Feed>,
    dirty: bool,
}

struct Subscription {
    cancel: watch::Sender<bool>,
    worker: JoinHandle<()>,
}

impl Subscription {
    fn cancel(&self) {
        let _ = self.cancel.send(true);
    }

    fn wait_until(&self, deadline: Instant) -> Result<(), String> {
        while !self.worker.is_finished() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err("room subscription is still shutting down".into());
            };
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Connecting,
    Live,
    Reconnecting,
    Revoked,
    Diverged,
    Ended,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Live => "live",
            Self::Reconnecting => "reconnecting",
            Self::Revoked => "access revoked",
            Self::Diverged => "history diverged",
            Self::Ended => "stopped",
        }
    }
}

struct Feed {
    member: Uuid,
    name: String,
    last: i64,
    last_id: Option<Uuid>,
    read: i64,
    phase: Phase,
    recent: VecDeque<String>,
}

impl Feed {
    fn advance(&mut self, message: Message) {
        self.last = message.seq;
        self.last_id = Some(message.message_id);
        let text = preview(&message.text, 68);
        let author = message.task.as_ref().map_or_else(
            || preview(&message.sender.name, 14),
            |task| format!("task #{} {}", task.task_seq, task.state.label()),
        );
        if self.recent.len() == PREVIEWS {
            self.recent.pop_front();
        }
        self.recent
            .push_back(format!("#{} {author}: {text}", message.seq));
    }

    fn summary(&self) -> String {
        let unread = self.unread();
        format!("{} · {unread} unread · {}", self.name, self.phase.label())
    }

    fn unread(&self) -> i64 {
        self.last.saturating_sub(self.read).max(0)
    }
}

impl Board {
    fn focus(&mut self, room: Uuid) {
        self.selected = Some(room);
        self.dirty = true;
    }

    fn remove(&mut self, room: Uuid) {
        self.rooms.remove(&room);
        if self.selected == Some(room) {
            self.selected = self.rooms.keys().next().copied();
        }
        self.dirty = true;
    }

    fn update(&mut self, room: Uuid, edit: impl FnOnce(&mut Feed)) {
        if let Some(feed) = self.rooms.get_mut(&room) {
            edit(feed);
            self.dirty = true;
        }
    }
}

fn preview(text: &str, limit: usize) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_control() || ch.is_whitespace() {
                ' '
            } else {
                ch
            }
        })
        .filter(|ch| !matches!(ch, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        .take(limit)
        .collect()
}

pub fn install(api: &PluginApi) -> i32 {
    let Some(register) = api.register_plugin_lifecycle else {
        return 0;
    };
    if api.user_data.is_null() {
        return 0;
    }
    let owner = Arc::new(Owner {
        api: *api,
        closing: false.into(),
        subscriptions: Mutex::default(),
        board: Arc::default(),
    });
    let status = register(begin, finish, api.user_data);
    if status == 0 {
        lock(&OWNERS).push(owner);
    }
    status
}

pub fn owner(binding: *mut c_void) -> Option<Arc<Owner>> {
    lock(&OWNERS)
        .iter()
        .find(|owner| owner.api.user_data == binding)
        .cloned()
}

extern "C" fn begin(binding: *mut c_void) {
    guard_or((), || {
        if let Some(owner) = owner(binding) {
            owner.closing.store(true, Ordering::Release);
            if let Ok(subscriptions) = owner.subscriptions.try_lock() {
                for subscription in subscriptions.values() {
                    subscription.cancel();
                }
            }
        }
    });
}

extern "C" fn finish(binding: *mut c_void) -> i32 {
    guard_or(1, || {
        let Some(owner) = owner(binding) else {
            return 0;
        };
        {
            let mut subscriptions = lock(&owner.subscriptions);
            for subscription in subscriptions.values() {
                subscription.cancel();
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            for subscription in subscriptions.values() {
                if subscription.wait_until(deadline).is_err() {
                    // Retain the mapped image and bridge if a worker is still live.
                    return 1;
                }
            }
            for subscription in std::mem::take(&mut *subscriptions).into_values() {
                let _ = subscription.worker.join();
            }
        }
        lock(&OWNERS).retain(|entry| !Arc::ptr_eq(entry, &owner));
        0
    })
}

fn component(api: &PluginApi, args: Value) -> Result<(), String> {
    let args = args.to_string();
    let (status, response) = rpi_plugin_sdk::call_action!(api, RuntimeActionId::UiComponent, &args);
    if status == 0 {
        Ok(())
    } else {
        Err(response)
    }
}

fn setup_panel(api: &PluginApi) -> Result<(), String> {
    component(
        api,
        json!({"op":"register", "id":FOOTER, "type":"text", "slot":"footer.after","width":52, "maxHeight":1, "border":false}),
    )?;
    component(
        api,
        json!({"op":"register", "id":FEED, "type":"text", "slot":"sidebar.right",
        "width":42, "maxHeight":16, "minScreenWidth":100, "border":true}),
    )
}

fn clear_panel(api: &PluginApi) {
    for id in [FEED, FOOTER] {
        let _ = component(api, json!({"op":"remove", "id":id}));
    }
}

fn show(api: &PluginApi, board: &mut Board) -> Result<(), String> {
    if !board.dirty {
        return Ok(());
    }
    let Some(selected) = board.selected else {
        return Ok(());
    };
    let feed = &board.rooms[&selected];
    let (footer, title, text) = if board.rooms.len() == 1 {
        let title = feed.summary();
        (
            title.clone(),
            title,
            feed.recent.iter().cloned().collect::<Vec<_>>().join("\n"),
        )
    } else {
        let total = board
            .rooms
            .values()
            .fold(0_i64, |sum, feed| sum.saturating_add(feed.unread()));
        let mut lines = board
            .rooms
            .iter()
            .map(|(id, item)| {
                let current = if *id == selected { "› " } else { "  " };
                format!("{current}{}", item.summary())
            })
            .collect::<Vec<_>>();
        if !feed.recent.is_empty() {
            lines.push(String::new());
            lines.extend(feed.recent.iter().cloned());
        }
        (
            format!(
                "{total} unread / {} rooms · {}",
                board.rooms.len(),
                feed.name
            ),
            "Room activity".into(),
            lines.join("\n"),
        )
    };
    component(
        api,
        json!({"op":"update", "id":FOOTER,"text":format!("mess · {footer}")}),
    )?;
    component(
        api,
        json!({"op":"update", "id":FEED,"title":title,"text":text}),
    )?;
    board.dirty = false;
    Ok(())
}

fn end(subscriptions: &mut BTreeMap<Uuid, Subscription>, room: Uuid) -> Result<(), String> {
    if let Some(subscription) = subscriptions.get(&room) {
        subscription.cancel();
        subscription.wait_until(Instant::now() + Duration::from_secs(2))?;
        if let Some(subscription) = subscriptions.remove(&room) {
            let _ = subscription.worker.join();
        }
    }
    Ok(())
}

impl Owner {
    pub fn selected(&self) -> Option<Uuid> {
        lock(&self.board).selected
    }

    pub fn report(&self) -> String {
        let board = lock(&self.board);
        let Some(selected) = board.selected else {
            return "No watched room.".into();
        };
        let mut lines = board
            .rooms
            .iter()
            .map(|(room, feed)| {
                let current = if *room == selected { "* " } else { "  " };
                format!(
                    "{current}{} · sequence {} · {room}",
                    feed.summary(),
                    feed.last
                )
            })
            .collect::<Vec<_>>();
        let feed = &board.rooms[&selected];
        if !feed.recent.is_empty() {
            lines.push(String::new());
            lines.extend(feed.recent.iter().cloned());
        }
        lines.join("\n")
    }

    pub fn focus(&self, room: Uuid) -> Result<String, String> {
        let mut board = lock(&self.board);
        if !board.rooms.contains_key(&room) {
            return Err("watch the room before selecting it".into());
        }
        board.focus(room);
        show(&self.api, &mut board)?;
        Ok(format!("Selected room {room}."))
    }

    fn select_running(
        &self,
        subscriptions: &BTreeMap<Uuid, Subscription>,
        room: Uuid,
    ) -> Result<bool, String> {
        if self.closing.load(Ordering::Acquire) {
            return Err("the room plugin is shutting down".into());
        }
        if subscriptions.get(&room).is_some_and(|subscription| {
            !*subscription.cancel.borrow() && !subscription.worker.is_finished()
        }) {
            self.focus(room)?;
            return Ok(true);
        }
        if !subscriptions.contains_key(&room) && subscriptions.len() >= MAX_ROOMS {
            return Err(format!(
                "at most {MAX_ROOMS} rooms can be watched at once; use /mess unwatch <room-id>"
            ));
        }
        Ok(false)
    }

    pub async fn follow(&self, dir: &Path, room: Uuid) -> Result<String, String> {
        if self.select_running(&lock(&self.subscriptions), room)? {
            return Ok(format!("Already watching room {room}. It is now selected."));
        }
        let member = client::load(dir, room, MemberKind::Human)?;
        let path = cursor_path(dir, &member);
        let known = read_cursor(&path)?;
        let page = Client::new()?
            .read_anchored(
                &member,
                Read {
                    after: known.map_or(i64::MAX, |cursor| cursor.seq),
                    limit: Some(1),
                },
                known.and_then(|cursor| cursor.message_id),
            )
            .await?;
        let latest = page
            .latest
            .ok_or("this room host does not report the latest sequence")?;
        let mut subscriptions = lock(&self.subscriptions);
        if self.select_running(&subscriptions, room)? {
            return Ok(format!("Already watching room {room}. It is now selected."));
        }
        let read = update_cursor(
            &path,
            ReadCursor {
                seq: latest,
                message_id: page.latest_message_id,
            },
            true,
        )?;
        if read.seq > latest {
            return Err(DIVERGED_CURSOR.into());
        }
        end(&mut subscriptions, room)?;
        let feed = Feed {
            member: member.member.id,
            name: preview(&member.room.name, 28),
            last: latest,
            last_id: page.latest_message_id,
            read: read.seq,
            phase: Phase::Connecting,
            recent: VecDeque::new(),
        };
        let mut board = lock(&self.board);
        let previous = board.selected;
        if board.rooms.is_empty() {
            if let Err(error) = setup_panel(&self.api) {
                clear_panel(&self.api);
                return Err(format!("cannot open the room panel: {error}"));
            }
        }
        board.rooms.insert(room, feed);
        board.focus(room);
        let start_worker = show(&self.api, &mut board).and_then(|()| {
            let api = self.api;
            let (cancel, stop) = watch::channel(false);
            let worker_board = self.board.clone();
            let worker = thread::Builder::new()
                .name("rpi-mess-watch".into())
                .spawn(move || {
                    let result = runtime().and_then(|runtime| {
                        runtime.block_on(async {
                            follow(Client::new()?, member, &worker_board, api, stop).await;
                            Ok(())
                        })
                    });
                    if result.is_err() {
                        let mut board = lock(&worker_board);
                        board.update(room, |feed| feed.phase = Phase::Ended);
                        let _ = show(&api, &mut board);
                    }
                })
                .map_err(|error| error.to_string())?;
            Ok(Subscription { cancel, worker })
        });
        match start_worker {
            Ok(subscription) => {
                if self.closing.load(Ordering::Acquire) {
                    subscription.cancel();
                }
                subscriptions.insert(room, subscription);
            }
            Err(error) => {
                board.remove(room);
                if let Some(previous) =
                    previous.filter(|previous| board.rooms.contains_key(previous))
                {
                    board.focus(previous);
                }
                self.refresh_after_removal(&mut board);
                return Err(format!("cannot watch room: {error}"));
            }
        }
        Ok(format!(
            "Watching room {room}. Use /mess unread to read a page or /mess unwatch to stop."
        ))
    }

    pub fn unfollow(&self, room: Option<Uuid>) -> Result<String, String> {
        let mut subscriptions = lock(&self.subscriptions);
        let Some(room) = room.or_else(|| self.selected()) else {
            return Ok("No watched room.".into());
        };
        if !subscriptions.contains_key(&room) {
            return Err("room is not being watched".into());
        }
        end(&mut subscriptions, room)?;
        let mut board = lock(&self.board);
        board.remove(room);
        self.refresh_after_removal(&mut board);
        Ok(format!("Room subscription stopped for {room}."))
    }

    fn refresh_after_removal(&self, board: &mut Board) {
        if board.rooms.is_empty() {
            clear_panel(&self.api);
        } else {
            let _ = show(&self.api, board);
        }
    }

    pub fn read(&self, member: &Membership, after: i64) {
        let mut board = lock(&self.board);
        board.update(member.room.id, |feed| {
            if feed.member == member.member.id {
                feed.read = feed.read.max(after);
            }
        });
        let _ = show(&self.api, &mut board);
    }
}

async fn follow(
    client: Client,
    member: Membership,
    board: &Mutex<Board>,
    api: PluginApi,
    mut stop: watch::Receiver<bool>,
) {
    let room = member.room.id;
    let mut delay = Duration::from_millis(400);
    let mut repaint = tokio::time::interval(Duration::from_millis(200));
    repaint.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while !*stop.borrow() {
        let (after, anchor) = {
            let board = lock(board);
            let feed = &board.rooms[&room];
            (feed.last, feed.last_id)
        };
        let session = client.watch_once(
            &member,
            after,
            anchor,
            || lock(board).update(room, |feed| feed.phase = Phase::Live),
            |message| {
                lock(board).update(room, |feed| feed.advance(message));
                Ok(())
            },
        );
        tokio::pin!(session);
        let result = loop {
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                result = &mut session => break result,
                _ = repaint.tick() => {
                    if show(&api, &mut lock(board)).is_err() {
                        return;
                    }
                }
            }
        };
        let phase = match result {
            Err(WatchError::Revoked) => Phase::Revoked,
            Err(WatchError::Diverged) => Phase::Diverged,
            Err(WatchError::Terminal(_)) => Phase::Ended,
            _ => Phase::Reconnecting,
        };
        {
            let mut board = lock(board);
            board.update(room, |feed| {
                if matches!(phase, Phase::Revoked | Phase::Diverged) {
                    feed.recent.clear();
                }
                feed.phase = phase;
            });
            if *stop.borrow()
                || show(&api, &mut board).is_err()
                || !matches!(phase, Phase::Reconnecting)
            {
                return;
            }
            if board.rooms[&room].last > after {
                delay = Duration::from_millis(400);
            }
        }
        tokio::select! {
            _ = stop.changed() => return,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(8));
    }
}

pub async fn unread(dir: &Path, room: Uuid, owner: Option<&Owner>) -> Result<String, String> {
    let member = client::load(dir, room, MemberKind::Human)?;
    let path = cursor_path(dir, &member);
    let after = read_cursor(&path)?.unwrap_or_default();
    let page = Client::new()?
        .read_anchored(
            &member,
            Read {
                after: after.seq,
                limit: Some(20),
            },
            after.message_id,
        )
        .await?;
    if page.latest.is_some_and(|latest| latest < after.seq) {
        return Err(DIVERGED_CURSOR.into());
    }
    let Some(last) = page.messages.last() else {
        return Ok("No unread room messages.".into());
    };
    let cursor = update_cursor(
        &path,
        ReadCursor {
            seq: last.seq,
            message_id: Some(last.message_id),
        },
        false,
    )?;
    if let Some(owner) = owner {
        owner.read(&member, cursor.seq);
    }
    let mut lines = page
        .messages
        .iter()
        .map(super::display_message)
        .collect::<Vec<_>>();
    if page.has_more {
        lines.push(format!("Continue with /mess unread {room}"));
    }
    Ok(lines.join("\n"))
}

fn cursor_path(dir: &Path, member: &Membership) -> PathBuf {
    dir.join("unread")
        .join(format!("{}.{}.json", member.room.id, member.member.id))
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
struct ReadCursor {
    seq: i64,
    message_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PersistedCursor {
    Anchored(ReadCursor),
    Sequence(i64),
}

fn read_cursor(path: &Path) -> Result<Option<ReadCursor>, String> {
    match fs::read(path) {
        Ok(bytes) => {
            let value: PersistedCursor = serde_json::from_slice(&bytes)
                .map_err(|error| format!("invalid room read sequence: {error}"))?;
            let value = match value {
                PersistedCursor::Anchored(cursor) => cursor,
                PersistedCursor::Sequence(seq) => ReadCursor {
                    seq,
                    message_id: None,
                },
            };
            if value.seq < 0 {
                return Err("invalid negative room read sequence".into());
            }
            Ok(Some(value))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn update_cursor(
    path: &Path,
    cursor: ReadCursor,
    initialize_only: bool,
) -> Result<ReadCursor, String> {
    let dir = path.parent().ok_or("missing room read directory")?;
    fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path.with_extension("lock"))
        .map_err(|error| error.to_string())?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .map_err(|error| format!("room read sequence is busy: {error}"))?;
    let old = read_cursor(path)?;
    let next = match old {
        Some(old) if initialize_only || old.seq > cursor.seq => old,
        Some(old) if old.seq == cursor.seq && old.message_id.is_some() && old != cursor => {
            return Err(DIVERGED_CURSOR.into());
        }
        _ => cursor,
    };
    if old != Some(next) {
        client::write_state(path, &next)?;
    }
    Ok(next)
}
