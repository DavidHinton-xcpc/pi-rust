//! Session naming at the anchors, independent of any wire protocol.
//!
//! Three moments can change what a conversation is about:
//!
//! 1. the first user prompt of a session — named from that prompt;
//! 2. a manual `/compact` or an automatic threshold compaction — named from the
//!    user request plus the summary the compaction produced;
//! 3. the first user prompt after a fork or clone — named from that prompt plus
//!    the inherited context, which is the inherited compaction summary when the
//!    source had already been compacted and otherwise the inherited requests.
//!
//! Every anchor keeps the placeholder the bridge already wrote visible until a
//! generated name replaces it, so naming can fail without changing the flow. The
//! generation runs in the background with up to two active workers and one
//! queued or active job per session and native host epoch.
use super::*;
use crate::naming::{
    self, Anchor, CompactionProbe, CompactionSummary, TitleGenerator, TitleRequest,
    TITLE_SOURCE_PROMPT,
};
use std::sync::{atomic::Ordering, Mutex as StdMutex, Weak};

const MAX_TITLE_JOBS: usize = 16;

pub(super) type TitleJobKey = (String, uuid::Uuid);

struct TitleFlight {
    jobs: Arc<StdMutex<std::collections::HashSet<TitleJobKey>>>,
    key: TitleJobKey,
}

#[derive(Default)]
pub(super) struct CompactionWatch {
    probe: Option<CompactionProbe>,
    last_used: Option<Arc<StdMutex<Option<String>>>>,
}

impl CompactionWatch {
    fn anchor(&mut self, summary: CompactionSummary) -> CompactionAnchor {
        let last_used = self.last_used.get_or_insert_with(Default::default);
        CompactionAnchor {
            summary,
            last_used: Arc::clone(last_used),
        }
    }
}

struct CompactionAnchor {
    summary: CompactionSummary,
    last_used: Arc<StdMutex<Option<String>>>,
}

impl CompactionAnchor {
    fn was_used(&self) -> bool {
        self.last_used
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_deref()
            == Some(self.summary.entry_id.as_str())
    }

    fn mark_used(&self) {
        *self
            .last_used
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(self.summary.entry_id.clone());
    }
}

impl Drop for TitleFlight {
    fn drop(&mut self) {
        self.jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.key);
    }
}

impl Service {
    /// Persist a placeholder title for a naming anchor and report whether the
    /// anchor applies. Called after the native host acknowledges acceptance.
    pub(crate) async fn note_prompt_anchor(
        &self,
        id: &str,
        session: &Arc<HostSession>,
        prompt: &str,
    ) -> Result<Option<Anchor>, String> {
        let title = naming::fallback_title(prompt);
        let mut registry = self.registry.write().await;
        let Some(entry) = registry.get(id).cloned() else {
            return Ok(None);
        };
        // An untitled session is naming its first prompt. A fork/clone still
        // carries the provisional `Fork of …` name its first prompt replaces;
        // both let the fork anchor use the inherited context. Only the very
        // first anchor per session applies.
        let provisional_fork = matches!(entry.relation.as_deref(), Some("fork" | "clone"))
            && entry.title_source.as_deref() == Some(naming::TITLE_SOURCE_PLACEHOLDER);
        if entry.title.is_some() && !provisional_fork {
            return Ok(None);
        }
        let mut next = entry;
        next.title = Some(title.clone());
        next.title_source = Some(TITLE_SOURCE_PROMPT.into());
        next.updated_at = session.snapshot().await.updated_at;
        registry.upsert(next)?;
        drop(registry);
        session.set_title_if_empty(&title).await;
        Ok(Some(Anchor::FirstPrompt))
    }

    /// Detect a compaction that this live host just committed and schedule the
    /// compaction anchor. `attached_ms` is when the host watcher started: an
    /// older entry belongs to the restored transcript, not to a new anchor.
    pub(super) async fn note_compaction_anchor(
        &self,
        id: &str,
        attached_ms: i64,
        origin: &Weak<HostSession>,
        watch: &mut CompactionWatch,
    ) {
        if !self
            .naming_enabled
            .load(std::sync::atomic::Ordering::Acquire)
            || self.title_generator.lock().unwrap().is_none()
            || self.closing.load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let project_id = {
            let registry = self.registry.read().await;
            let Some(entry) = registry
                .get(id)
                .filter(|entry| naming::replaceable(entry.title_source.as_deref()))
            else {
                return;
            };
            entry
                .project_id
                .as_deref()
                .unwrap_or(&self.default_project_id)
                .to_owned()
        };
        let Ok(project) = project_by_id(self, &project_id).await else {
            return;
        };
        let Some(summary) = self
            .compaction_summary(&project, id, &mut watch.probe)
            .await
        else {
            return;
        };
        if summary.timestamp < attached_ms {
            return;
        }
        let candidate = watch.anchor(summary);
        if candidate.was_used() {
            return;
        }
        if let Some(host) = origin.upgrade() {
            self.spawn_title_name_with(id, &host, Anchor::Compaction, "", Some(candidate))
                .await;
        }
    }

    /// Schedule a generated name. Dropped silently when naming is off, the
    /// service is closing, the queue is full, or this host is already being
    /// named for the session.
    async fn spawn_title_name_with(
        &self,
        id: &str,
        host: &HostSession,
        anchor: Anchor,
        prompt: &str,
        compaction: Option<CompactionAnchor>,
    ) {
        let Some(generator) = self.title_generator.lock().unwrap().clone() else {
            return;
        };
        let Some(owner) = self.owner.get() else {
            return;
        };
        if !self.naming_enabled.load(Ordering::Acquire) {
            return;
        }
        let mut host_closed = host.closed_receiver();
        if self.closing.load(Ordering::Acquire) || *host_closed.borrow() {
            return;
        }
        let mut tasks = self.title_tasks.lock().await;
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        while tasks.try_join_next().is_some() {}
        if tasks.len() >= MAX_TITLE_JOBS {
            return;
        }
        let key = (id.to_owned(), host.event_epoch());
        {
            let mut in_flight = self
                .title_in_flight
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if !in_flight.insert(key.clone()) {
                return;
            }
        }
        let owner = owner.clone();
        let flight = TitleFlight {
            jobs: self.title_in_flight.clone(),
            key,
        };
        let prompt = naming::clamp(prompt, naming::PROMPT_CHARS);
        let workers = self.title_workers.clone();
        let mut service_stop = self.title_stop.subscribe();
        tasks.spawn(async move {
            let (id, epoch) = &flight.key;
            let stopping = async {
                tokio::select! {
                    _ = naming::wait_for_title_stop(&mut service_stop) => {},
                    _ = naming::wait_for_title_stop(&mut host_closed) => {},
                }
            };
            tokio::pin!(stopping);
            let _permit = tokio::select! {
                biased;
                _ = &mut stopping => return,
                permit = workers.acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => return,
                },
            };
            // Keep only a weak service reference during the model call.
            let request = {
                let Some(state) = owner.upgrade() else { return };
                let Some(host) = state
                    .live_session(id)
                    .await
                    .filter(|host| host.event_epoch() == *epoch)
                else {
                    return;
                };
                state
                    .prepare_title(id, &host, anchor, &prompt, compaction)
                    .await
            };
            let Some(request) = request else { return };
            let (cancel, signal) = tokio::sync::watch::channel(false);
            let mut suggestion = generator.suggest_until(request, signal);
            let title = tokio::select! {
                biased;
                _ = &mut stopping => {
                    cancel.send_replace(true);
                    // Keep the worker slot until the generator has cleaned up.
                    let _ = suggestion.await;
                    return;
                }
                title = &mut suggestion => title,
            };
            let Some(title) = title else {
                return;
            };
            if let Some(state) = owner.upgrade() {
                state.store_generated_title(id, *epoch, title).await;
            }
        });
    }

    /// Schedule a name from a user-prompt anchor.
    pub(super) async fn spawn_title_name(
        &self,
        id: &str,
        host: &HostSession,
        anchor: Anchor,
        prompt: &str,
    ) {
        self.spawn_title_name_with(id, host, anchor, prompt, None)
            .await;
    }

    pub(super) async fn drain_title_tasks(&self) {
        let mut tasks = self.title_tasks.lock().await;
        while tasks.join_next().await.is_some() {}
    }

    async fn prepare_title(
        &self,
        id: &str,
        session: &HostSession,
        anchor: Anchor,
        prompt: &str,
        compaction: Option<CompactionAnchor>,
    ) -> Option<TitleRequest> {
        let is_fork = {
            let registry = self.registry.read().await;
            let entry = registry.get(id)?;
            // A user rename that landed first is final.
            if !naming::replaceable(entry.title_source.as_deref()) {
                return None;
            }
            entry
                .relation
                .as_deref()
                .is_some_and(|relation| matches!(relation, "fork" | "clone"))
        };
        let project = session_project(self, id).await.ok()?;
        let (provider, model, prompt, context) = match anchor {
            Anchor::Compaction => {
                let candidate = compaction?;
                if candidate.was_used() {
                    return None;
                }
                let summary = &candidate.summary;
                // Native verifies that the pinned compaction remains on the
                // selected branch and reads the user prompt as of that entry.
                let (leaf, prompts) =
                    naming::recent_user_context(session, "", 1, Some(&summary.entry_id)).await?;
                if leaf.as_deref() != Some(summary.entry_id.as_str()) {
                    return None;
                }
                let prompt = prompts.into_iter().next()?;
                candidate.mark_used();
                (
                    None,
                    None,
                    prompt,
                    Some(naming::compaction_context(&summary.summary)),
                )
            }
            Anchor::FirstPrompt => {
                if prompt.trim().is_empty() {
                    return None;
                }
                let native_state = naming::session_naming_state(session).await;
                let leaf = native_state
                    .as_ref()
                    .and_then(|state| state["leafId"].as_str())
                    .filter(|leaf| !leaf.is_empty());
                let (provider, model) = {
                    // The settings panel's naming model wins over the session's own
                    // binding; without an override the naming child follows the
                    // session model, as before.
                    let override_model = self.naming_model_override.read().await.clone();
                    if let Some((provider, model)) = override_model {
                        (Some(provider), Some(model))
                    } else {
                        native_state
                            .as_ref()
                            .map(naming::binding_from_state)
                            .unwrap_or_default()
                    }
                };
                let context = if is_fork {
                    naming::fork_naming_context(
                        project.root.clone(),
                        self.config.session_dir.clone(),
                        id.to_owned(),
                        session,
                        leaf,
                    )
                    .await
                } else {
                    None
                };
                (provider, model, prompt.to_owned(), context)
            }
        };
        Some(TitleRequest {
            project: project.root.clone(),
            executable: self.config.rpi_bin.clone(),
            provider,
            model,
            prompt,
            context,
        })
    }

    async fn store_generated_title(&self, id: &str, epoch: uuid::Uuid, title: String) {
        let title = title.trim();
        if title.is_empty() {
            return;
        }
        // Pin the session map through the registry commit so a replacement
        // cannot appear between checking ownership and writing the title.
        let sessions = self.sessions.read().await;
        let Some(host) = sessions.get(id).filter(|host| host.event_epoch() == epoch) else {
            return;
        };
        let mut registry = self.registry.write().await;
        if self.closing.load(Ordering::Acquire) || *host.closed_receiver().borrow() {
            return;
        }
        if let Err(error) =
            registry.auto_title(id, title.chars().take(naming::TITLE_CHARS).collect())
        {
            eprintln!("rpi-extcore: cannot store the generated name for {id}: {error}");
        }
    }

    /// A live watcher can reuse a validated location. Resolve native settings
    /// and search again if the cached transcript can no longer be followed.
    async fn compaction_summary(
        &self,
        project: &Project,
        id: &str,
        probe: &mut Option<CompactionProbe>,
    ) -> Option<CompactionSummary> {
        let project = project.root.clone();
        let configured = self.config.session_dir.clone();
        let id = id.to_owned();
        let cached = probe.take();
        let (next, summary) = tokio::task::spawn_blocking(move || {
            if let Some(cached) = cached {
                if let Ok(summary) = cached.latest_at_cached_path() {
                    return Some((cached, summary));
                }
            }
            let mut next = CompactionProbe::new(&project, configured, &id).ok()?;
            let summary = next.latest();
            Some((next, summary))
        })
        .await
        .ok()
        .flatten()?;
        *probe = Some(next);
        summary
    }
}

/// The generator the service uses, or `None` when naming is off.
pub(crate) fn generator_for(config: &BackendConfig) -> Option<Arc<dyn TitleGenerator>> {
    match (config.auto_names, config.title_generator.clone()) {
        (true, Some(generator)) => Some(generator),
        (true, None) => Some(Arc::new(naming::NativeTitleGenerator::default())),
        (false, _) => None,
    }
}

#[cfg(test)]
mod tests {
    include!("title_tests.rs");
}
