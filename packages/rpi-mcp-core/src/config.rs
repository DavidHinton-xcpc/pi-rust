//! Pi-compatible MCP server configuration owned by the extension.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct McpConfig {
    #[serde(default, rename = "mcpServers")]
    pub servers: BTreeMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum McpServerConfig {
    Stdio(StdioServer),
    Http(HttpServer),
}

impl McpServerConfig {
    pub(crate) fn is_enabled(&self) -> bool {
        match self {
            Self::Stdio(server) => server.enabled,
            Self::Http(server) => server.enabled,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct StdioServer {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    #[serde(default)]
    pub exposure: Exposure,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct HttpServer {
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    #[serde(default)]
    pub exposure: Exposure,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Exposure {
    #[default]
    Codemode,
    Deferred,
    Direct,
    Hidden,
}

fn default_true() -> bool {
    true
}
fn default_timeout() -> u64 {
    60
}

impl McpConfig {
    pub fn parse(text: &str) -> Result<Self, String> {
        let config: Self =
            serde_json::from_str(text).map_err(|error| format!("invalid mcp config: {error}"))?;
        for (name, server) in &config.servers {
            validate_name(name)?;
            match server {
                McpServerConfig::Stdio(server) if server.command.trim().is_empty() => {
                    return Err(format!("MCP server {name:?} has an empty command"));
                }
                McpServerConfig::Http(server) if server.url.trim().is_empty() => {
                    return Err(format!("MCP server {name:?} has an empty URL"));
                }
                _ => {}
            }
        }
        Ok(config)
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ToolPolicy {
    #[serde(default)]
    deny: Vec<String>,
    #[serde(alias = "readonly")]
    read_only: Option<Vec<String>>,
    preset: Option<PolicyPreset>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum PolicyPreset {
    Database,
    Off,
}

impl ToolPolicy {
    fn check(&self, server: &str, tool: &str, database: bool) -> Result<(), String> {
        let matches = |patterns: &[String]| -> Result<bool, String> {
            let mut matched = false;
            for pattern in patterns {
                let pattern = glob::Pattern::new(pattern)
                    .map_err(|e| format!("invalid MCP toolPolicy glob for {server:?}: {e}"))?;
                matched |= pattern.matches(tool);
            }
            Ok(matched)
        };
        let denied = matches(&self.deny)?;
        let allowed = match &self.read_only {
            Some(patterns) => matches(patterns)?,
            None => true,
        };
        let database_preset = match self.preset {
            Some(PolicyPreset::Database) => true,
            Some(PolicyPreset::Off) => false,
            None => database,
        };
        let database_write = database_preset
            && ["*_execute_*", "*_open_table", "*_rollback_*"]
                .iter()
                .any(|pattern| {
                    glob::Pattern::new(pattern)
                        .expect("valid preset glob")
                        .matches(tool)
                });
        if denied || !allowed || database_write {
            return Err(format!(
                "MCP tool {tool:?} on server {server:?} is denied by toolPolicy; execute it manually if intended"
            ));
        }
        Ok(())
    }
}

pub(crate) fn server_controls(
    text: &str,
    server: &str,
    tool: Option<&str>,
) -> Result<Option<u64>, String> {
    let document: Value =
        serde_json::from_str(text).map_err(|e| format!("invalid mcp config: {e}"))?;
    let config = &document["mcpServers"][server];
    if let Some(tool) = tool {
        let policy: ToolPolicy = match config.get("toolPolicy") {
            Some(policy) => serde_json::from_value(policy.clone())
                .map_err(|e| format!("invalid MCP toolPolicy for {server:?}: {e}"))?,
            None => ToolPolicy::default(),
        };
        // Recognize the configured dbx binary without starting the server or
        // guessing from model-controlled names. Other databases can be declared.
        let database = config["kind"] == "database"
            || config["command"]
                .as_str()
                .and_then(|command| command.rsplit(['/', '\\']).next())
                .is_some_and(|name| {
                    name.eq_ignore_ascii_case("dbx-mcp") || name.eq_ignore_ascii_case("dbx-mcp.exe")
                });
        policy.check(server, tool, database)?;
    }
    config
        .get("startupTimeout")
        .map(|value| {
            value
                .as_u64()
                .filter(|n| (1..=300).contains(n))
                .ok_or_else(|| {
                    format!("MCP startupTimeout for {server:?} must be an integer from 1 to 300")
                })
        })
        .transpose()
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err(format!("invalid MCP server name {name:?}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pi_mcp_servers_shape() {
        let config = McpConfig::parse(
            r#"{
          "mcpServers": {
            "docs": {"type":"stdio", "command":"node", "args":["server.js"]},
            "remote": {"url":"https://example.com/mcp", "exposure":"direct"}
          }
        }"#,
        )
        .unwrap();
        assert_eq!(config.servers.len(), 2);
        assert!(matches!(config.servers["docs"], McpServerConfig::Stdio(_)));
        assert!(matches!(config.servers["remote"], McpServerConfig::Http(_)));
    }

    #[test]
    fn database_defaults_cover_dbx_executables_and_declared_database_servers() {
        let config = r#"{"mcpServers":{
            "windows":{"command":"C:\\tools\\dbx-mcp.exe"},
            "unix":{"command":"/usr/local/bin/dbx-mcp"},
            "declared":{"url":"https://example.com/mcp","kind":"database"},
            "override":{"command":"dbx-mcp","toolPolicy":{"preset":"off"}}
        }}"#;
        for server in ["windows", "unix", "declared"] {
            let error = server_controls(config, server, Some("dbx_execute_query")).unwrap_err();
            assert!(error.contains("denied by toolPolicy"));
            assert!(server_controls(config, server, Some("dbx_list_connections")).is_ok());
        }
        assert!(server_controls(config, "override", Some("dbx_execute_query")).is_ok());
    }

    #[test]
    fn rejects_invalid_server_name() {
        let error = McpConfig::parse(r#"{"mcpServers":{"bad.name":{"command":"x"}}}"#).unwrap_err();
        assert!(error.contains("invalid MCP server name"));
    }
}
