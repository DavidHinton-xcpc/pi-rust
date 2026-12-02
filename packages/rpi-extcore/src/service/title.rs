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
//! generation itself is bounded (one child, two at a time, one per session) and
//! never runs on the prompt path.
use super::*;
use crate::naming::{
    self, Anchor, CompactionProbe, CompactionSummary, TitleGenerator, TitleRequest,
    TITLE_SOURCE_PROMPT,
};
use std::sync::atomic::Ordering;

const MAX_TITLE_JOBS: usize = 16;

struct TitleFlight {
    sessions: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    id: String,
}

struct CompactionAnchor {
    entry_id: String,
    probe: CompactionProbe,
}

impl Drop for TitleFlight {
    fn drop(&mut self) {
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.id);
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
    pub(crate) async fn note_compaction_anchor(
        &self,
        id: &str,
        attached_ms: i64,
        probe: &mut Option<CompactionProbe>,
    ) {
        if self.title_generator.is_none() || self.closing.load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let Ok(project) = session_project(self, id).await else {
            return;
        };
        let Some(summary) = self.compaction_summary(&project, id, probe, None).await else {
            return;
        };
        if summary.timestamp < attached_ms {
            return;
        }
        if let Some(probe) = probe.clone() {
            let candidate = CompactionAnchor {
                entry_id: summary.entry_id,
                probe,
            };
            self.spawn_title_name_with(id, Anchor::Compaction, "", Some(candidate))
                .await;
        }
    }

    /// Schedule a generated name. Dropped silently when naming is off, the
    /// service is closing, the queue is full, or the same session is already
    /// being named.
    async fn spawn_title_name_with(
        &self,
        id: &str,
        anchor: Anchor,
        prompt: &str,
        compaction: Option<CompactionAnchor>,
    ) {
        let (Some(generator), Some(owner)) = (self.title_generator.clone(), self.owner.get())
        else {
            return;
        };
        if self.closing.load(Ordering::Acquire) {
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
        {
            let mut in_flight = self
                .title_in_flight
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if !in_flight.insert(id.to_owned()) {
                return;
            }
        }
        let owner = owner.clone();
        let flight = TitleFlight {
            sessions: self.title_in_flight.clone(),
            id: id.to_owned(),
        };
        if let Some(candidate) = &compaction {
            let seen = self
                .title_named_compactions
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if seen.contains(&candidate.entry_id) {
                return;
            }
        }
        let prompt = naming::clamp(prompt, naming::PROMPT_CHARS);
        let workers = self.title_workers.clone();
        let mut stop = self.title_stop.subscribe();
        tasks.spawn(async move {
            let _permit = tokio::select! {
                biased;
                _ = naming::wait_for_title_stop(&mut stop) => return,
                permit = workers.acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => return,
                },
            };
            // Keep only a weak service reference during the model call.
            let request = {
                let Some(state) = owner.upgrade() else { return };
                state
                    .prepare_title(&flight.id, anchor, &prompt, compaction)
                    .await
            };
            let Some(request) = request else { return };
            let Some(title) = generator.suggest_until(request, stop).await else {
                return;
            };
            if let Some(state) = owner.upgrade() {
                state.store_generated_title(&flight.id, title).await;
            }
        });
    }

    /// Schedule a name from a user-prompt anchor.
    pub(crate) async fn spawn_title_name(&self, id: &str, anchor: Anchor, prompt: &str) {
        self.spawn_title_name_with(id, anchor, prompt, None).await;
    }

    pub(super) async fn drain_title_tasks(&self) {
        let mut tasks = self.title_tasks.lock().await;
        while tasks.join_next().await.is_some() {}
    }

    async fn prepare_title(
        &self,
        id: &str,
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
        let session = self.live_session(id).await;
        let (provider, model, prompt, context) = match anchor {
            Anchor::Compaction => {
                let mut candidate = compaction?;
                let (leaf, prompts) =
                    naming::recent_user_context(session.as_ref()?, "", 1, None).await?;
                let leaf = leaf?;
                let prompt = prompts.into_iter().next()?;
                let summary = tokio::task::spawn_blocking(move || {
                    candidate
                        .probe
                        .latest_matching(Some(&leaf))
                        .filter(|active| active.entry_id == candidate.entry_id)
                })
                .await
                .ok()
                .flatten()?;
                let mut seen = self
                    .title_named_compactions
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if !seen.insert(summary.entry_id.clone()) {
                    return None;
                }
                if seen.len() > 1024 {
                    seen.clear();
                    seen.insert(summary.entry_id);
                }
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
                let native_state = match session.as_ref() {
                    Some(session) => naming::session_naming_state(session).await,
                    None => None,
                };
                let leaf = native_state
                    .as_ref()
                    .and_then(|state| state["leafId"].as_str())
                    .filter(|leaf| !leaf.is_empty());
                let (provider, model) = native_state
                    .as_ref()
                    .map(naming::binding_from_state)
                    .unwrap_or_default();
                let context = match session.as_ref().filter(|_| is_fork) {
                    Some(session) => {
                        let summary = match leaf {
                            Some(leaf) => {
                                self.compaction_summary(&project, id, &mut None, Some(leaf))
                                    .await
                            }
                            None => None,
                        };
                        match summary {
                            Some(summary) => Some(naming::compaction_context(&summary.summary)),
                            None => {
                                let inherited =
                                    naming::recent_user_prompts_at(session, prompt.trim(), 4, leaf)
                                        .await;
                                naming::inherited_context(&inherited)
                            }
                        }
                    }
                    None => None,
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

    async fn store_generated_title(&self, id: &str, title: String) {
        let title = title.trim();
        if title.is_empty() {
            return;
        }
        let mut registry = self.registry.write().await;
        if self.closing.load(Ordering::Acquire) {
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
        leaf: Option<&str>,
    ) -> Option<CompactionSummary> {
        let project = project.root.clone();
        let configured = self.config.session_dir.clone();
        let id = id.to_owned();
        let leaf = leaf.map(str::to_owned);
        let cached = probe.take();
        let (next, summary) = tokio::task::spawn_blocking(move || {
            if let Some(cached) = cached {
                if let Ok(summary) = cached.latest_at_cached_path(leaf.as_deref()) {
                    return Some((cached, summary));
                }
            }
            let mut next = CompactionProbe::new(&project, configured, &id).ok()?;
            let summary = next.latest_matching(leaf.as_deref());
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
