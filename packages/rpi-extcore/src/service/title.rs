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

impl Service {
    /// Persist a placeholder title for a naming anchor and report whether the
    /// anchor applies. Called while the command is still being admitted, before
    /// the prompt is sent, so the material it names from is the prompt itself.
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
        // Persist before accepting a prompt. An I/O failure must not return a
        // failed request after the provider has already begun spending tokens.
        registry.upsert(next)?;
        drop(registry);
        session.set_title_if_empty(&title).await;
        Ok(Some(Anchor::FirstPrompt))
    }

    /// Detect a compaction that this live host just committed and schedule the
    /// compaction anchor. `attached_ms` is when the host watcher started: an
    /// older entry belongs to the restored transcript, not to a new anchor.
    pub(crate) async fn note_compaction_anchor(&self, id: &str, attached_ms: i64) {
        if self.title_generator.is_none() || self.closing.load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let Ok(project) = session_project(self, id).await else {
            return;
        };
        let Some(summary) = self.compaction_summary(&project, id).await else {
            return;
        };
        if summary.timestamp < attached_ms {
            return;
        }
        {
            // The same settlement can be observed more than once (a replayed
            // event, a reopened watcher); one entry is named exactly once.
            let mut seen = self
                .title_named_compactions
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if !seen.insert(summary.entry_id.clone()) {
                return;
            }
            if seen.len() > 1024 {
                seen.clear();
                seen.insert(summary.entry_id.clone());
            }
        }
        self.spawn_title_name_with(id, Anchor::Compaction, String::new(), Some(summary));
    }

    /// Schedule a generated name. Dropped silently when naming is off, the
    /// service is closing, or the same session is already being named.
    fn spawn_title_name_with(
        &self,
        id: &str,
        anchor: Anchor,
        prompt: String,
        summary: Option<CompactionSummary>,
    ) {
        if self.title_generator.is_none() || self.closing.load(std::sync::atomic::Ordering::Acquire)
        {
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
        let owner = self.clone();
        let session_id = id.to_owned();
        tokio::spawn(async move {
            // Two children at once: enough to keep anchors responsive without
            // turning a burst of sessions into a burst of model calls.
            let permit = owner.title_workers.clone().acquire_owned().await;
            if permit.is_ok() {
                owner
                    .name_session(&session_id, anchor, &prompt, summary)
                    .await;
            }
            drop(permit);
            owner
                .title_in_flight
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&session_id);
        });
    }

    /// Schedule a name from a user-prompt anchor.
    pub(crate) fn spawn_title_name(&self, id: &str, anchor: Anchor, prompt: String) {
        self.spawn_title_name_with(id, anchor, prompt, None);
    }

    async fn name_session(
        &self,
        id: &str,
        anchor: Anchor,
        prompt: &str,
        summary: Option<CompactionSummary>,
    ) {
        let Some(generator) = self.title_generator.clone() else {
            return;
        };
        let is_fork = {
            let registry = self.registry.read().await;
            let Some(entry) = registry.get(id) else {
                return;
            };
            // A user rename that landed first is final.
            if !naming::replaceable(entry.title_source.as_deref()) {
                return;
            }
            entry
                .relation
                .as_deref()
                .is_some_and(|relation| matches!(relation, "fork" | "clone"))
        };
        let Ok(project) = session_project(self, id).await else {
            return;
        };
        let session = self.live_session(id).await;
        // A compacted fork names itself from the inherited compaction summary,
        // not from any user prompts that survived in the copied transcript.
        let compacted = summary.is_some();
        // For a compacted fork the summary is new material, so keep using the
        // model that produced it instead of a model set later in the fork.
        let (provider, model) = if compacted {
            (None, None)
        } else {
            match session.as_ref() {
                Some(session) => naming::session_binding(session).await,
                None => (None, None),
            }
        };
        let summary = match summary {
            Some(summary) => Some(summary),
            None => self.compaction_summary(&project, id).await,
        };
        let prompt_text = match anchor {
            Anchor::Compaction => {
                // A compaction has no prompt of its own: name it from the user
                // request that led to it.
                match session.as_ref() {
                    Some(session) => naming::recent_user_prompts(session, "", 1)
                        .await
                        .join(" / "),
                    None => String::new(),
                }
            }
            Anchor::FirstPrompt => prompt.to_owned(),
        };
        if prompt_text.trim().is_empty() {
            return;
        }
        let summary_context = summary
            .as_ref()
            .map(|summary| naming::compaction_context(&summary.summary));
        let context = match (anchor, summary_context) {
            // A compaction anchor always has the summary it just produced.
            (Anchor::Compaction, Some(context)) => Some(context),
            // A fork that was compacted before its first prompt names itself from
            // the compaction, not from the branch the prompt was appended to.
            (Anchor::FirstPrompt, Some(context)) => Some(context),
            (Anchor::FirstPrompt, None) => {
                // A fork/clone whose source was never compacted supplies its
                // inherited requests as context; an ordinary first prompt has
                // no earlier material at all.
                match (is_fork && !compacted, session.as_ref()) {
                    (true, Some(session)) => {
                        let inherited =
                            naming::recent_user_prompts(session, prompt.trim(), 4).await;
                        naming::inherited_context(&inherited)
                    }
                    _ => None,
                }
            }
            (Anchor::Compaction, None) => None,
        };
        let request = TitleRequest {
            project: project.root.clone(),
            executable: self.config.rpi_bin.clone(),
            provider,
            model,
            prompt: prompt_text,
            context,
        };
        let Some(title) = generator.suggest(request).await else {
            return;
        };
        let title = title.trim();
        if title.is_empty() {
            return;
        }
        let mut registry = self.registry.write().await;
        if let Err(error) =
            registry.auto_title(id, title.chars().take(naming::TITLE_CHARS).collect())
        {
            eprintln!("rpi-extcore: cannot store the generated name for {id}: {error}");
        }
    }

    /// Latest compaction entry of the session's transcript, if the transcript is
    /// locatable and was already written. Bounded tail read on a blocking thread.
    async fn compaction_summary(&self, project: &Project, id: &str) -> Option<CompactionSummary> {
        let mut probe =
            CompactionProbe::new(&project.root, self.config.session_dir.clone(), id).ok()?;
        tokio::task::spawn_blocking(move || probe.latest())
            .await
            .ok()
            .flatten()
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
