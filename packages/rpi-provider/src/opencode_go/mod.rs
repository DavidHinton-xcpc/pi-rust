//! OpenCode Go serves its text models through a shared Chat Completions endpoint.
use rpi_ai::{
    model::{
        MaxTokensField, OpenaiCompletionsCompat, OpenaiThinkingFormat, StreamingProtocolCompat,
    },
    Api, AssistantMessageEventStream, Context, InputModality, Model, ModelCost, Provider,
    SimpleStreamOptions, ThinkingLevelMap,
};
use rpi_plugin_sdk::provider::ProviderContext;
use serde::Deserialize;
use std::sync::{Arc, OnceLock};

pub(crate) const PROVIDER_ID: &str = "opencode-go";
const BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
const SESSION_HEADER: &str = "x-opencode-session";
const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogEntry {
    id: String,
    name: String,
    input: Vec<InputModality>,
    reasoning: bool,
    cost: ModelCost,
    context_window: u64,
    max_tokens: u64,
    thinking_level_map: Option<ThinkingLevelMap>,
    #[serde(default)]
    deepseek_thinking: bool,
}

fn models() -> &'static [Model] {
    static MODELS: OnceLock<Vec<Model>> = OnceLock::new();
    MODELS.get_or_init(|| {
        // Chat models from @earendil-works/pi-ai 1.6.0, selecting OpenCode's shared wire API.
        let catalog: Vec<CatalogEntry> =
            serde_json::from_str(include_str!("catalog.json")).expect("pinned OpenCode Go catalog");
        catalog
            .into_iter()
            .map(|entry| {
                let mut model = Model::new(
                    entry.id,
                    entry.name,
                    Api::OpenaiCompletions,
                    PROVIDER_ID,
                    BASE_URL,
                );
                model.input = entry.input;
                model.reasoning = entry.reasoning;
                model.cost = entry.cost;
                model.cost_configured = true;
                model.context_window = entry.context_window;
                model.max_tokens = entry.max_tokens;
                model.thinking_level_map = entry.thinking_level_map;
                model.compat = Some(StreamingProtocolCompat::OpenaiCompletions(
                    OpenaiCompletionsCompat {
                        supports_store: Some(false),
                        supports_strict_mode: Some(true),
                        max_tokens_field: Some(MaxTokensField::MaxTokens),
                        requires_reasoning_content: entry.deepseek_thinking.then_some(true),
                        thinking_format: entry
                            .deepseek_thinking
                            .then_some(OpenaiThinkingFormat::Deepseek),
                        ..Default::default()
                    },
                ));
                model
            })
            .collect()
    })
}

struct OpenCodeGoProvider {
    client: reqwest::Client,
    models: Vec<Model>,
}

#[async_trait::async_trait]
impl Provider for OpenCodeGoProvider {
    fn id(&self) -> &str {
        PROVIDER_ID
    }

    fn models(&self) -> &[Model] {
        &self.models
    }

    async fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        let mut options = options.clone();
        let headers = options.headers.get_or_insert_with(Default::default);
        for (name, value) in [
            (
                SESSION_HEADER,
                options
                    .session_id
                    .as_deref()
                    .filter(|id| !id.trim().is_empty()),
            ),
            ("user-agent", Some(USER_AGENT)),
        ] {
            let already_set = headers
                .keys()
                .chain(model.headers.iter().flat_map(|headers| headers.keys()))
                .any(|key| key.eq_ignore_ascii_case(name));
            if !already_set {
                // A request with no conversation (for example a standalone call) still needs a routing ID.
                let value = value.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
                headers.insert(name.into(), value);
            }
        }
        crate::transport::stream(Some(&self.client), model, context, &options, false).await
    }
}

fn create(
    context: &ProviderContext,
    model: &Model,
    _options: &SimpleStreamOptions,
) -> Result<Arc<dyn Provider>, String> {
    Ok(Arc::new(OpenCodeGoProvider {
        client: context.client(&model.base_url)?,
        models: vec![model.clone()],
    }))
}

crate::registration::register_provider!(
    PROVIDER_ID,
    BASE_URL,
    "openai-completions",
    serde_json::json!({"id": PROVIDER_ID, "models": models(), "apiKeyEnv": "OPENCODE_API_KEY", "requiresAuth": true}),
    create
);
