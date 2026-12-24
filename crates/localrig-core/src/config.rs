//! TOML configuration at `<home>/config.toml`. See issue #11.

use crate::paths;
use crate::CoreError;
use crate::CoreResult;
use serde::{Deserialize, Deserializer};

/// Empty string (or absent) api_key means "no key".
fn empty_to_none<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(value.filter(|v| !v.is_empty()))
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PermissionConfig {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelConfig {
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default, deserialize_with = "empty_to_none")]
    pub api_key: Option<String>,
}

/// Origin only: the provider appends `/v1/chat/completions` itself.
fn default_base_url() -> String {
    "http://127.0.0.1:11434".to_string()
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            base_url: default_base_url(),
            api_key: None,
        }
    }
}

/// One MCP server. `transport = "stdio"` spawns `command` with
/// `args`; `transport = "http"` connects to `url`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "transport", rename_all = "lowercase")]
pub enum McpServerConfig {
    Stdio {
        name: String,
        command: String,
        #[serde(default)]
        args: Vec<String>,
    },
    Http {
        name: String,
        url: String,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
}

/// Base system prompt override. `prompt_file` (relative paths
/// resolve against the workspace root) wins over inline `prompt`;
/// an unreadable file falls back to `prompt`, then to the built-in
/// default in [`crate::context_files`].
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SystemConfig {
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub prompt_file: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub permissions: PermissionConfig,
    #[serde(default)]
    pub models: ModelConfig,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub system: SystemConfig,
}

impl Config {
    /// Resolve the configured base system prompt, if any.
    pub fn resolve_system_prompt(&self, workspace_root: &std::path::Path) -> Option<String> {
        if let Some(file) = &self.system.prompt_file {
            let path = std::path::Path::new(file);
            let resolved = if path.is_absolute() {
                path.to_path_buf()
            } else {
                workspace_root.join(path)
            };
            if let Ok(content) = std::fs::read_to_string(&resolved) {
                return Some(content);
            }
        }
        self.system.prompt.clone()
    }
}

impl Config {
    /// Load `<home>/config.toml`. Missing file → defaults;
    /// malformed TOML → [`CoreError::Config`] (never silently ignored).
    pub fn load() -> CoreResult<Config> {
        let path = paths::config_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => return Err(CoreError::Io(e)),
        };
        toml::from_str(&text).map_err(|e| CoreError::Config(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::ENV_LOCK;

    fn with_home<T>(dir: &tempfile::TempDir, f: impl FnOnce() -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap();
        let saved = std::env::var("LOCALRIG_HOME").ok();
        std::env::set_var("LOCALRIG_HOME", dir.path());
        let result = f();
        match saved {
            Some(v) => std::env::set_var("LOCALRIG_HOME", v),
            None => std::env::remove_var("LOCALRIG_HOME"),
        }
        result
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config = with_home(&dir, Config::load).unwrap();
        assert_eq!(config.models.base_url, "http://127.0.0.1:11434");
        assert_eq!(config.models.api_key, None);
        assert!(config.permissions.allow.is_empty());
        assert!(config.permissions.deny.is_empty());
        assert!(config.mcp.servers.is_empty());
    }

    #[test]
    fn malformed_toml_is_config_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "[permissions\nallow = [").unwrap();
        let result = with_home(&dir, Config::load);
        assert!(
            matches!(result, Err(CoreError::Config(_))),
            "got {result:?}"
        );
    }

    #[test]
    fn parses_permissions_models_and_both_transports() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            r#"
            [permissions]
            allow = ["read_file", "grep"]
            deny = ["run_command"]

            [models]
            base_url = "http://127.0.0.1:8000/v1"
            api_key = ""

            [[mcp.servers]]
            name = "fs"
            transport = "stdio"
            command = "npx"
            args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]

            [[mcp.servers]]
            name = "remote"
            transport = "http"
            url = "http://127.0.0.1:8080/mcp"
            "#,
        )
        .unwrap();
        let config = with_home(&dir, Config::load).unwrap();
        assert_eq!(config.permissions.allow, vec!["read_file", "grep"]);
        assert_eq!(config.permissions.deny, vec!["run_command"]);
        assert_eq!(config.models.base_url, "http://127.0.0.1:8000/v1");
        assert_eq!(
            config.models.api_key, None,
            "empty api_key must become None"
        );
        assert_eq!(
            config.mcp.servers,
            vec![
                McpServerConfig::Stdio {
                    name: "fs".to_string(),
                    command: "npx".to_string(),
                    args: vec![
                        "-y".to_string(),
                        "@modelcontextprotocol/server-filesystem".to_string(),
                        "/tmp".to_string()
                    ],
                },
                McpServerConfig::Http {
                    name: "remote".to_string(),
                    url: "http://127.0.0.1:8080/mcp".to_string(),
                },
            ]
        );
    }

    #[test]
    fn system_prompt_inline_and_file_precedence() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            r#"
            [system]
            prompt = "inline prompt"
            prompt_file = "prompt.txt"
            "#,
        )
        .unwrap();
        let config = with_home(&dir, Config::load).unwrap();
        // Missing prompt_file falls back to the inline prompt.
        assert_eq!(
            config.resolve_system_prompt(dir.path()).as_deref(),
            Some("inline prompt")
        );
        std::fs::write(dir.path().join("prompt.txt"), "from file").unwrap();
        assert_eq!(
            config.resolve_system_prompt(dir.path()).as_deref(),
            Some("from file")
        );
    }

    #[test]
    fn non_empty_api_key_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[models]\napi_key = \"sk-test\"\n",
        )
        .unwrap();
        let config = with_home(&dir, Config::load).unwrap();
        assert_eq!(config.models.api_key.as_deref(), Some("sk-test"));
    }
}
