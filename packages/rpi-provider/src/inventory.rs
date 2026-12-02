use rpi_ai::Api;
use rpi_plugin_sdk::{PluginApi, StbStringRef};
use std::fmt::Write;

const PROVIDERS: &[(&str, &str, Api)] = &[
    ("antigravity", "Google", Api::GoogleGenerativeAi),
    ("deepseek", "DeepSeek", Api::OpenaiCompletions),
    ("llama-cpp", "ggml-org (community)", Api::OpenaiCompletions),
    ("openai", "OpenAI", Api::OpenaiResponses),
    ("openai-codex", "OpenAI", Api::OpenaiCodexResponses),
    ("opencode-go", "Anomaly", Api::OpenaiCompletions),
    ("openrouter", "OpenRouter", Api::OpenaiCompletions),
    ("proxy", "Self-hosted", Api::OpenaiCompletions),
];

pub(crate) fn register(api: &PluginApi) -> i32 {
    api.register_command.map_or(0, |register| {
        register(
            StbStringRef::from_str("providers"),
            StbStringRef::from_str("List rpi-provider integrations, companies, and API protocols"),
            list_providers,
        )
    })
}

rpi_plugin_sdk::string_handler! {
    fn list_providers(_input, out, _data) {
        let mut text = String::from(
            "Providers supported by `rpi-provider`\n\n\
             | Provider ID | Company / maintainer | API protocol |\n\
             | --- | --- | --- |\n",
        );
        for (id, company, api) in PROVIDERS {
            writeln!(text, "| `{id}` | {company} | `{}` |", api.as_str())
                .expect("writing to a String is infallible");
        }
        text.push_str("\n`openai` uses the host's model catalog and transport. This extension adds ChatGPT browser sign-in.");
        let reply = serde_json::json!({"kind": "message", "markdown": true, "text": text});
        i32::from(!out.write(reply.to_string()))
    }
}
