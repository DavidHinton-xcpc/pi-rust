use super::*;
use serde::Serialize;
use std::path::Path;

const PREVIEW_TIMEOUT: Duration = Duration::from_secs(3);
const PREVIEW_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct PreviewSupport {
    #[cfg(unix)]
    confirmed: std::sync::Mutex<Option<PreviewExecutable>>,
}

#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct PreviewExecutable {
    path: PathBuf,
    project: PathBuf,
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(unix)]
impl PreviewExecutable {
    fn read(bin: &Path, project: &Path) -> Option<Self> {
        use std::{
            io::Read,
            os::unix::fs::{MetadataExt, OpenOptionsExt},
        };

        // PATH lookup and scripts can choose a different downstream binary
        // without changing the file whose command was originally probed.
        if !bin.is_absolute() {
            return None;
        }
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(bin)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        let mut magic = [0; 4];
        file.read_exact(&mut magic).ok()?;
        if !matches!(
            &magic,
            b"\x7fELF"
                | b"\xcf\xfa\xed\xfe"
                | b"\xfe\xed\xfa\xcf"
                | b"\xca\xfe\xba\xbe"
                | b"\xca\xfe\xba\xbf"
        ) {
            return None;
        }
        Some(Self {
            path: bin.to_owned(),
            project: project.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

impl PreviewSupport {
    fn supports(
        &self,
        bin: &Path,
        project: &Path,
        probe: impl FnOnce(&Path, &Path) -> bool,
    ) -> bool {
        #[cfg(unix)]
        let executable = PreviewExecutable::read(bin, project);
        #[cfg(unix)]
        if executable.as_ref().is_some_and(|key| {
            self.confirmed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                == Some(key)
        }) {
            return true;
        }

        if !probe(bin, project) {
            return false;
        }

        #[cfg(unix)]
        if let Some(key) =
            executable.filter(|key| PreviewExecutable::read(bin, project).as_ref() == Some(key))
        {
            *self.confirmed.lock().unwrap_or_else(|e| e.into_inner()) = Some(key);
        }
        true
    }
}

fn probe_preview_support(bin: &Path, project: &Path) -> bool {
    // Older native releases accept unknown long flags as extension options.
    let Ok((true, help, _)) = crate::resources::local::invoke(
        bin,
        project,
        &["--help".into()],
        128 * 1024,
        PREVIEW_TIMEOUT,
    ) else {
        return false;
    };
    std::str::from_utf8(&help).is_ok_and(|help| {
        help.lines()
            .any(|line| line.split_whitespace().next() == Some("--session-preview"))
    })
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionPreview {
    session_id: String,
    messages: Vec<Value>,
    has_more: bool,
}

#[derive(PartialEq, Eq)]
struct PreviewRoute {
    project_id: String,
    project_root: PathBuf,
    created_at: u64,
    resource_revision: Option<u64>,
}

async fn preview_route(state: &Service, id: &str) -> ServiceResult<Option<PreviewRoute>> {
    if state.closing.load(std::sync::atomic::Ordering::Acquire) {
        return Ok(None);
    }
    // Follow list_sessions' lock order. These are metadata guards only: open
    // holds session_lifecycle during startup and must be free to race this read.
    let sessions = state.sessions.read().await;
    let registry = state.registry.read().await;
    retirement::check_session_admission(&registry, id)?;
    state
        .check_resource_storage(id)
        .map_err(resources::reply_error)?;
    let record = registry.resource_configuration(id);
    if record.is_some_and(crate::resources::ResourceConfiguration::blocked) {
        return Err(crate::reply::failure(
            ReplyKind::Conflict,
            "resource operation pending or blocked",
        ));
    }
    if sessions
        .get(id)
        .is_some_and(|host| host.is_shared_area() || !*host.closed_receiver().borrow())
    {
        return Ok(None);
    }
    let entry = registry
        .get(id)
        .ok_or_else(|| crate::reply::failure(ReplyKind::NotFound, "unknown session"))?;
    let project_id = entry
        .project_id
        .as_deref()
        .unwrap_or(&state.default_project_id);
    let projects = state.projects.read().await;
    let project = projects
        .entries
        .iter()
        .find(|project| project.id == project_id && !project.archived)
        .ok_or_else(|| {
            crate::reply::failure(ReplyKind::Unavailable, "session project is unavailable")
        })?;
    Ok(Some(PreviewRoute {
        project_id: project.id.clone(),
        project_root: project.root.clone(),
        created_at: entry.created_at,
        resource_revision: record.map(|record| record.revision),
    }))
}

/// Optional saved transcript for display while the client opens the live host.
/// Only the live snapshot supplies runtime status and an event sequence boundary.
pub async fn session_preview(state: &Service, id: String) -> ServiceReply {
    if uuid::Uuid::parse_str(&id).is_err() {
        return crate::reply::failure(ReplyKind::InvalidInput, "session ID must be a UUID")
            .into_reply();
    }
    let route = match preview_route(state, &id).await {
        Ok(Some(route)) => route,
        Ok(None) => return ReplyKind::Empty.into_reply(),
        Err(error) => return error.into_reply(),
    };
    let Ok(permit) = state.preview_workers.clone().try_acquire_owned() else {
        return ReplyKind::Empty.into_reply();
    };
    let bin = state.config.rpi_bin.clone();
    let configured = state.config.session_dir.clone();
    let project = route.project_root.clone();
    let native_id = id.clone();
    let support = state.preview_support.clone();
    let read = tokio::task::spawn_blocking(move || {
        // The blocking owner retains its child and permit through cleanup even
        // if the HTTP caller navigates away or disconnects.
        let _permit = permit;
        let root = crate::run_timing::session_root(&project, configured).ok()?;
        let root = std::fs::canonicalize(root).ok()?;
        if !root.is_dir() {
            return None;
        }
        let started = std::time::Instant::now();
        if !support.supports(&bin, &project, probe_preview_support) {
            return None;
        }
        let remaining = PREVIEW_TIMEOUT.checked_sub(started.elapsed())?;
        let (ok, stdout, _) = crate::resources::local::invoke(
            &bin,
            &project,
            &[
                "--session-preview".into(),
                native_id.clone().into(),
                "--session-dir".into(),
                root.into_os_string(),
            ],
            PREVIEW_OUTPUT_LIMIT,
            remaining,
        )
        .ok()?;
        if !ok {
            return None;
        }
        let preview: SessionPreview = serde_json::from_slice(&stdout).ok()?;
        (preview.session_id == native_id && preview.messages.iter().all(Value::is_object))
            .then_some(preview)
    })
    .await;
    let Ok(Some(preview)) = read else {
        return ReplyKind::Empty.into_reply();
    };
    match preview_route(state, &id).await {
        Ok(Some(current)) if current == route => json!(preview).into_reply(),
        Ok(_) => ReplyKind::Empty.into_reply(),
        Err(error) => error.into_reply(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn preview_reuses_confirmed_capability_until_the_executable_changes() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("rpi");
        std::fs::write(&bin, b"\x7fELF").unwrap();
        let support = PreviewSupport::default();
        assert!(support.supports(&bin, root.path(), |_, _| true));
        assert!(support.supports(&bin, root.path(), |_, _| panic!("repeated probe")));

        let replacement = root.path().join("replacement");
        std::fs::write(&replacement, b"\x7fELF").unwrap();
        std::fs::rename(replacement, &bin).unwrap();
        assert!(!support.supports(&bin, root.path(), |_, _| false));
    }

    #[tokio::test]
    async fn preview_checks_support_again_for_executable_scripts() {
        let root =
            std::env::temp_dir().join(format!("rpi-preview-capability-{}", uuid::Uuid::new_v4()));
        let sessions = root.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let registry = root.join("registry.json");
        std::fs::write(
            &registry,
            json!({"sessions":[{"sessionId":id}]}).to_string(),
        )
        .unwrap();
        let bin = root.join("rpi");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
printf '%s\n' "$1" >> calls
case "$1" in
    --help) cat help ;;
    --session-preview) printf '{"sessionId":"%s","messages":[],"hasMore":false}\n' "$2" ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let help = root.join("help");
        std::fs::write(&help, "--session-preview UUID").unwrap();
        let service = Service::new(BackendConfig {
            project: root.clone(),
            rpi_bin: bin,
            registry,
            session_dir: Some(sessions),
            ..BackendConfig::default()
        })
        .unwrap();
        let first = session_preview(&service, id.clone()).await;
        std::fs::write(help, "No preview flag").unwrap();
        let unsupported = session_preview(&service, id).await;
        service.shutdown().await;
        let calls = std::fs::read_to_string(root.join("calls")).unwrap();
        std::fs::remove_dir_all(root).unwrap();

        assert_eq!(first.kind, ReplyKind::Success);
        assert_eq!(unsupported.kind, ReplyKind::Empty);
        assert_eq!(calls, "--help\n--session-preview\n--help\n");
    }
}
