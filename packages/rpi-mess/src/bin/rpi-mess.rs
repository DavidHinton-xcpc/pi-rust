#[path = "mess/agent.rs"]
mod agent;
#[path = "mess/backup.rs"]
mod backup;
#[path = "mess/server.rs"]
mod server;
#[path = "mess/standby.rs"]
mod standby;
#[path = "mess/store.rs"]
mod store;

use clap::{Parser, Subcommand};
use rpi_mess::{
    client::{self, Client},
    wire::{ListTasks, MemberKind, Read, Send},
};
use rpi_node_discovery::MdnsDiscoveryProvider;
use serde::Serialize;
use serde_json::json;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use store::Store;
use tokio::{net::TcpListener, sync::watch, task::JoinSet};
use uuid::Uuid;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Room database for hosting commands. Defaults to rooms.sqlite3 in RPI_MESS_STATE_DIR.
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the group chat server with a loopback HTTP backend.
    Serve {
        #[arg(long, default_value = "127.0.0.1:17839")]
        listen: SocketAddr,
        /// Public HTTPS origin if serving through a reverse proxy.
        #[arg(long)]
        origin: Option<String>,
        /// Publish a metadata-only listener via LAN mDNS. Requires an HTTPS origin.
        #[arg(long)]
        lan_discovery: Option<u16>,
    },
    /// Create a room in the local host database.
    Create { name: String },
    /// List rooms in the local host database.
    Hosted,
    /// Write a consistent SQLite snapshot of the whole room host.
    Backup {
        destination: PathBuf,
        /// Require the source server and local writers to be stopped.
        #[arg(long)]
        quiescent: bool,
    },
    /// Write one standalone SQLite snapshot to stdout for transport over SSH.
    BackupStream {
        #[arg(long)]
        quiescent: bool,
    },
    /// Maintain a validated standby snapshot for a room host.
    Standby {
        #[command(subcommand)]
        action: StandbyCommand,
    },
    /// Restore a snapshot to a new room database chosen with --db.
    Restore { source: PathBuf },
    /// List active members of a room in the local host database.
    Members { room: Uuid },
    /// Issue a one-time room invitation from the local host database.
    Invite {
        room: Uuid,
        #[arg(long)]
        agent: bool,
        #[arg(long, default_value_t = 3600)]
        ttl: u32,
    },
    /// Revoke a member from the local host database.
    Revoke { room: Uuid, member: Uuid },
    /// Find rpi-mess chat origins on the LAN.
    Discover,
    /// Redeem a room invitation and save the local membership.
    Join {
        origin: String,
        invite: Uuid,
        name: String,
    },
    /// List locally joined rooms.
    Rooms,
    /// List known nodes, their joined rooms, and current discovery status.
    Nodes,
    /// List active agent memberships in a joined room.
    Agents { room: Uuid },
    /// Answer mentions and process tasks for this machine's agent membership.
    Agent {
        room: Uuid,
        #[arg(long)]
        provider: String,
        /// Exact native model ID within the provider.
        #[arg(long)]
        model: String,
        #[arg(long, default_value = "rpi")]
        rpi: PathBuf,
        /// On first run, explicitly replay messages after this sequence.
        #[arg(long)]
        after: Option<i64>,
    },
    /// Fetch one bounded page of room history.
    Read {
        room: Uuid,
        #[arg(long, default_value_t = 0)]
        after: i64,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        agent: bool,
    },
    /// List tasks in a joined room, newest first.
    Tasks {
        room: Uuid,
        #[arg(long)]
        before: Option<i64>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Show the assignment, progress, and result of one task.
    TaskShow {
        room: Uuid,
        seq: i64,
        #[arg(long, default_value_t = 0)]
        after: i64,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Send a room message. Keep the message ID to retry an uncertain send.
    Send {
        room: Uuid,
        text: String,
        #[arg(long)]
        id: Option<Uuid>,
        /// Address the message to an agent member of this room.
        #[arg(long, conflicts_with = "agent")]
        mention: Option<Uuid>,
        /// Queue an agent task with a durable status trail.
        #[arg(long, requires = "mention")]
        task: bool,
        #[arg(long)]
        agent: bool,
    },
    /// Follow room history and live updates. Resume with the last printed sequence.
    Watch {
        room: Uuid,
        #[arg(long, default_value_t = 0)]
        after: i64,
        /// Check that this message ID identifies the saved sequence after a restore.
        #[arg(long)]
        after_id: Option<Uuid>,
        #[arg(long)]
        agent: bool,
    },
}

#[derive(Subcommand)]
enum StandbyCommand {
    /// Receive a standalone snapshot through stdin and update the standby.
    Receive {
        directory: PathBuf,
        #[arg(long)]
        node: Uuid,
        #[arg(long, default_value_t = standby::DEFAULT_MAX_BYTES)]
        max_bytes: u64,
    },
    /// Periodically pull a snapshot through a trusted OpenSSH connection.
    Follow {
        ssh_target: String,
        directory: PathBuf,
        #[arg(long)]
        node: Uuid,
        #[arg(long, default_value_t = 30)]
        interval: u64,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        #[arg(long, default_value_t = standby::DEFAULT_MAX_BYTES)]
        max_bytes: u64,
        #[arg(long)]
        once: bool,
    },
    /// Validate and show the latest usable standby snapshot.
    Status { directory: PathBuf },
}

fn kind(agent: bool) -> MemberKind {
    if agent {
        MemberKind::Agent
    } else {
        MemberKind::Human
    }
}

fn print(value: impl Serialize) -> Result<(), String> {
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &value).map_err(|error| error.to_string())?;
    output
        .write_all(b"\n")
        .and_then(|()| output.flush())
        .map_err(|error| error.to_string())
}

fn private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn configured_db(dir: &Path, path: Option<&Path>) -> PathBuf {
    path.map_or_else(|| dir.join("rooms.sqlite3"), Path::to_path_buf)
}

fn database_path(dir: &Path, configured: Option<&Path>) -> Result<PathBuf, String> {
    let path = configured_db(dir, configured);
    if configured.is_none() {
        fs::create_dir_all(dir).map_err(|error| format!("create chat directory: {error}"))?;
    }
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => backup::absolute_entry(&path),
        Err(error) => Err(format!("resolve chat database: {error}")),
    }
}

fn lock_file(path: &Path, suffix: &str) -> io::Result<File> {
    let mut lock = path.as_os_str().to_owned();
    lock.push(suffix);
    private_file(Path::new(&lock))
}

fn server_lock(path: &Path) -> Result<File, String> {
    let lock =
        lock_file(path, ".serve.lock").map_err(|error| format!("open server lock: {error}"))?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .map_err(|error| format!("cannot lock room database for serving: {error}"))?;
    Ok(lock)
}

fn maintenance_lock(path: &Path, exclusive: bool) -> Result<File, String> {
    let lock = lock_file(path, ".maintenance.lock")
        .map_err(|error| format!("open database maintenance lock: {error}"))?;
    let result = if exclusive {
        fs2::FileExt::try_lock_exclusive(&lock)
    } else {
        fs2::FileExt::try_lock_shared(&lock)
    };
    result.map_err(|error| format!("room database is in use or under maintenance: {error}"))?;
    Ok(lock)
}

fn with_database<T>(
    dir: &Path,
    configured: Option<&Path>,
    operation: impl FnOnce(&Store) -> Result<T, store::Error>,
) -> Result<T, String> {
    let path = database_path(dir, configured)?;
    let _access = maintenance_lock(&path, false)?;
    let store = open_database(&path)?;
    operation(&store).map_err(|error| error.to_string())
}

fn open_database(path: &Path) -> Result<Store, String> {
    private_file(path).map_err(|error| format!("open chat database: {error}"))?;
    Store::open(path).map_err(|error| error.to_string())
}

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

async fn serve(
    path: &Path,
    listen: SocketAddr,
    origin: Option<String>,
    lan_discovery: Option<u16>,
) -> Result<(), String> {
    if !listen.ip().is_loopback() {
        return Err("the chat backend must bind to a loopback IP; use an HTTPS reverse proxy for network access".into());
    }
    let _server = server_lock(path)?;
    let _access = maintenance_lock(path, false)?;
    let store = open_database(path)?;
    let identity = store.identity().map_err(|error| error.to_string())?;
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|error| error.to_string())?;
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    let origin = client::parse_origin(&origin.unwrap_or_else(|| format!("http://{address}")))?;
    let document = Arc::new(server::document(&identity, &origin));
    document.validate().map_err(|error| error.to_string())?;
    let (shutdown, rx) = watch::channel(false);
    let mut tasks = JoinSet::new();

    let lan = if let Some(port) = lan_discovery {
        if origin.scheme() != "https" {
            return Err("LAN discovery requires a public HTTPS origin".into());
        }
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
            .await
            .map_err(|error| error.to_string())?;
        let port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let mdns = MdnsDiscoveryProvider::new().map_err(|error| error.to_string())?;
        let advertisement = mdns
            .publish_http(&identity, port)
            .map_err(|error| error.to_string())?;
        let router = server::discovery(document.clone());
        let mut stop = rx.clone();
        tasks.spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stop.wait_for(|stopped| *stopped).await;
                })
                .await
        });
        Some((advertisement, mdns, port))
    } else {
        None
    };

    let router = server::router(Arc::new(store), document, rx.clone());
    tasks.spawn(async move {
        let mut stop = rx;
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = stop.wait_for(|stopped| *stopped).await;
            })
            .await
    });
    print(
        json!({"listen": address, "origin": origin, "nodeId": identity.node_id, "lanDiscoveryPort": lan.as_ref().map(|entry| entry.2)}),
    )?;

    let result = tokio::select! {
        signal = shutdown_signal() => signal.map_err(|error| error.to_string()),
        task = tasks.join_next() => {
            match task {
                Some(Ok(Err(error))) => Err(error.to_string()),
                Some(Err(error)) => Err(error.to_string()),
                _ => Err("chat listener stopped unexpectedly".into()),
            }
        }
    };
    drop(lan);
    let _ = shutdown.send(true);
    if tokio::time::timeout(Duration::from_secs(5), async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tasks.shutdown().await;
    }
    result
}

async fn run(cli: Cli) -> Result<(), String> {
    let dir = client::state_dir()?;
    let configured = cli.db.as_deref();
    match cli.command {
        Command::Serve {
            listen,
            origin,
            lan_discovery,
        } => {
            serve(
                &database_path(&dir, cli.db.as_deref())?,
                listen,
                origin,
                lan_discovery,
            )
            .await
        }
        Command::Create { name } => print(with_database(&dir, configured, |store| {
            store.create(&name)
        })?),
        Command::Hosted => print(with_database(&dir, configured, Store::rooms)?),
        Command::Backup {
            destination,
            quiescent,
        } => print(backup::save(
            &configured_db(&dir, configured),
            &destination,
            quiescent,
        )?),
        Command::BackupStream { quiescent } => standby::backup_stream(
            &configured_db(&dir, configured),
            quiescent,
            io::stdout().lock(),
        ),
        Command::Standby { action } => match action {
            StandbyCommand::Receive {
                directory,
                node,
                max_bytes,
            } => print(standby::receive(
                &directory,
                node,
                max_bytes,
                io::stdin().lock(),
            )?),
            StandbyCommand::Follow {
                ssh_target,
                directory,
                node,
                interval,
                timeout,
                max_bytes,
                once,
            } => {
                standby::follow(
                    &directory,
                    node,
                    &ssh_target,
                    Duration::from_secs(interval),
                    Duration::from_secs(timeout),
                    max_bytes,
                    once,
                )
                .await
            }
            StandbyCommand::Status { directory } => print(standby::status(&directory)?),
        },
        Command::Restore { source } => {
            if configured.is_none() {
                fs::create_dir_all(&dir)
                    .map_err(|error| format!("create chat directory: {error}"))?;
            }
            print(backup::restore(&source, &configured_db(&dir, configured))?)
        }
        Command::Members { room } => print(with_database(&dir, configured, |store| {
            store.members(room)
        })?),
        Command::Invite { room, agent, ttl } => {
            let invite = with_database(&dir, configured, |store| {
                store.invite(room, kind(agent), ttl)
            })?;
            print(json!({"invite": invite, "room": room, "expiresInSeconds": ttl}))
        }
        Command::Revoke { room, member } => {
            with_database(&dir, configured, |store| store.revoke(room, member))?;
            print(json!({"room": room, "revoked": member}))
        }
        Command::Discover => print(Client::new()?.discover().await?),
        Command::Join {
            origin,
            invite,
            name,
        } => {
            let member = Client::new()?
                .join(client::parse_origin(&origin)?, invite, name)
                .await?;
            client::save(&dir, &member)?;
            print(json!({"room": member.room, "member": member.member}))
        }
        Command::Rooms => print(client::rooms(&dir)?),
        Command::Nodes => print(Client::new()?.nodes(&dir).await?),
        Command::Agents { room } => {
            let member = client::load(&dir, room, MemberKind::Human)?;
            print(Client::new()?.agents(&member).await?)
        }
        Command::Agent {
            room,
            provider,
            model,
            rpi,
            after,
        } => {
            let rpi = if rpi.components().count() > 1 {
                rpi.canonicalize().map_err(|error| error.to_string())?
            } else {
                rpi
            };
            let (stop, receiver) = watch::channel(false);
            let worker = agent::run(
                &dir,
                room,
                after,
                agent::Model {
                    rpi,
                    provider,
                    model,
                },
                receiver,
            );
            tokio::pin!(worker);
            tokio::select! {
                result = &mut worker => result,
                signal = shutdown_signal() => {
                    let _ = stop.send(true);
                    let result = worker.await;
                    signal.map_err(|error| error.to_string())?;
                    result
                }
            }
        }
        Command::Read {
            room,
            after,
            limit,
            agent,
        } => {
            let member = client::load(&dir, room, kind(agent))?;
            print(Client::new()?.read(&member, Read { after, limit }).await?)
        }
        Command::Tasks {
            room,
            before,
            limit,
        } => {
            let member = client::load(&dir, room, MemberKind::Human)?;
            print(
                Client::new()?
                    .tasks(&member, ListTasks { before, limit })
                    .await?,
            )
        }
        Command::TaskShow {
            room,
            seq,
            after,
            limit,
        } => {
            let member = client::load(&dir, room, MemberKind::Human)?;
            print(
                Client::new()?
                    .task_thread(&member, seq, Read { after, limit })
                    .await?,
            )
        }
        Command::Send {
            room,
            text,
            id,
            mention,
            task,
            agent,
        } => {
            let member = client::load(&dir, room, kind(agent))?;
            let mut request = Send::new(id.unwrap_or_else(Uuid::new_v4), text);
            request.mention = mention;
            request.task = task;
            print(Client::new()?.send(&member, request).await?)
        }
        Command::Watch {
            room,
            after,
            after_id,
            agent,
        } => {
            let member = client::load(&dir, room, kind(agent))?;
            let client = Client::new()?;
            tokio::select! {
                result = shutdown_signal() => result.map_err(|error| error.to_string()),
                result = client.watch(&member, after, after_id, print) => result,
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    match run(Cli::parse()).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rpi-mess: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
