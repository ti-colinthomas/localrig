//! PTY sessions on `portable-pty`: one child process on a PTY
//! pair, output forwarded to the caller over a channel. No
//! server/UI code — the WebSocket bridge in a later issue is a
//! dumb pipe over [`PtySession`]. See issue #15.

use crate::{CoreError, CoreResult};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::path::Path;
use std::thread::JoinHandle;
#[cfg(test)]
use std::time::Duration;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

pub struct PtySession {
    writer: Box<dyn Write + Send>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    rx: UnboundedReceiver<Vec<u8>>,
    _reader_thread: JoinHandle<()>,
}

impl PtySession {
    pub fn spawn(cmd: &str, args: &[&str], cwd: &Path, rows: u16, cols: u16) -> CoreResult<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| CoreError::Pty(e.to_string()))?;
        let mut command = CommandBuilder::new(cmd);
        command.args(args.iter().copied());
        command.cwd(cwd);
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|e| CoreError::Pty(e.to_string()))?;
        drop(pair.slave);
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| CoreError::Pty(e.to_string()))?;
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| CoreError::Pty(e.to_string()))?;
        let (tx, rx) = unbounded_channel::<Vec<u8>>();
        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            writer,
            master: pair.master,
            child,
            rx,
            _reader_thread: reader_thread,
        })
    }

    pub fn write(&mut self, bytes: &[u8]) -> CoreResult<()> {
        self.writer.write_all(bytes).map_err(CoreError::Io)?;
        self.writer.flush().map_err(CoreError::Io)
    }

    pub fn resize(&self, rows: u16, cols: u16) -> CoreResult<()> {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| CoreError::Pty(e.to_string()))
    }

    pub fn kill(&mut self) -> CoreResult<()> {
        // portable-pty's child is a session leader (setsid), so its
        // pid is its process-group id: kill the whole group, not
        // just the shell, or grandchildren survive the terminal.
        #[cfg(unix)]
        {
            if let Some(pid) = self.child.process_id() {
                let result = unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
                if result == 0 {
                    return Ok(());
                }
            }
        }
        self.child.kill().map_err(|e| CoreError::Pty(e.to_string()))
    }

    /// Non-blocking exit check: `Some(status)` once the child has
    /// exited. Lets callers stop polling instead of waiting for
    /// the client to disconnect.
    pub fn try_wait(&mut self) -> Option<portable_pty::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Non-blocking drain of one output chunk, if any is pending.
    pub fn try_recv(&mut self) -> Option<Vec<u8>> {
        self.rx.try_recv().ok()
    }

    /// Block until the child exits.
    pub fn wait(&mut self) -> CoreResult<portable_pty::ExitStatus> {
        self.child.wait().map_err(|e| CoreError::Pty(e.to_string()))
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // Kill the process group so a dropped session (client
        // disconnect, handler exit) never leaks the shell or its
        // children, then reap the child: without `wait` it lingers
        // as a zombie until some caller happens to reap it. SIGKILL
        // is uncatchable, so this returns promptly. Fields drop
        // right after this impl: closing the master end unblocks
        // the reader thread, which then exits instead of parking
        // forever.
        let _ = self.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cat_echoes_input_and_resize_and_kill_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = PtySession::spawn("cat", &[], dir.path(), 24, 80).unwrap();
        session.write(b"hello\n").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut received = Vec::new();
        while std::time::Instant::now() < deadline && !received.windows(5).any(|w| w == b"hello") {
            match session.try_recv() {
                Some(chunk) => received.extend_from_slice(&chunk),
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(
            received.windows(5).any(|w| w == b"hello"),
            "expected 'hello' in output, got {received:?}"
        );
        session.resize(40, 100).unwrap();
        session.kill().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dropping_session_kills_the_child() {
        let dir = tempfile::tempdir().unwrap();
        let pid = {
            let session = PtySession::spawn("sleep", &["30"], dir.path(), 24, 80).unwrap();
            let pid = session.child.process_id().unwrap();
            assert_eq!(unsafe { libc::kill(pid as libc::pid_t, 0) }, 0);
            drop(session);
            pid
        };
        // The child is a zombie at worst until reaped; poll briefly
        // for it to disappear entirely.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("child {pid} still alive after PtySession drop");
    }

    #[test]
    fn missing_binary_is_pty_error_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let result = PtySession::spawn("localrig-definitely-missing-xyz", &[], dir.path(), 24, 80);
        assert!(matches!(result, Err(CoreError::Pty(_))));
    }
}
