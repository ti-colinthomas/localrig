//! Config directory resolution. See issue #11.

use std::path::PathBuf;
#[cfg(test)]
use std::sync::Mutex;

/// Serializes tests that mutate process-global env vars
/// (`LOCALRIG_HOME` / `HOME`).
#[cfg(test)]
pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());

/// `$LOCALRIG_HOME` when set and non-empty, else `~/.localrig`.
pub fn home() -> PathBuf {
    if let Ok(value) = std::env::var("LOCALRIG_HOME") {
        if !value.trim().is_empty() {
            return PathBuf::from(value);
        }
    }
    dirs::home_dir()
        .map(|h| h.join(".localrig"))
        .unwrap_or_else(|| PathBuf::from(".localrig"))
}

/// `<home>/config.toml`.
pub fn config_path() -> PathBuf {
    home().join("config.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restore(var: &str, saved: Option<String>) {
        match saved {
            Some(v) => std::env::set_var(var, v),
            None => std::env::remove_var(var),
        }
    }

    #[test]
    fn home_honors_localrig_home() {
        let _guard = ENV_LOCK.lock().unwrap();
        let saved = std::env::var("LOCALRIG_HOME").ok();
        std::env::set_var("LOCALRIG_HOME", "/tmp/somewhere-else");
        assert_eq!(home(), PathBuf::from("/tmp/somewhere-else"));
        restore("LOCALRIG_HOME", saved);
    }

    #[test]
    fn home_falls_back_to_home_dot_localrig() {
        let _guard = ENV_LOCK.lock().unwrap();
        let saved_lr = std::env::var("LOCALRIG_HOME").ok();
        let saved_home = std::env::var("HOME").ok();
        std::env::remove_var("LOCALRIG_HOME");
        std::env::set_var("HOME", "/home/tester");
        assert_eq!(home(), PathBuf::from("/home/tester/.localrig"));
        assert_eq!(
            config_path(),
            PathBuf::from("/home/tester/.localrig/config.toml")
        );
        restore("LOCALRIG_HOME", saved_lr);
        restore("HOME", saved_home);
    }

    #[test]
    fn empty_localrig_home_falls_back() {
        let _guard = ENV_LOCK.lock().unwrap();
        let saved_lr = std::env::var("LOCALRIG_HOME").ok();
        let saved_home = std::env::var("HOME").ok();
        std::env::set_var("LOCALRIG_HOME", "  ");
        std::env::set_var("HOME", "/home/tester");
        assert_eq!(home(), PathBuf::from("/home/tester/.localrig"));
        restore("LOCALRIG_HOME", saved_lr);
        restore("HOME", saved_home);
    }
}
