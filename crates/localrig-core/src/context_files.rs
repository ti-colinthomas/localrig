//! System prompt and repo instruction-file discovery. See issue #37.
//!
//! Discovery walks from the workspace root up to the repo root
//! (the first ancestor containing a `.git` entry, or the filesystem
//! root when there is none), taking one file per depth —
//! `AGENTS.md` preferred over `CLAUDE.md` — plus the user-level
//! `~/.localrig/AGENTS.md`. Files are returned shallowest first so
//! deeper (nearest) files come last and win on conflict. A
//! candidate whose canonical path escapes the workspace root
//! (symlink) is skipped, and the total injected bytes are capped
//! at [`MAX_INSTRUCTION_BYTES`], keeping nearest files first when
//! the cap bites.

use crate::paths;
use std::path::{Path, PathBuf};

/// Cap on total bytes injected from instruction files.
pub const MAX_INSTRUCTION_BYTES: usize = 32 * 1024;

/// Base system prompt used when no `[system]` override is configured.
pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are a coding assistant running locally on the user's machine. \
Use the available tools to read and edit files in the workspace; \
prefer `grep`/`glob` to locate code and `edit_file`/`patch` for \
small changes over rewriting whole files. Paths are resolved \
against the workspace root and must stay inside it. Run commands \
with `run_command` (no shell) and verify your work before \
finishing. Do not claim a change is done until you have seen the \
result. Keep answers concise and concrete.";

/// One discovered instruction file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionFile {
    /// Path as found (under the workspace or the user home).
    pub path: PathBuf,
    pub content: String,
}

/// Repo root for `start`: nearest ancestor (including `start`)
/// containing a `.git` entry, else `start` itself.
fn repo_root(start: &Path) -> PathBuf {
    let mut dir = start;
    loop {
        if dir.join(".git").exists() {
            return dir.to_path_buf();
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => return start.to_path_buf(),
        }
    }
}

/// Read `path` if it is a regular file whose canonical path stays
/// inside `canonical_root` (the symlink-escape check).
fn read_inside(path: &Path, canonical_root: &Path) -> Option<String> {
    let canon = std::fs::canonicalize(path).ok()?;
    if !canon.starts_with(canonical_root) {
        return None;
    }
    std::fs::read_to_string(&canon).ok()
}

/// Discover instruction files for a session rooted at `workspace`.
/// Returns files shallowest-first; an empty vec means "only the
/// base prompt" and is not an error.
pub fn discover(workspace: &Path) -> Vec<InstructionFile> {
    let Ok(canonical_root) = workspace.canonicalize() else {
        return Vec::new();
    };
    let root = repo_root(&canonical_root);
    // Depths from the repo root down to the workspace, shallow first.
    let mut depths: Vec<PathBuf> = Vec::new();
    let mut dir: &Path = &canonical_root;
    loop {
        depths.push(dir.to_path_buf());
        if dir == root.as_path() || dir.parent().is_none() {
            break;
        }
        dir = dir.parent().unwrap();
    }
    depths.reverse();
    let mut found: Vec<(PathBuf, String)> = Vec::new();
    // User-level file is the shallowest layer.
    if let Some(content) = read_inside(
        &paths::home().join("AGENTS.md"),
        &paths::home()
            .canonicalize()
            .unwrap_or_else(|_| paths::home()),
    ) {
        found.push((paths::home().join("AGENTS.md"), content));
    }
    for depth in &depths {
        for name in ["AGENTS.md", "CLAUDE.md"] {
            let candidate = depth.join(name);
            // Containment is against the repo root (an ancestor of
            // the workspace): shallow files live above the cwd,
            // but a symlink must not point outside the repo.
            if let Some(content) = read_inside(&candidate, &root) {
                found.push((candidate, content));
                break; // one per depth
            }
        }
    }
    // Cap: keep nearest files when over budget, then restore
    // shallowest-first order for the prompt.
    let mut kept: Vec<(PathBuf, String)> = Vec::new();
    let mut used = 0usize;
    for (path, content) in found.into_iter().rev() {
        if used.saturating_add(content.len()) <= MAX_INSTRUCTION_BYTES {
            used += content.len();
            kept.push((path, content));
        }
    }
    kept.reverse();
    kept.into_iter()
        .map(|(path, content)| InstructionFile { path, content })
        .collect()
}

/// Build the system message content: base prompt, then one
/// `## Instructions from <path>` section per discovered file.
pub fn build_system_prompt(base: &str, files: &[InstructionFile]) -> String {
    let mut prompt = base.to_string();
    for file in files {
        prompt.push_str(&format!(
            "\n\n## Instructions from {}\n\n{}",
            file.path.display(),
            file.content.trim_end()
        ));
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::ENV_LOCK;

    fn write(dir: &tempfile::TempDir, rel: &str, content: &str) {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn with_home<T>(dir: &tempfile::TempDir, f: impl FnOnce() -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    fn no_instruction_files_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let found = with_home(&home, || discover(dir.path()));
        assert!(found.is_empty());
        assert_eq!(
            build_system_prompt(DEFAULT_SYSTEM_PROMPT, &found),
            DEFAULT_SYSTEM_PROMPT
        );
    }

    #[test]
    fn one_per_depth_nearest_last_and_agents_preferred() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write(&dir, ".git/HEAD", "");
        write(&dir, "AGENTS.md", "root agents");
        write(&dir, "CLAUDE.md", "root claude (ignored)");
        write(&dir, "sub/CLAUDE.md", "sub claude");
        write(&dir, "sub/deep/AGENTS.md", "deep agents");
        let found = with_home(&home, || discover(&dir.path().join("sub/deep")));
        let contents: Vec<&str> = found.iter().map(|f| f.content.as_str()).collect();
        assert_eq!(contents, ["root agents", "sub claude", "deep agents"]);
    }

    #[test]
    fn stops_at_repo_root_and_includes_user_file_first() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write(&dir, "sub/.git/HEAD", "");
        write(&dir, "AGENTS.md", "above repo root (ignored)");
        write(&dir, "sub/AGENTS.md", "in repo");
        let found = with_home(&home, || {
            std::fs::write(home.path().join("AGENTS.md"), "user level").unwrap();
            discover(&dir.path().join("sub"))
        });
        let contents: Vec<&str> = found.iter().map(|f| f.content.as_str()).collect();
        assert_eq!(contents, ["user level", "in repo"]);
    }

    #[test]
    fn byte_cap_keeps_nearest() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write(&dir, ".git/HEAD", "");
        write(&dir, "AGENTS.md", &"s".repeat(MAX_INSTRUCTION_BYTES));
        write(&dir, "sub/AGENTS.md", "nearest wins");
        let found = with_home(&home, || discover(&dir.path().join("sub")));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].content, "nearest wins");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escaping_workspace_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("AGENTS.md"), "secret").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("AGENTS.md"),
            dir.path().join("AGENTS.md"),
        )
        .unwrap();
        let found = with_home(&home, || discover(dir.path()));
        assert!(found.is_empty(), "symlink escape leaked: {found:?}");
    }
}
