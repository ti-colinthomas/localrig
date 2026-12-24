//! Tool registry and tool trait. Tools are async, take JSON args,
//! and return [`ToolOutput`]; the agent loop never knows tool
//! internals. See issue #10.

pub mod builtin;

use crate::{CoreResult, SessionId, ToolOutput, ToolSpec};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Whether a tool can mutate the workspace. The permission gate
/// (issue #11) decides what each class may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionClass {
    ReadOnly,
    Mutating,
}

/// Per-tool output caps (bytes) applied before output enters
/// model history. Over-cap output spills to a file (issue #36).
#[derive(Debug, Clone, Copy)]
pub struct ToolCaps {
    pub read: usize,
    pub grep: usize,
    pub glob: usize,
    pub run_command: usize,
}

impl Default for ToolCaps {
    fn default() -> Self {
        Self {
            read: 256 * 1024,
            grep: 64 * 1024,
            glob: 64 * 1024,
            run_command: 64 * 1024,
        }
    }
}

/// Everything a tool needs beyond its arguments.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub workspace_root: PathBuf,
    pub timeout: Duration,
    /// Session owning this run; `None` disables spill-to-file.
    pub session_id: Option<SessionId>,
    /// Base spill directory (`<home>/spill`); files land in
    /// `<spill_dir>/<session_id>/<n>.txt`.
    pub spill_dir: Option<PathBuf>,
    pub caps: ToolCaps,
}

impl ToolContext {
    /// Default per-command timeout: 60s, default output caps,
    /// no session/spill.
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            workspace_root,
            timeout: Duration::from_secs(60),
            session_id: None,
            spill_dir: None,
            caps: ToolCaps::default(),
        }
    }

    /// Attach a session and spill directory so over-cap output
    /// is spilled to a file `read_file` can retrieve.
    pub fn with_spill(mut self, session_id: SessionId, spill_dir: Option<PathBuf>) -> Self {
        self.session_id = Some(session_id);
        self.spill_dir = spill_dir;
        self
    }
}

/// A tool the model can call by name.
///
/// `call` returns a boxed future (not `async fn`) so the trait stays
/// `dyn`-compatible for `Arc<dyn Tool>` in [`ToolRegistry`].
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn permission(&self) -> PermissionClass;
    fn json_schema(&self) -> serde_json::Value;
    fn call<'a>(
        &'a self,
        args: serde_json::Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = CoreResult<ToolOutput>> + Send + 'a>>;
}

/// Name → tool lookup, plus provider-facing specs.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.push(tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.name() == name).cloned()
    }

    /// Specs for [`crate::ChatRequest::tools`].
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .iter()
            .map(|t| ToolSpec {
                name: t.name().to_string(),
                description: t.description().to_string(),
                json_schema: t.json_schema(),
            })
            .collect()
    }
}

/// Resolve `raw` against `ctx.workspace_root` and prove the result
/// stays inside the (canonicalized) root. Absolute paths inside the
/// root are accepted; symlinks and `..` escapes are rejected.
pub(crate) fn resolve_in_workspace(ctx: &ToolContext, raw: &str) -> CoreResult<PathBuf> {
    resolve_under(&ctx.workspace_root, raw)
}

pub(crate) fn resolve_under(root: &Path, raw: &str) -> CoreResult<PathBuf> {
    let joined = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        root.join(raw)
    };
    let normalized = normalize_lexically(&joined);
    if normalized
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(escape_error());
    }
    let root = root
        .canonicalize()
        .map_err(|_| crate::CoreError::Tool("workspace root does not exist".to_string()))?;

    // Canonicalize the longest existing ancestor, then re-append the
    // not-yet-existing tail (write_file targets, for example).
    let mut probe = normalized.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = probe.canonicalize() {
            let mut resolved = canon;
            for part in tail.iter().rev() {
                resolved.push(part);
            }
            return if resolved == root || resolved.starts_with(&root) {
                Ok(resolved)
            } else {
                Err(escape_error())
            };
        }
        match probe.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                probe = probe.parent().unwrap_or(probe);
                if probe.as_os_str().is_empty() {
                    return Err(crate::CoreError::Tool(format!(
                        "path does not exist: {raw}"
                    )));
                }
            }
            None => {
                return Err(crate::CoreError::Tool(format!(
                    "path does not exist: {raw}"
                )));
            }
        }
    }
}

fn escape_error() -> crate::CoreError {
    crate::CoreError::Tool("path escapes workspace root".to_string())
}

/// Resolve `.` / `..` lexically, without touching the filesystem.
/// A leading `..` on a relative path is preserved so callers can
/// reject escapes; on an absolute path it is a no-op at the root.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::Normal(name) => out.push(name),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
        }
    }
    out
}
