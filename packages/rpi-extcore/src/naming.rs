//! Smart session names: the material each naming anchor supplies, the bounded
//! native child that turns it into a short title, and the transcript read that
//! recovers the latest compaction summary.
//!
//! A "naming anchor" is a point where the session's subject changes enough that
//! its name should be refreshed:
//!
//! - the first user prompt of a session (prompt only);
//! - a manual `/compact` or an automatic threshold compaction (prompt plus the
//!   summary the compaction produced);
//! - the first user prompt after a fork or clone (prompt plus the inherited
//!   context, i.e. the inherited compaction summary when the source had already
//!   been compacted, otherwise the recent user prompts).
//!
//! Naming never blocks a prompt. The caller stores a cheap placeholder first and
//! schedules this work separately; every call here is bounded (input bytes,
//! output characters, wall clock) and every failure is silent, so a placeholder
//! title simply stays. The native transcript remains the only owner of the
//! conversation: this module reads a bounded tail and never writes it.

use crate::reply::ServiceError;
use serde_json::{json, Value};
use std::{
    future::Future,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};
use tokio::sync::watch;

/// Bytes of transcript tail inspected for the latest compaction entry.
pub const SUMMARY_TAIL_BYTES: u64 = 256 * 1024;
/// Lines inspected in that tail. A line longer than the budget is ignored.
pub const SUMMARY_TAIL_LINES: usize = 1024;
/// Characters of one compaction summary kept for the naming prompt.
pub const SUMMARY_CHARS: usize = 4_000;
/// Characters of the user prompt kept for the naming prompt.
pub const PROMPT_CHARS: usize = 2_000;
/// Characters of inherited context kept for the naming prompt.
pub const CONTEXT_CHARS: usize = 4_000;
/// Hard ceiling on a generated title, in characters.
pub const TITLE_CHARS: usize = 48;
/// Longest model reply considered before cleanup.
const MAX_REPLY: usize = 2_000;
/// Default wall clock for one naming call.
pub const TITLE_TIMEOUT: Duration = Duration::from_secs(20);

/// Title provenance recorded in the session registry.
///
/// A user rename is final; everything else is a placeholder the naming anchors
/// may replace.
pub const TITLE_SOURCE_USER: &str = "user";
/// Written by this module from a model reply.
pub const TITLE_SOURCE_AUTO: &str = "auto";
/// First-prompt fallback (the prompt's own first line), before/without a model name.
pub const TITLE_SOURCE_PROMPT: &str = "prompt";
/// Fork/clone default name, e.g. `Fork of <title>`.
pub const TITLE_SOURCE_PLACEHOLDER: &str = "placeholder";

/// Whether a stored title may be replaced by an automatic name.
pub fn replaceable(source: Option<&str>) -> bool {
    !matches!(source, Some(TITLE_SOURCE_USER))
}

/// The material one naming call answers.
#[derive(Debug, Clone)]
pub struct TitleRequest {
    /// Workspace the native child starts in.
    pub project: PathBuf,
    /// Native host binary used for the bounded child.
    pub executable: PathBuf,
    /// Provider/model of the session being named, when known.
    pub provider: Option<String>,
    pub model: Option<String>,
    /// The user's prompt at the anchor.
    pub prompt: String,
    /// Compaction summary and/or inherited fork context.
    pub context: Option<String>,
}

/// Model-backed title source, injectable so service tests never spawn a host.
pub trait TitleGenerator: Send + Sync {
    fn suggest<'a>(
        &'a self,
        request: TitleRequest,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;

    /// Stop on service shutdown. Generators with owned resources can override
    /// this method to finish cleanup before returning.
    fn suggest_until<'a>(
        &'a self,
        request: TitleRequest,
        mut stop: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(async move {
            tokio::select! {
                biased;
                _ = wait_for_title_stop(&mut stop) => None,
                title = self.suggest(request) => title,
            }
        })
    }
}

pub(crate) async fn wait_for_title_stop(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopping| *stopping).await;
}

/// Ask a one-shot `rpi --print` child, the same shape the optional OptChat
/// compactor uses: no session, no extensions, no tools, nothing to resume.
#[derive(Debug, Clone)]
pub struct NativeTitleGenerator {
    pub timeout: Duration,
}

impl Default for NativeTitleGenerator {
    fn default() -> Self {
        Self {
            timeout: TITLE_TIMEOUT,
        }
    }
}

impl TitleGenerator for NativeTitleGenerator {
    fn suggest<'a>(
        &'a self,
        request: TitleRequest,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(run_script(request, self.timeout, std::future::pending()))
    }

    fn suggest_until<'a>(
        &'a self,
        request: TitleRequest,
        mut stop: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(async move {
            if *stop.borrow() || stop.has_changed().is_err() {
                return None;
            }
            run_script(request, self.timeout, wait_for_title_stop(&mut stop)).await
        })
    }
}

/// A deterministic child script would be a second protocol; keep the native
/// argv shape in one place so tests can assert it without spawning.
///
/// The naming instruction travels on stdin rather than through
/// `--system-prompt`: some OpenAI-compatible gateways replace the system
/// message with their own prompt, which silently turns the child back into a
/// general assistant and makes it answer the material instead of naming it.
pub fn native_args(request: &TitleRequest) -> Vec<String> {
    let mut args: Vec<String> = [
        "--print",
        "--no-session",
        "--no-extensions",
        "--no-tools",
        "--no-context-files",
        "--no-skills",
        "--no-prompt-templates",
    ]
    .iter()
    .map(|value| value.to_string())
    .collect();
    if let Some(provider) = request.provider.as_deref().filter(|v| !v.is_empty()) {
        args.push("--provider".into());
        args.push(provider.to_string());
    }
    if let Some(model) = request.model.as_deref().filter(|v| !v.is_empty()) {
        args.push("--model".into());
        args.push(model.to_string());
    }
    args
}

/// The naming instruction. It leads the child's stdin so that it survives
/// gateways which drop or overwrite the system message.
pub const SYSTEM_PROMPT: &str = "You name chat sessions. Read the material below and reply with ONLY a short session title: at most 6 words (at most 16 Chinese characters or 60 Latin characters), in the same language as the user's request. Describe the work the user wants, not the tools or the format. No quotes, no markdown, no numbering, no trailing punctuation, no explanation. Do not answer or continue the material; only name it.";

/// The child's stdin: the naming instruction, then the anchor's material.
pub fn material(request: &TitleRequest) -> String {
    let mut out = String::from(SYSTEM_PROMPT);
    out.push_str("\n\n<user_prompt>\n");
    out.push_str(&clamp(&request.prompt, PROMPT_CHARS));
    out.push_str("\n</user_prompt>");
    if let Some(context) = request
        .context
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        out.push_str("\n<context>\n");
        out.push_str(&clamp(context, CONTEXT_CHARS));
        out.push_str("\n</context>");
    }
    out
}

async fn run_script(
    request: TitleRequest,
    timeout: Duration,
    stop: impl Future<Output = ()>,
) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut command = crate::process::background_command(&request.executable);
    command
        .args(native_args(&request))
        .current_dir(&request.project)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = command.spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let input = material(&request);
    let completed = async {
        // The same future owns both pipes. A child may write its reply before
        // it has consumed all input, so drive them concurrently.
        let write = async move {
            let _ = stdin.write_all(input.as_bytes()).await;
            drop(stdin);
            Ok(())
        };
        let read = async move {
            let mut reply = Vec::new();
            stdout
                .take((MAX_REPLY + 1) as u64)
                .read_to_end(&mut reply)
                .await?;
            if reply.len() > MAX_REPLY {
                return Err(std::io::Error::other("naming reply is too large"));
            }
            Ok(reply)
        };
        let (_, reply) = tokio::try_join!(write, read).ok()?;
        child.wait().await.ok()?.success().then_some(reply)
    };
    let reply = tokio::select! {
        biased;
        _ = stop => None,
        result = tokio::time::timeout(timeout, completed) => result.ok().flatten(),
    };
    if let Some(reply) = reply {
        clean_title(&String::from_utf8_lossy(&reply))
    } else {
        // Timeout and service shutdown both confirm direct child exit before
        // releasing this naming worker.
        let _ = child.kill().await;
        None
    }
}

/// Reduce one model reply to a title, or `None` when nothing usable is left.
pub fn clean_title(reply: &str) -> Option<String> {
    if reply.len() > MAX_REPLY {
        return None;
    }
    // A model told to reply with one line still occasionally adds a label or a
    // fence; take the first line that survives cleanup.
    for raw in reply.lines() {
        let mut line = raw.trim();
        if line.is_empty() || line.starts_with("```") || line.starts_with('#') {
            continue;
        }
        for prefix in [
            "Title:",
            "title:",
            "Session:",
            "session:",
            "名称：",
            "标题：",
        ] {
            if let Some(rest) = line.strip_prefix(prefix) {
                line = rest.trim();
            }
        }
        line = line.trim_matches(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\''
                        | '`'
                        | '*'
                        | '_'
                        | '“'
                        | '”'
                        | '‘'
                        | '’'
                        | '「'
                        | '」'
                        | '《'
                        | '》'
                        | '：'
                        | ':'
                )
        });
        line = line.trim_end_matches(['.', '。', '!', '！', '?', '？', ',', '，', ';', '；']);
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.chars().any(|c| c.is_control()) {
            continue;
        }
        let title = clamp(&collapsed, TITLE_CHARS);
        let title = title.trim_end_matches(['.', '。', ' ', '…']);
        if !title.is_empty() {
            return Some(title.to_string());
        }
    }
    None
}

/// The no-model fallback: the prompt's first non-empty line, cut at 60
/// characters. Mirrors the placeholder the bridge has always written.
pub fn fallback_title(prompt: &str) -> String {
    let line = prompt.lines().find(|line| !line.trim().is_empty());
    clamp(line.unwrap_or(prompt), 60)
}

pub(crate) fn clamp(text: &str, limit: usize) -> String {
    let text = text.trim();
    let Some((end, _)) = text.char_indices().nth(limit) else {
        return text.to_string();
    };
    let mut out = String::with_capacity(end + '…'.len_utf8());
    out.push_str(&text[..end]);
    out.push('…');
    out
}

/// One compaction entry found in the transcript tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionSummary {
    pub entry_id: String,
    pub summary: String,
    pub timestamp: i64,
}

/// Locate a session's `.jsonl` lazily, then read a bounded tail for its latest
/// compaction entry. The handle is cheap to keep per session and re-locates when
/// the transcript was moved or replaced.
#[derive(Clone, Debug)]
pub struct CompactionProbe {
    root: PathBuf,
    session_id: String,
    path: Option<PathBuf>,
}

impl CompactionProbe {
    /// Resolve the native session root without touching the transcript.
    pub fn new(
        project: &Path,
        configured: Option<PathBuf>,
        session_id: &str,
    ) -> Result<Self, ServiceError> {
        let root = crate::run_timing::session_root(project, configured)?;
        Ok(Self {
            root,
            session_id: session_id.to_owned(),
            path: None,
        })
    }

    /// Latest appended compaction entry, regardless of the active branch.
    pub fn latest(&mut self) -> Option<CompactionSummary> {
        self.latest_matching(None)
    }

    pub(crate) fn latest_matching(&mut self, leaf: Option<&str>) -> Option<CompactionSummary> {
        if self.path.is_some() {
            if let Ok(summary) = self.latest_at_cached_path(leaf) {
                return summary;
            }
        }
        self.path = crate::history::find_saved_session(&self.root, &self.session_id).ok();
        self.latest_at_cached_path(leaf).ok().flatten()
    }

    /// Read from the previously located transcript after checking its identity.
    /// An error allows the caller to resolve the location again.
    pub(crate) fn latest_at_cached_path(
        &self,
        leaf: Option<&str>,
    ) -> std::io::Result<Option<CompactionSummary>> {
        let mut file = self.open_cached_transcript()?;
        Ok(read_tail(&mut file, leaf))
    }

    fn open_cached_transcript(&self) -> std::io::Result<std::fs::File> {
        let path = self.path.as_deref().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "no cached native transcript")
        })?;
        let parent = path.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "missing transcript directory",
            )
        })?;
        if !std::fs::symlink_metadata(parent)?.is_dir()
            || !std::fs::symlink_metadata(path)?.is_file()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the cached native transcript location changed",
            ));
        }
        let mut file = std::fs::File::open(path)?;
        crate::history::read_saved_header_from(
            &mut file,
            &self.session_id,
            crate::history::page::MAX_PAGE_BYTES,
        )
        .map_err(std::io::Error::other)?;
        Ok(file)
    }
}

/// Read the last [`SUMMARY_TAIL_BYTES`] of the open file and return its final
/// `compaction` entry. Read one preceding byte to locate the first record.
fn read_tail(file: &mut std::fs::File, leaf: Option<&str>) -> Option<CompactionSummary> {
    let (bytes, first_line) = read_tail_bytes(file)?;
    latest_compaction(&String::from_utf8_lossy(&bytes[first_line..]), leaf)
}

fn read_tail_bytes(file: &mut std::fs::File) -> Option<(Vec<u8>, usize)> {
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(SUMMARY_TAIL_BYTES);
    let mut partial_line = false;
    if start > 0 {
        file.seek(SeekFrom::Start(start - 1)).ok()?;
        let mut preceding = [0; 1];
        file.read_exact(&mut preceding).ok()?;
        partial_line = preceding[0] != b'\n';
    } else {
        file.rewind().ok()?;
    }
    let mut bytes = Vec::new();
    file.take(len - start).read_to_end(&mut bytes).ok()?;
    let first_line = if partial_line {
        bytes.iter().position(|byte| *byte == b'\n')? + 1
    } else {
        0
    };
    Some((bytes, first_line))
}

fn latest_compaction(body: &str, leaf: Option<&str>) -> Option<CompactionSummary> {
    let mut next = leaf.map(str::to_owned);
    for line in body.lines().rev().take(SUMMARY_TAIL_LINES) {
        if next.is_none() && !line.contains("\"compaction\"") {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value["kind"] != "entry" {
            continue;
        }
        if let Some(expected) = &next {
            if value["id"].as_str() != Some(expected.as_str()) {
                continue;
            }
        }
        if let Some(summary) = compaction_entry(&value) {
            return Some(summary);
        }
        if next.is_some() {
            // Appended parents precede their children. If a parent or the
            // requested leaf falls outside the window, leave the title alone.
            next = Some(value["parentId"].as_str()?.to_owned());
        }
    }
    None
}

fn compaction_entry(value: &Value) -> Option<CompactionSummary> {
    if value["type"] != "compaction" {
        return None;
    }
    let entry_id = value["id"].as_str().filter(|id| !id.is_empty())?;
    let summary = value["summary"]
        .as_str()
        .filter(|text| !text.trim().is_empty())?;
    Some(CompactionSummary {
        entry_id: entry_id.to_owned(),
        summary: clamp(summary, SUMMARY_CHARS),
        timestamp: value["timestamp"].as_i64().unwrap_or_default(),
    })
}

/// Provider/model the naming child should run on, read from the live host's
/// `get_state`. Any failure simply leaves the child on native defaults.
pub async fn session_binding(
    session: &crate::host::HostSession,
) -> (Option<String>, Option<String>) {
    let state = session_naming_state(session).await;
    state.as_ref().map(binding_from_state).unwrap_or_default()
}

pub(crate) async fn session_naming_state(session: &crate::host::HostSession) -> Option<Value> {
    session
        .command("get_state", json!({}), Duration::from_secs(10))
        .await
        .ok()
}

pub(crate) fn binding_from_state(state: &Value) -> (Option<String>, Option<String>) {
    let text = |key: &str| {
        state
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    (text("provider"), text("modelId").or_else(|| text("model")))
}

/// Recent user prompts of a branch, newest last, excluding `exclude`. Bounded by
/// `limit` and by the native summary preview (140 characters each).
pub async fn recent_user_prompts(
    session: &crate::host::HostSession,
    exclude: &str,
    limit: usize,
) -> Vec<String> {
    recent_user_context(session, exclude, limit, None)
        .await
        .map(|(_, prompts)| prompts)
        .unwrap_or_default()
}

pub(crate) async fn recent_user_context(
    session: &crate::host::HostSession,
    exclude: &str,
    limit: usize,
    leaf: Option<&str>,
) -> Option<(Option<String>, Vec<String>)> {
    let data = recent_user_page(session, limit, leaf).await?;
    let messages = data.get("messages")?.as_array()?;
    let leaf = data["leafId"]
        .as_str()
        .filter(|leaf| !leaf.is_empty())
        .map(str::to_owned);
    let exclude = exclude.trim();
    let mut prompts: Vec<String> = messages
        .iter()
        .filter_map(|message| message.get("preview").and_then(Value::as_str))
        .map(str::trim)
        .filter(|preview| !preview.is_empty() && *preview != exclude)
        .map(str::to_owned)
        .collect();
    // `get_message_summaries` returns oldest first; keep the closest prompts.
    if prompts.len() > limit {
        prompts.drain(..prompts.len() - limit);
    }
    Some((leaf, prompts))
}

async fn recent_user_page(
    session: &crate::host::HostSession,
    limit: usize,
    leaf: Option<&str>,
) -> Option<Value> {
    let mut query = json!({"limit": limit.clamp(1, 10), "role": "user"});
    if let Some(leaf) = leaf {
        query["leafId"] = json!(leaf);
    }
    session
        .command("get_message_summaries", query, Duration::from_secs(10))
        .await
        .ok()
}

/// Read the fork's native tail once, preferring compaction context on the live
/// branch. Inherited previews require both native branch membership and proof
/// that native copied their entries when it created the fork.
pub(crate) async fn fork_naming_context(
    project: PathBuf,
    configured: Option<PathBuf>,
    id: String,
    session: &crate::host::HostSession,
    leaf: Option<&str>,
) -> Option<String> {
    let active_leaf = leaf.map(str::to_owned);
    let (bytes, first_line, summary) = tokio::task::spawn_blocking(move || {
        let mut probe = CompactionProbe::new(&project, configured, &id).ok()?;
        probe.path = Some(crate::history::find_saved_session(&probe.root, &id).ok()?);
        let mut file = probe.open_cached_transcript().ok()?;
        let (bytes, first_line) = read_tail_bytes(&mut file)?;
        let summary = active_leaf.as_deref().and_then(|leaf| {
            latest_compaction(&String::from_utf8_lossy(&bytes[first_line..]), Some(leaf))
        });
        Some((bytes, first_line, summary))
    })
    .await
    .ok()??;
    if let Some(summary) = summary {
        return Some(compaction_context(&summary.summary));
    }
    const MAX_INHERITED_PROMPTS: usize = 4;
    let page = recent_user_page(session, MAX_INHERITED_PROMPTS + 1, leaf).await?;
    if leaf.is_some() && page["leafId"].as_str() != leaf {
        return None;
    }
    tokio::task::spawn_blocking(move || {
        let body = String::from_utf8_lossy(&bytes[first_line..]);
        let candidates: Vec<_> = page
            .get("messages")?
            .as_array()?
            .iter()
            .rev()
            .take(MAX_INHERITED_PROMPTS + 1)
            .filter_map(|message| {
                let id = message["entryId"].as_str()?;
                let preview = message["preview"].as_str()?.trim();
                (!preview.is_empty()).then_some((id, preview))
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let mut copied = std::collections::HashSet::new();
        for line in body.lines().rev().take(SUMMARY_TAIL_LINES) {
            if !line.contains("\"message\"") {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            // Native v4 forks copy entries with an explicit null lane. Normal
            // appends to the destination, including prompts, name their lane.
            if value["kind"] == "entry"
                && value["type"] == "message"
                && value.get("lane").is_some_and(Value::is_null)
            {
                if let Some((id, _)) = candidates
                    .iter()
                    .find(|(id, _)| value["id"].as_str() == Some(*id))
                {
                    copied.insert(*id);
                }
            }
        }
        let mut prompts: Vec<_> = candidates
            .into_iter()
            .filter(|(id, _)| copied.contains(id))
            .take(MAX_INHERITED_PROMPTS)
            .map(|(_, preview)| preview.to_owned())
            .collect();
        prompts.reverse();
        inherited_context(&prompts)
    })
    .await
    .ok()?
}

/// Wrap one compaction summary for the naming prompt.
pub fn compaction_context(summary: &str) -> String {
    let mut out = String::from("Compaction summary of this conversation:\n");
    out.push_str(&clamp(summary, CONTEXT_CHARS));
    out
}

/// Join inherited user prompts into one context block.
pub fn inherited_context(prompts: &[String]) -> Option<String> {
    if prompts.is_empty() {
        return None;
    }
    let mut out = String::from("Earlier user prompts in this session:\n");
    for prompt in prompts {
        out.push_str("- ");
        out.push_str(&clamp(prompt, 200));
        out.push('\n');
    }
    Some(out)
}

/// Which anchor asked for the name. It selects the material the generator sees;
/// it is not persisted, so a later anchor answers from the transcript again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchor {
    /// The first user prompt of the session, including a fork/clone's first one.
    FirstPrompt,
    /// A manual `/compact` or an automatic threshold compaction.
    Compaction,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(prompt: &str, context: Option<&str>) -> TitleRequest {
        TitleRequest {
            project: PathBuf::from("/tmp"),
            executable: PathBuf::from("rpi"),
            provider: None,
            model: None,
            prompt: prompt.into(),
            context: context.map(str::to_owned),
        }
    }

    #[test]
    fn replies_are_reduced_to_one_short_title() {
        assert_eq!(
            clean_title("Fix the parser\n"),
            Some("Fix the parser".into())
        );
        assert_eq!(
            clean_title("```\n**\"OAuth 登录修复。\"**\n```"),
            Some("OAuth 登录修复".into())
        );
        assert_eq!(
            clean_title("Title: `session names`"),
            Some("session names".into())
        );
        // A title longer than the ceiling is cut, never rejected.
        let long = clean_title(&"word ".repeat(40)).unwrap();
        assert!(long.chars().count() <= TITLE_CHARS + 1, "{long}");
        assert_eq!(clean_title("   \n\n"), None);
        assert_eq!(clean_title("```"), None);
        assert_eq!(clean_title(&"x".repeat(MAX_REPLY + 1)), None);
    }

    #[test]
    fn fallback_title_keeps_the_existing_placeholder_shape() {
        assert_eq!(
            fallback_title("\n\n  Fix the parser  \nmore"),
            "Fix the parser"
        );
        let title = fallback_title(&"x".repeat(120));
        assert_eq!(title.chars().count(), 61);
        assert!(title.ends_with('…'));
    }

    #[test]
    fn material_bounds_prompt_and_context_and_omits_empty_context() {
        let only_prompt = material(&request("  hello  ", None));
        assert!(only_prompt.ends_with("<user_prompt>\nhello\n</user_prompt>"));
        assert!(!only_prompt.contains("<context>"));
        let with_context = material(&request("hello", Some("  summary  ")));
        assert!(with_context.contains("<context>\nsummary\n</context>"));

        let long = material(&request(
            &"𝄞".repeat(PROMPT_CHARS + 50),
            Some(&"𝄢".repeat(CONTEXT_CHARS + 50)),
        ));
        assert_eq!(long.chars().filter(|c| *c == '𝄞').count(), PROMPT_CHARS);
        assert_eq!(long.chars().filter(|c| *c == '𝄢').count(), CONTEXT_CHARS);
    }

    #[test]
    fn material_carries_the_instruction_so_a_gateway_cannot_drop_it() {
        // The instruction must reach the model as user content: an
        // OpenAI-compatible gateway that replaces the system message would
        // otherwise answer the material instead of naming it.
        let material = material(&request("扫描磁盘，分析文件结构", None));
        assert!(
            material.starts_with(SYSTEM_PROMPT),
            "instruction must lead the stdin material: {material}"
        );
        assert!(material.contains("only name it"));
        assert!(material.ends_with("</user_prompt>"));
        // Still bounded: the instruction is the only fixed prefix.
        assert!(material.len() < SYSTEM_PROMPT.len() + PROMPT_CHARS * 4 + 128);
    }

    #[test]
    fn native_argv_stays_one_shot_and_tool_free() {
        let args = native_args(&request("hello", None));
        for required in [
            "--print",
            "--no-session",
            "--no-extensions",
            "--no-tools",
            "--no-context-files",
            "--no-skills",
            "--no-prompt-templates",
        ] {
            assert!(args.iter().any(|value| value == required), "{required}");
        }
        // The instruction travels on stdin; passing it as a system prompt let
        // gateways that own the system message replace it.
        assert!(!args.iter().any(|value| value == "--system-prompt"));
        assert!(!args.iter().any(|value| value == SYSTEM_PROMPT));
        // No binding: the child keeps native defaults instead of inventing one.
        assert!(!args.iter().any(|value| value == "--provider"));
        assert!(!args.iter().any(|value| value == "--model"));

        let bound = native_args(&TitleRequest {
            provider: Some("proxy".into()),
            model: Some("cn:free".into()),
            ..request("hello", None)
        });
        assert!(bound.windows(2).any(|pair| pair == ["--provider", "proxy"]));
        assert!(bound.windows(2).any(|pair| pair == ["--model", "cn:free"]));
    }

    #[test]
    fn only_a_user_title_is_final() {
        assert!(!replaceable(Some(TITLE_SOURCE_USER)));
        for source in [
            None,
            Some(TITLE_SOURCE_AUTO),
            Some(TITLE_SOURCE_PROMPT),
            Some(TITLE_SOURCE_PLACEHOLDER),
        ] {
            assert!(replaceable(source), "{source:?}");
        }
    }

    #[test]
    fn compaction_context_is_labelled_and_bounded() {
        let context = compaction_context(&"𝄞".repeat(CONTEXT_CHARS + 10));
        assert!(context.starts_with("Compaction summary"));
        assert_eq!(context.chars().filter(|c| *c == '𝄞').count(), CONTEXT_CHARS);
    }

    #[test]
    fn inherited_prompts_render_as_a_bounded_context_block() {
        assert_eq!(inherited_context(&[]), None);
        let context = inherited_context(&["first".into(), "second".into()]).unwrap();
        assert!(context.starts_with("Earlier user prompts"));
        assert!(context.contains("- first\n- second\n"));
    }

    fn fixture(lines: &[Value]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("rpi-naming-{}.jsonl", uuid::Uuid::new_v4()));
        let mut text = String::from(
            "{\"kind\":\"header\",\"version\":4,\"id\":\"x\",\"createdAt\":0,\"cwd\":\".\"}\n",
        );
        for line in lines {
            text.push_str(&line.to_string());
            text.push('\n');
        }
        std::fs::write(&path, text).unwrap();
        path
    }

    fn read_tail(path: &Path) -> Option<CompactionSummary> {
        super::read_tail(&mut std::fs::File::open(path).ok()?, None)
    }

    #[test]
    fn latest_compaction_comes_from_the_transcript_tail() {
        let path = fixture(&[
            json!({"kind":"entry","type":"compaction","id":"c1","seq":1,"timestamp":10,"summary":"old","retainedTail":[],"tokensBefore":5}),
            json!({"kind":"entry","type":"message","id":"m1","seq":2,"timestamp":11,"message":{"role":"user","content":"hi"}}),
            json!({"kind":"entry","type":"compaction","id":"c2","seq":3,"timestamp":12,"summary":"  new summary  ","retainedTail":[],"tokensBefore":9}),
            json!({"kind":"record","type":"operation_finished","id":"r","seq":4,"timestamp":13,"outcome":"completed"}),
        ]);
        let found = read_tail(&path).unwrap();
        assert_eq!(found.entry_id, "c2");
        assert_eq!(found.summary, "new summary");
        assert_eq!(found.timestamp, 12);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn tail_keeps_a_complete_compaction_at_the_exact_byte_boundary() {
        let path = fixture(&[
            json!({"kind":"entry","type":"compaction","id":"boundary","timestamp":1,"summary":"Keep this summary"}),
        ]);
        let mut transcript = std::fs::read(&path).unwrap();
        let header_end = transcript.iter().position(|byte| *byte == b'\n').unwrap() + 1;
        let trailer_end = b"\"}\n";
        transcript.extend_from_slice(b"{\"kind\":\"record\",\"type\":\"fixture\",\"data\":\"");
        transcript.resize(
            header_end + SUMMARY_TAIL_BYTES as usize - trailer_end.len(),
            b'x',
        );
        transcript.extend_from_slice(trailer_end);
        std::fs::write(&path, transcript).unwrap();

        let found = read_tail(&path);
        std::fs::remove_file(path).unwrap();
        assert_eq!(found.unwrap().entry_id, "boundary");
    }

    #[test]
    fn tail_without_compaction_or_with_garbage_is_empty() {
        let path = fixture(&[
            json!({"kind":"entry","type":"message","id":"m1","seq":1,"timestamp":1,"message":{"role":"user","content":"hi"}}),
            json!({"kind":"entry","type":"compaction","id":"c1","seq":2,"timestamp":2,"summary":"1","retainedTail":[],"tokensBefore":1}),
            json!({"kind":"entry","type":"compaction","id":"c2","seq":3,"timestamp":3,"summary":"","retainedTail":[],"tokensBefore":1}),
        ]);
        // An unusable newest entry is skipped: the previous summary is still the
        // latest material this branch produced.
        assert_eq!(read_tail(&path).unwrap().entry_id, "c1");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cached_probe_revalidates_replacements_before_reading_a_summary() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let path = project.join("first_target.jsonl");
        let write = |path: &Path, session_id: &str, entry_id: &str| {
            let header = json!({"kind":"header","version":4,"id":session_id,"cwd":project});
            let compaction = json!({"kind":"entry","type":"compaction","id":entry_id,"timestamp":1,"summary":"fixture"});
            std::fs::write(path, format!("{header}\n{compaction}\n")).unwrap();
        };
        write(&path, "target", "original");
        let mut probe =
            CompactionProbe::new(root.path(), Some(root.path().to_owned()), "target").unwrap();
        assert_eq!(probe.latest().unwrap().entry_id, "original");

        write(&path, "other", "foreign");
        assert_eq!(probe.latest(), None);

        std::fs::remove_file(path).unwrap();
        let moved = project.join("moved_target.jsonl");
        write(&moved, "target", "relocated");
        assert_eq!(probe.latest().unwrap().entry_id, "relocated");
    }

    #[test]
    fn probe_relocates_a_replaced_transcript() {
        let root = std::env::temp_dir().join(format!("rpi-naming-root-{}", uuid::Uuid::new_v4()));
        let id = uuid::Uuid::new_v4().to_string();
        std::fs::create_dir_all(root.join("cwd")).unwrap();
        let path = root.join("cwd").join(format!("2026_{id}.jsonl"));
        std::fs::write(
            &path,
            "{\"kind\":\"header\",\"version\":4,\"id\":\"x\",\"createdAt\":0,\"cwd\":\".\"}\n",
        )
        .unwrap();
        let mut probe = CompactionProbe::new(&root, Some(root.clone()), &id).unwrap();
        assert_eq!(probe.latest(), None);
        std::fs::write(&path, format!("{{\"kind\":\"header\",\"version\":4,\"id\":\"{id}\",\"createdAt\":0,\"cwd\":\".\"}}\n{{\"kind\":\"entry\",\"type\":\"compaction\",\"id\":\"c1\",\"seq\":1,\"timestamp\":1,\"summary\":\"s\",\"retainedTail\":[],\"tokensBefore\":1}}\n")).unwrap();
        assert_eq!(probe.latest().unwrap().entry_id, "c1");
        std::fs::remove_dir_all(root).unwrap();
    }
}
