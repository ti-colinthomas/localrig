//! Built-in tools: file read/write/edit, grep, glob, shell command.
//! All paths go through [`super::resolve_in_workspace`].

use super::{resolve_in_workspace, resolve_under, PermissionClass, Tool, ToolContext};
use crate::{CoreError, CoreResult, SessionId, ToolOutput};
use serde_json::{json, Value};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;

/// Truncate `text` to `max` bytes on a char boundary, marking the cut.
fn truncate_output(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_string();
    out.push_str("\n[output truncated]");
    out
}

/// Global disk guard across all spill dirs (issue #36). Evicts
/// oldest sessions' spill first, never the active session.
const SPILL_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

fn floor_char_boundary(text: &str, mut end: usize) -> usize {
    end = end.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Write `text` to `<spill_dir>/<session>/<n>.txt` and return the
/// path, or `None` when spill is not configured for this context.
fn spill_full_output(ctx: &ToolContext, text: &str) -> Option<PathBuf> {
    let (session_id, spill_dir) = (ctx.session_id.as_ref()?, ctx.spill_dir.as_ref()?);
    let dir = spill_dir.join(session_id.to_string());
    std::fs::create_dir_all(&dir).ok()?;
    let next = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".txt"))
                .and_then(|n| n.parse::<usize>().ok())
        })
        .max()
        .map_or(1, |n| n + 1);
    let path = dir.join(format!("{next}.txt"));
    std::fs::write(&path, text).ok()?;
    enforce_spill_budget(spill_dir, Some(session_id), SPILL_BUDGET_BYTES);
    Some(path)
}

/// Evict oldest session spill dirs while total spill exceeds
/// `SPILL_BUDGET_BYTES`, never evicting `active`. Best effort.
fn enforce_spill_budget(spill_dir: &Path, active: Option<&SessionId>, budget: u64) {
    let Ok(entries) = std::fs::read_dir(spill_dir) else {
        return;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf, u64)> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter_map(|p| {
            let size = std::fs::read_dir(&p)
                .ok()?
                .filter_map(Result::ok)
                .filter_map(|e| e.metadata().ok())
                .map(|m| m.len())
                .sum();
            Some((
                std::fs::metadata(&p).and_then(|m| m.modified()).ok()?,
                p,
                size,
            ))
        })
        .collect();
    dirs.sort_by_key(|(modified, _, _)| *modified);
    let mut total: u64 = dirs.iter().map(|(_, _, size)| *size).sum();
    for (_, path, size) in &dirs {
        if total <= budget {
            break;
        }
        if active.is_some_and(|id| {
            path.file_name()
                .is_some_and(|n| n == id.to_string().as_str())
        }) {
            continue;
        }
        if std::fs::remove_dir_all(path).is_ok() {
            total = total.saturating_sub(*size);
        }
    }
}

/// Cap `text` at `max` bytes for the model. Over-cap output with
/// spill configured returns a head/tail preview plus a marker
/// naming the spill path (readable via `read_file`); without
/// spill it falls back to plain truncation.
fn cap_output(ctx: &ToolContext, text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let Some(path) = spill_full_output(ctx, &text) else {
        return truncate_output(text, max);
    };
    let head_end = floor_char_boundary(&text, max * 2 / 3);
    let tail_start = text.len() - floor_char_boundary(&text, max / 3);
    format!(
        "{}\n[output truncated: {} bytes total; full output saved to {} (use read_file on that path for the rest)]\n{}",
        &text[..head_end],
        text.len(),
        path.display(),
        &text[tail_start..]
    )
}

/// `read_file` path resolution: workspace first, then (only when
/// spill is configured) a `.txt` directly under
/// `<spill_dir>/<session_id>/`.
fn resolve_read_path(ctx: &ToolContext, raw: &str) -> CoreResult<PathBuf> {
    match resolve_in_workspace(ctx, raw) {
        Ok(path) => Ok(path),
        Err(e) => {
            let Some(spill_dir) = &ctx.spill_dir else {
                return Err(e);
            };
            if !Path::new(raw).is_absolute() {
                return Err(e);
            }
            let path = resolve_under(spill_dir, raw)?;
            let escape = || CoreError::Tool("path escapes workspace root".to_string());
            let Ok(canon_root) = spill_dir.canonicalize() else {
                return Err(escape());
            };
            let parent = path.parent().and_then(Path::parent).ok_or_else(escape)?;
            if parent != canon_root || path.extension().and_then(|e| e.to_str()) != Some("txt") {
                return Err(escape());
            }
            Ok(path)
        }
    }
}

// --- argument helpers ---

fn required_str<'a>(args: &'a Value, name: &str) -> CoreResult<&'a str> {
    args.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| CoreError::Tool(format!("missing or invalid argument: {name}")))
}

fn optional_u64(args: &Value, name: &str) -> CoreResult<Option<u64>> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| {
            CoreError::Tool(format!("argument {name} must be a non-negative integer"))
        }),
    }
}

fn optional_bool(args: &Value, name: &str) -> CoreResult<bool> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(CoreError::Tool(format!(
            "argument {name} must be a boolean"
        ))),
    }
}

fn optional_str<'a>(args: &'a Value, name: &str, default: &'a str) -> CoreResult<&'a str> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(s)) => Ok(s),
        Some(_) => Err(CoreError::Tool(format!("argument {name} must be a string"))),
    }
}

/// Apply one `old` → `new` replacement. Without `replace_all`,
/// zero or multiple matches is an error (the file must not be
/// guessed at). Returns the new text and the replacement count.
fn apply_replacement(
    text: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> CoreResult<(String, usize)> {
    if old.is_empty() {
        return Err(CoreError::Tool("old_text must not be empty".to_string()));
    }
    let matches = text.matches(old).count();
    if matches == 0 {
        return Err(CoreError::Tool(
            "old_text not found (0 matches)".to_string(),
        ));
    }
    if !replace_all && matches > 1 {
        return Err(CoreError::Tool(format!(
            "old_text must occur exactly once, found {matches}; use replaceAll to replace every occurrence"
        )));
    }
    Ok((
        if replace_all {
            text.replace(old, new)
        } else {
            text.replacen(old, new, 1)
        },
        matches,
    ))
}

/// One-line diff summary for a single edit, so the model can
/// verify its own change without re-reading the file.
fn diff_summary(path: &Path, old: &str, new: &str, count: usize) -> String {
    format!(
        "{}: replaced {count} occurrence(s)\n- {old}\n+ {new}",
        path.display()
    )
}

fn read_text(path: &Path) -> CoreResult<String> {
    let bytes = std::fs::read(path).map_err(|e| CoreError::Tool(e.to_string()))?;
    String::from_utf8(bytes)
        .map_err(|_| CoreError::Tool(format!("not valid UTF-8: {}", path.display())))
}

fn output(content: String) -> ToolOutput {
    ToolOutput {
        content,
        is_error: false,
    }
}

// --- read_file ---

#[derive(Debug, Default, Clone, Copy)]
pub struct ReadFile;

impl Tool for ReadFile {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read a UTF-8 text file. Optional 1-based `offset` and `limit` select a line range."
    }
    fn permission(&self) -> PermissionClass {
        PermissionClass::ReadOnly
    }
    fn json_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "offset": { "type": "integer", "minimum": 1 },
                "limit": { "type": "integer", "minimum": 1 }
            },
            "required": ["path"]
        })
    }
    fn call<'a>(
        &'a self,
        args: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = CoreResult<ToolOutput>> + Send + 'a>> {
        Box::pin(async move {
            let path = resolve_read_path(ctx, required_str(&args, "path")?)?;
            if !path.is_file() {
                return Err(CoreError::Tool(format!("not a file: {}", path.display())));
            }
            let offset = optional_u64(&args, "offset")?;
            let limit = optional_u64(&args, "limit")?;
            let text = read_text(&path)?;
            let mut lines: Box<dyn Iterator<Item = &str>> = Box::new(text.lines());
            if let Some(offset) = offset {
                lines = Box::new(lines.skip(offset.saturating_sub(1) as usize));
            }
            if let Some(limit) = limit {
                lines = Box::new(lines.take(limit as usize));
            }
            Ok(output(cap_output(
                ctx,
                lines.collect::<Vec<_>>().join("\n"),
                ctx.caps.read,
            )))
        })
    }
}

// --- write_file ---

#[derive(Debug, Default, Clone, Copy)]
pub struct WriteFile;

impl Tool for WriteFile {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        "Write `content` to `path`, creating parent directories. Full overwrite."
    }
    fn permission(&self) -> PermissionClass {
        PermissionClass::Mutating
    }
    fn json_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"]
        })
    }
    fn call<'a>(
        &'a self,
        args: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = CoreResult<ToolOutput>> + Send + 'a>> {
        Box::pin(async move {
            let path = resolve_in_workspace(ctx, required_str(&args, "path")?)?;
            let content = required_str(&args, "content")?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| CoreError::Tool(e.to_string()))?;
            }
            std::fs::write(&path, content).map_err(|e| CoreError::Tool(e.to_string()))?;
            Ok(output(String::new()))
        })
    }
}

// --- edit_file ---

#[derive(Debug, Default, Clone, Copy)]
pub struct EditFile;

impl Tool for EditFile {
    fn name(&self) -> &str {
        "edit_file"
    }
    fn description(&self) -> &str {
        "Replace `old_text` with `new_text`. Without `replaceAll`, `old_text` must occur exactly once; with it, every occurrence is replaced. Returns a diff summary; the file is left untouched on error."
    }
    fn permission(&self) -> PermissionClass {
        PermissionClass::Mutating
    }
    fn json_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "old_text": { "type": "string" },
                "new_text": { "type": "string" },
                "replaceAll": { "type": "boolean" }
            },
            "required": ["path", "old_text", "new_text"]
        })
    }
    fn call<'a>(
        &'a self,
        args: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = CoreResult<ToolOutput>> + Send + 'a>> {
        Box::pin(async move {
            let path = resolve_in_workspace(ctx, required_str(&args, "path")?)?;
            let old_text = required_str(&args, "old_text")?;
            let new_text = required_str(&args, "new_text")?;
            let replace_all = optional_bool(&args, "replaceAll")?;
            let text = read_text(&path)?;
            let (edited, count) = apply_replacement(&text, old_text, new_text, replace_all)?;
            std::fs::write(&path, edited).map_err(|e| CoreError::Tool(e.to_string()))?;
            Ok(output(diff_summary(&path, old_text, new_text, count)))
        })
    }
}

// --- patch ---

/// One `{path, old, new}` replacement, after argument parsing.
struct PatchEdit {
    path: PathBuf,
    old_text: String,
    new_text: String,
    replace_all: bool,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Patch;

impl Tool for Patch {
    fn name(&self) -> &str {
        "patch"
    }
    fn description(&self) -> &str {
        "Apply multiple `{path, old_text, new_text}` replacements in one call. All-or-nothing: a parse error, missing file, or ambiguous `old_text` in any edit changes no file. Returns a summary per touched file."
    }
    fn permission(&self) -> PermissionClass {
        PermissionClass::Mutating
    }
    fn json_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "old_text": { "type": "string" },
                            "new_text": { "type": "string" },
                            "replaceAll": { "type": "boolean" }
                        },
                        "required": ["path", "old_text", "new_text"]
                    }
                }
            },
            "required": ["edits"]
        })
    }
    fn call<'a>(
        &'a self,
        args: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = CoreResult<ToolOutput>> + Send + 'a>> {
        Box::pin(async move {
            let Some(edits) = args.get("edits").and_then(Value::as_array) else {
                return Err(CoreError::Tool(
                    "missing or invalid argument: edits (array of {path, old_text, new_text})"
                        .to_string(),
                ));
            };
            if edits.is_empty() {
                return Err(CoreError::Tool("edits must not be empty".to_string()));
            }
            // Parse phase: no filesystem writes yet.
            let mut parsed: Vec<PatchEdit> = Vec::with_capacity(edits.len());
            for edit in edits {
                parsed.push(PatchEdit {
                    path: resolve_in_workspace(ctx, required_str(edit, "path")?)?,
                    old_text: required_str(edit, "old_text")?.to_string(),
                    new_text: required_str(edit, "new_text")?.to_string(),
                    replace_all: optional_bool(edit, "replaceAll")?,
                });
            }
            // Apply phase: work on in-memory copies, grouped by file
            // in first-seen order, so multiple edits to one file
            // compose and any ambiguity still changes nothing.
            // (path, original, edited) per file, first-seen order.
            let mut pending: Vec<(PathBuf, String, String)> = Vec::new();
            let mut counts: Vec<(PathBuf, usize)> = Vec::new();
            for edit in &parsed {
                let idx = match pending.iter().position(|(p, _, _)| *p == edit.path) {
                    Some(idx) => idx,
                    None => {
                        let original = read_text(&edit.path)?;
                        pending.push((edit.path.clone(), original.clone(), original));
                        pending.len() - 1
                    }
                };
                let (next, count) = apply_replacement(
                    &pending[idx].2,
                    &edit.old_text,
                    &edit.new_text,
                    edit.replace_all,
                )
                .map_err(|e| CoreError::Tool(format!("{}: {e}", edit.path.display())))?;
                pending[idx].2 = next;
                if let Some(entry) = counts.iter_mut().find(|(p, _)| *p == edit.path) {
                    entry.1 += count;
                } else {
                    counts.push((edit.path.clone(), count));
                }
            }
            // Write phase: if a write fails, roll back files already
            // written to their original contents (best effort).
            let mut written: Vec<(PathBuf, String)> = Vec::new();
            for (path, original, edited) in &pending {
                if let Err(e) = std::fs::write(path, edited) {
                    for (done_path, done_original) in &written {
                        let _ = std::fs::write(done_path, done_original);
                    }
                    return Err(CoreError::Tool(e.to_string()));
                }
                written.push((path.clone(), original.clone()));
            }
            let summary = counts
                .iter()
                .map(|(path, n)| format!("{}: replaced {n} occurrence(s)", path.display()))
                .collect::<Vec<_>>()
                .join("\n");
            Ok(output(summary))
        })
    }
}

// --- grep ---

const MAX_GREP_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Default, Clone, Copy)]
pub struct Grep;

impl Tool for Grep {
    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> &str {
        "Regex-search files under `path` (default \".\"). Returns `path:line: text` matches. Skips .git, binary files, and files over 1 MiB."
    }
    fn permission(&self) -> PermissionClass {
        PermissionClass::ReadOnly
    }
    fn json_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string" },
                "path": { "type": "string" },
                "glob": { "type": "string" }
            },
            "required": ["pattern"]
        })
    }
    fn call<'a>(
        &'a self,
        args: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = CoreResult<ToolOutput>> + Send + 'a>> {
        Box::pin(async move {
            let pattern = regex::Regex::new(required_str(&args, "pattern")?)
                .map_err(|e| CoreError::Tool(format!("invalid regex: {e}")))?;
            let root = resolve_in_workspace(ctx, optional_str(&args, "path", ".")?)?;
            let glob_filter = match args.get("glob").and_then(Value::as_str) {
                None => None,
                Some(pattern) => Some(
                    glob::Pattern::new(pattern)
                        .map_err(|e| CoreError::Tool(format!("invalid glob: {e}")))?,
                ),
            };
            let mut hits: Vec<String> = Vec::new();
            let mut hit_bytes = 0usize;
            // Canonical root for the per-entry containment check below:
            // a symlink inside the workspace must not leak files
            // outside it.
            let canon_root = root.canonicalize().unwrap_or_else(|_| root.clone());
            let entries = if root.is_file() {
                vec![root.clone()]
            } else {
                walkdir::WalkDir::new(&root)
                    .follow_links(false)
                    .into_iter()
                    .filter_entry(|e| e.file_name() != ".git")
                    .filter_map(|e| e.ok())
                    .filter(|e| e.file_type().is_file() && !e.path().is_symlink())
                    .map(|e| e.into_path())
                    .collect()
            };
            'search: for path in entries {
                if let Some(filter) = &glob_filter {
                    // `root` is canonicalized by resolve_in_workspace;
                    // walkdir yields paths under it (macOS /private).
                    let rel = path
                        .strip_prefix(&root)
                        .or_else(|_| path.strip_prefix(&ctx.workspace_root))
                        .unwrap_or(&path)
                        .to_string_lossy();
                    if !filter.matches(rel.as_ref()) {
                        continue;
                    }
                }
                // Re-check via symlink_metadata (no following) and
                // canonical containment: defense in depth if a
                // symlink slipped past the walk filter.
                let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if !metadata.is_file() || metadata.len() > MAX_GREP_FILE_BYTES {
                    continue;
                }
                if let Ok(canon) = std::fs::canonicalize(&path) {
                    if !canon.starts_with(&canon_root) {
                        continue;
                    }
                }
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                if bytes.contains(&0) {
                    continue; // binary
                }
                let text = String::from_utf8_lossy(&bytes);
                let rel = path
                    .strip_prefix(&root)
                    .or_else(|_| path.strip_prefix(&ctx.workspace_root))
                    .unwrap_or(&path)
                    .display()
                    .to_string();
                for (i, line) in text.lines().enumerate() {
                    if pattern.is_match(line) {
                        let hit = format!("{rel}:{}: {line}", i + 1);
                        hit_bytes += hit.len() + 1;
                        hits.push(hit);
                        if hit_bytes > ctx.caps.grep {
                            break 'search;
                        }
                    }
                }
            }
            Ok(output(cap_output(ctx, hits.join("\n"), ctx.caps.grep)))
        })
    }
}

// --- glob ---

#[derive(Debug, Default, Clone, Copy)]
pub struct GlobSearch;

impl Tool for GlobSearch {
    fn name(&self) -> &str {
        "glob"
    }
    fn description(&self) -> &str {
        "List files matching `pattern`, relative to the workspace root. Sorted; skips .git."
    }
    fn permission(&self) -> PermissionClass {
        PermissionClass::ReadOnly
    }
    fn json_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string" }
            },
            "required": ["pattern"]
        })
    }
    fn call<'a>(
        &'a self,
        args: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = CoreResult<ToolOutput>> + Send + 'a>> {
        Box::pin(async move {
            let pattern = required_str(&args, "pattern")?;
            // `glob` joins the pattern verbatim, so `../secret.txt`
            // (or an absolute pattern) would escape the root. Reject
            // `..` components and absolute patterns up front, then
            // re-prove containment per hit below.
            if Path::new(pattern).is_absolute()
                || Path::new(pattern)
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
            {
                return Err(CoreError::Tool("path escapes workspace root".to_string()));
            }
            let root = ctx
                .workspace_root
                .canonicalize()
                .map_err(|_| CoreError::Tool("workspace root does not exist".to_string()))?;
            let full = root.join(pattern);
            let mut found: Vec<String> = Vec::new();
            for entry in glob::glob(&full.to_string_lossy())
                .map_err(|e| CoreError::Tool(format!("invalid glob: {e}")))?
            {
                let Ok(path) = entry else { continue };
                if !path.is_file() {
                    continue;
                }
                if path.components().any(|c| c.as_os_str() == ".git") {
                    continue;
                }
                // Resolve symlinks: a link inside the root must not
                // enumerate files outside it.
                let Ok(canon) = path.canonicalize() else {
                    continue;
                };
                if !canon.starts_with(&root) {
                    continue;
                }
                if let Ok(rel) = canon.strip_prefix(&root) {
                    found.push(rel.display().to_string());
                }
            }
            found.sort();
            Ok(output(cap_output(ctx, found.join("\n"), ctx.caps.glob)))
        })
    }
}

// --- run_command ---

#[derive(Debug, Default, Clone, Copy)]
pub struct RunCommand;

impl Tool for RunCommand {
    fn name(&self) -> &str {
        "run_command"
    }
    fn description(&self) -> &str {
        "Run `command` with `args` (no shell) in `cwd` (default \".\"). Captures stdout and stderr; is_error when the exit status is non-zero. Output is capped and spilled to a file the marker names, readable with `read_file`."
    }
    fn permission(&self) -> PermissionClass {
        PermissionClass::Mutating
    }
    fn json_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "args": { "type": "array", "items": { "type": "string" } },
                "cwd": { "type": "string" }
            },
            "required": ["command"]
        })
    }
    fn call<'a>(
        &'a self,
        args: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = CoreResult<ToolOutput>> + Send + 'a>> {
        Box::pin(async move {
            let command = required_str(&args, "command")?;
            let arg_list: Vec<&str> = args
                .get("args")
                .map(|v| {
                    v.as_array()
                        .ok_or_else(|| {
                            CoreError::Tool("argument args must be an array".to_string())
                        })
                        .and_then(|arr| {
                            arr.iter()
                                .map(|item| {
                                    item.as_str().ok_or_else(|| {
                                        CoreError::Tool("args entries must be strings".to_string())
                                    })
                                })
                                .collect::<Result<Vec<_>, _>>()
                        })
                })
                .transpose()?
                .unwrap_or_default();
            let cwd = resolve_in_workspace(ctx, optional_str(&args, "cwd", ".")?)?;
            if !cwd.is_dir() {
                return Err(CoreError::Tool(format!(
                    "cwd is not a directory: {}",
                    cwd.display()
                )));
            }
            // kill_on_drop: a timeout drops this future, and without
            // it the child would keep running (and writing files).
            // The agent loop's per-tool timeout drops the same
            // future, so it inherits the kill.
            let run = tokio::process::Command::new(command)
                .args(arg_list)
                .current_dir(&cwd)
                .kill_on_drop(true)
                .output();
            let output = tokio::time::timeout(ctx.timeout, run)
                .await
                .map_err(|_| CoreError::Tool("command timed out".to_string()))?
                .map_err(|e| CoreError::Tool(e.to_string()))?;
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&output.stderr));
            Ok(ToolOutput {
                content: cap_output(ctx, text, ctx.caps.run_command),
                is_error: !output.status.success(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ToolContext, ToolRegistry};
    use std::sync::Arc;
    use std::time::Duration;

    fn ctx(dir: &tempfile::TempDir) -> ToolContext {
        ToolContext::new(dir.path().to_path_buf())
    }

    fn write(dir: &tempfile::TempDir, rel: &str, content: &str) {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[tokio::test]
    async fn read_file_happy_and_line_range() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "a.txt", "one\ntwo\nthree\n");
        let out = ReadFile
            .call(json!({"path": "a.txt"}), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(out.content, "one\ntwo\nthree");
        let out = ReadFile
            .call(
                json!({"path": "a.txt", "offset": 2, "limit": 1}),
                &ctx(&dir),
            )
            .await
            .unwrap();
        assert_eq!(out.content, "two");
    }

    #[tokio::test]
    async fn read_file_errors_missing_and_binary() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ReadFile
            .call(json!({"path": "nope.txt"}), &ctx(&dir))
            .await
            .is_err());
        std::fs::write(dir.path().join("bin.dat"), [0xFFu8, 0xFE, 0x00]).unwrap();
        assert!(ReadFile
            .call(json!({"path": "bin.dat"}), &ctx(&dir))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn write_file_creates_parents_and_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        WriteFile
            .call(
                json!({"path": "deep/nested/out.txt", "content": "v1"}),
                &ctx(&dir),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("deep/nested/out.txt")).unwrap(),
            "v1"
        );
        WriteFile
            .call(
                json!({"path": "deep/nested/out.txt", "content": "v2"}),
                &ctx(&dir),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("deep/nested/out.txt")).unwrap(),
            "v2"
        );
    }

    #[tokio::test]
    async fn edit_file_unique_only_and_untouched_on_ambiguity() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "e.txt", "hello world, hello again");
        EditFile
            .call(
                json!({"path": "e.txt", "old_text": "world", "new_text": "there"}),
                &ctx(&dir),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("e.txt")).unwrap(),
            "hello there, hello again"
        );
        // Two matches: error, file unchanged.
        assert!(EditFile
            .call(
                json!({"path": "e.txt", "old_text": "hello", "new_text": "hi"}),
                &ctx(&dir)
            )
            .await
            .is_err());
        // Zero matches: error, file unchanged.
        assert!(EditFile
            .call(
                json!({"path": "e.txt", "old_text": "zzz", "new_text": "hi"}),
                &ctx(&dir)
            )
            .await
            .is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("e.txt")).unwrap(),
            "hello there, hello again"
        );
    }

    #[tokio::test]
    async fn edit_file_replace_all_and_diff_summary() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "e.txt", "foo bar foo baz foo");
        let out = EditFile
            .call(
                json!({"path": "e.txt", "old_text": "foo", "new_text": "qux", "replaceAll": true}),
                &ctx(&dir),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("e.txt")).unwrap(),
            "qux bar qux baz qux"
        );
        assert!(out.content.contains("replaced 3 occurrence(s)"));
        assert!(out.content.contains("- foo"));
        assert!(out.content.contains("+ qux"));
        // Empty old_text is rejected, file unchanged.
        assert!(EditFile
            .call(
                json!({"path": "e.txt", "old_text": "", "new_text": "x"}),
                &ctx(&dir)
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn patch_edits_two_files_and_composes_same_file() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "a.txt", "alpha beta");
        write(&dir, "b.txt", "one two one");
        let out = Patch
            .call(
                json!({"edits": [
                    {"path": "a.txt", "old_text": "alpha", "new_text": "ALPHA"},
                    {"path": "a.txt", "old_text": "beta", "new_text": "BETA"},
                    {"path": "b.txt", "old_text": "one", "new_text": "1", "replaceAll": true}
                ]}),
                &ctx(&dir),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "ALPHA BETA"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "1 two 1"
        );
        assert!(out.content.contains("replaced 2 occurrence(s)"));
    }

    #[tokio::test]
    async fn patch_is_all_or_nothing_on_ambiguity_and_bad_shape() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "a.txt", "hello world");
        write(&dir, "b.txt", "hello hello");
        // Second edit is ambiguous without replaceAll: neither file changes.
        assert!(Patch
            .call(
                json!({"edits": [
                    {"path": "a.txt", "old_text": "world", "new_text": "there"},
                    {"path": "b.txt", "old_text": "hello", "new_text": "hi"}
                ]}),
                &ctx(&dir)
            )
            .await
            .is_err());
        // Malformed edit (missing new_text): nothing changes.
        assert!(Patch
            .call(
                json!({"edits": [
                    {"path": "a.txt", "old_text": "world", "new_text": "there"},
                    {"path": "b.txt", "old_text": "hello"}
                ]}),
                &ctx(&dir)
            )
            .await
            .is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "hello world"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "hello hello"
        );
    }

    #[tokio::test]
    async fn grep_finds_nested_and_skips_large_files() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "sub/deep/needle.rs", "fn main() {}\n// needle here\n");
        write(&dir, "sub/other.rs", "nothing\n");
        let big = "needle ".repeat(200_000); // > 1 MiB
        write(&dir, "huge.txt", &big);
        let out = Grep
            .call(json!({"pattern": "needle"}), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(out.content, "sub/deep/needle.rs:2: // needle here");
    }

    #[tokio::test]
    async fn glob_returns_sorted_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "b.rs", "");
        write(&dir, "a.rs", "");
        write(&dir, "sub/c.rs", "");
        write(&dir, ".git/ignored.rs", "");
        let out = GlobSearch
            .call(json!({"pattern": "**/*.rs"}), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(out.content, "a.rs\nb.rs\nsub/c.rs");
    }

    #[tokio::test]
    async fn run_command_success_and_nonzero_is_error() {
        let dir = tempfile::tempdir().unwrap();
        let out = RunCommand
            .call(json!({"command": "echo", "args": ["hello"]}), &ctx(&dir))
            .await
            .unwrap();
        assert!(!out.is_error);
        assert!(out.content.contains("hello"));
        let out = RunCommand
            .call(json!({"command": "false"}), &ctx(&dir))
            .await
            .unwrap();
        assert!(out.is_error);
    }

    fn spill_ctx(dir: &tempfile::TempDir, spill: &tempfile::TempDir) -> ToolContext {
        ToolContext::new(dir.path().to_path_buf())
            .with_spill(SessionId::new(), Some(spill.path().join("spill")))
    }

    #[tokio::test]
    async fn run_command_spills_over_cap_and_read_file_retrieves_it() {
        let dir = tempfile::tempdir().unwrap();
        let spill = tempfile::tempdir().unwrap();
        let mut context = spill_ctx(&dir, &spill);
        context.caps.run_command = 48;
        let out = RunCommand
            .call(
                json!({"command": "sh", "args": ["-c", "for i in $(seq -w 1 50); do echo line-$i; done"]}),
                &context,
            )
            .await
            .unwrap();
        assert!(
            out.content.contains("full output saved to"),
            "got: {}",
            out.content
        );
        assert!(
            out.content.contains("line-01"),
            "head missing: {}",
            out.content
        );
        assert!(
            out.content.contains("line-50"),
            "tail missing: {}",
            out.content
        );
        // Extract the spill path from the marker and read it back.
        let spill_path = out
            .content
            .split("full output saved to ")
            .nth(1)
            .unwrap()
            .split(" (use read_file")
            .next()
            .unwrap()
            .trim();
        let full = std::fs::read_to_string(spill_path).unwrap();
        assert!(full.contains("line-50"));
        assert_eq!(full.lines().count(), 50);
        // read_file on the spill path (absolute, outside workspace)
        // retrieves it once the read cap allows.
        let mut reader = context.clone();
        reader.caps.read = 4096;
        let back = ReadFile
            .call(json!({"path": spill_path}), &reader)
            .await
            .unwrap();
        assert_eq!(back.content, full.trim_end());
        // A non-spill absolute path is still rejected.
        assert!(ReadFile
            .call(json!({"path": "/etc/hostname"}), &reader)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn read_file_spills_and_plain_truncation_without_session() {
        let dir = tempfile::tempdir().unwrap();
        let spill = tempfile::tempdir().unwrap();
        write(&dir, "big.txt", &"0123456789".repeat(20));
        let mut context = spill_ctx(&dir, &spill);
        context.caps.read = 32;
        let out = ReadFile
            .call(json!({"path": "big.txt"}), &context)
            .await
            .unwrap();
        assert!(out.content.contains("full output saved to"));
        let spill_path = out
            .content
            .split("full output saved to ")
            .nth(1)
            .unwrap()
            .split(" (use read_file")
            .next()
            .unwrap()
            .trim();
        assert_eq!(
            std::fs::read_to_string(spill_path).unwrap(),
            "0123456789".repeat(20)
        );
        // Without a session, caps still truncate (no spill).
        let mut plain = ctx(&dir);
        plain.caps.read = 16;
        let out = ReadFile
            .call(json!({"path": "big.txt"}), &plain)
            .await
            .unwrap();
        assert!(out.content.ends_with("[output truncated]"));
        assert!(!out.content.contains("full output saved"));
    }

    #[tokio::test]
    async fn glob_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..20 {
            write(&dir, &format!("file-{i:02}.rs"), "");
        }
        let mut context = ctx(&dir);
        context.caps.glob = 10;
        let out = GlobSearch
            .call(json!({"pattern": "*.rs"}), &context)
            .await
            .unwrap();
        assert!(out.content.contains("[output truncated]"));
    }

    #[test]
    fn spill_budget_evicts_oldest_not_active() {
        let spill = tempfile::tempdir().unwrap();
        let base = spill.path().join("spill");
        let old_id = SessionId::new();
        let active_id = SessionId::new();
        std::fs::create_dir_all(base.join(old_id.to_string())).unwrap();
        std::fs::write(base.join(old_id.to_string()).join("1.txt"), "x".repeat(100)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::create_dir_all(base.join(active_id.to_string())).unwrap();
        std::fs::write(
            base.join(active_id.to_string()).join("1.txt"),
            "y".repeat(100),
        )
        .unwrap();
        enforce_spill_budget(&base, Some(&active_id), 50);
        assert!(!base.join(old_id.to_string()).exists());
        assert!(base.join(active_id.to_string()).exists());
    }

    #[tokio::test]
    async fn run_command_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let mut context = ctx(&dir);
        context.timeout = Duration::from_millis(200);
        let result = RunCommand
            .call(json!({"command": "sleep", "args": ["5"]}), &context)
            .await;
        assert!(matches!(&result, Err(CoreError::Tool(m)) if m.contains("timed out")));
    }

    #[tokio::test]
    async fn run_command_timeout_kills_child() {
        let dir = tempfile::tempdir().unwrap();
        let mut context = ctx(&dir);
        context.timeout = Duration::from_millis(100);
        let result = RunCommand
            .call(
                json!({"command": "sh", "args": ["-c", "sleep 1; touch marker.txt"]}),
                &context,
            )
            .await;
        assert!(matches!(&result, Err(CoreError::Tool(m)) if m.contains("timed out")));
        // Outlive the would-be `sleep 1`: a surviving child would
        // have created the marker.
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(!dir.path().join("marker.txt").exists());
    }

    #[tokio::test]
    async fn glob_rejects_parent_and_absolute_patterns() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "a.rs", "");
        for pattern in ["../secret.txt", "sub/../../secret.txt", "/etc/passwd"] {
            let result = GlobSearch
                .call(json!({"pattern": pattern}), &ctx(&dir))
                .await;
            assert!(
                matches!(&result, Err(CoreError::Tool(m)) if m == "path escapes workspace root"),
                "pattern {pattern:?}: {result:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn glob_and_grep_do_not_follow_symlinks_outside_root() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "needle secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).unwrap();
        let globbed = GlobSearch
            .call(json!({"pattern": "escape/*.txt"}), &ctx(&dir))
            .await
            .unwrap();
        assert!(
            !globbed.content.contains("secret"),
            "glob leaked: {globbed:?}"
        );
        let grepped = Grep
            .call(json!({"pattern": "needle secret"}), &ctx(&dir))
            .await
            .unwrap();
        assert!(
            !grepped.content.contains("secret"),
            "grep leaked: {grepped:?}"
        );
    }

    #[tokio::test]
    async fn path_escapes_rejected_for_read_write_and_cwd() {
        let dir = tempfile::tempdir().unwrap();
        for result in [
            ReadFile
                .call(json!({"path": "../secret.txt"}), &ctx(&dir))
                .await,
            WriteFile
                .call(json!({"path": "../evil.txt", "content": "x"}), &ctx(&dir))
                .await,
            RunCommand
                .call(json!({"command": "true", "cwd": ".."}), &ctx(&dir))
                .await,
            GlobSearch
                .call(json!({"pattern": "../secret.txt"}), &ctx(&dir))
                .await,
        ] {
            assert!(
                matches!(&result, Err(CoreError::Tool(m)) if m == "path escapes workspace root"),
                "unexpected: {result:?}"
            );
        }
    }

    #[test]
    fn registry_specs_cover_all_seven_with_permissions() {
        let mut registry = ToolRegistry::new();
        for tool in [
            Arc::new(ReadFile) as Arc<dyn Tool>,
            Arc::new(WriteFile),
            Arc::new(EditFile),
            Arc::new(Patch),
            Arc::new(Grep),
            Arc::new(GlobSearch),
            Arc::new(RunCommand),
        ] {
            registry.register(tool);
        }
        let specs = registry.specs();
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "read_file",
                "write_file",
                "edit_file",
                "patch",
                "grep",
                "glob",
                "run_command"
            ]
        );
        assert_eq!(
            registry.get("read_file").unwrap().permission(),
            PermissionClass::ReadOnly
        );
        assert_eq!(
            registry.get("write_file").unwrap().permission(),
            PermissionClass::Mutating
        );
        assert_eq!(
            registry.get("edit_file").unwrap().permission(),
            PermissionClass::Mutating
        );
        assert_eq!(
            registry.get("patch").unwrap().permission(),
            PermissionClass::Mutating
        );
        assert_eq!(
            registry.get("grep").unwrap().permission(),
            PermissionClass::ReadOnly
        );
        assert_eq!(
            registry.get("glob").unwrap().permission(),
            PermissionClass::ReadOnly
        );
        assert_eq!(
            registry.get("run_command").unwrap().permission(),
            PermissionClass::Mutating
        );
        assert!(registry.get("nope").is_none());
    }
}
