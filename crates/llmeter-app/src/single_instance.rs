//! Keeps one LLMeter process in charge of the database.
//!
//! Every process that opens the database also runs the collector's watcher
//! and rewrites sync cursors. Two instances (an older build that never quit,
//! a `cargo run`, `llmeter open`) therefore fight over the same rows: each
//! rewrites the cursors in its own parser version, so every source is
//! re-synced again and again and the totals jump up and down. The lock is a
//! Unix domain socket in the data directory: the first process binds it;
//! later processes connect, ask for the window and exit.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Request a second process sends to the resident one.
const SHOW_REQUEST: &str = "show\n";

const SOCKET_FILE: &str = "llmeter.sock";

/// How long a second process waits when it delivers its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) enum Acquire {
    /// This process owns the database and must answer [`Instance::poll`].
    Owner(Instance),
    /// Another process owns the database and has been asked to show its
    /// window; this one should exit.
    AlreadyRunning,
}

pub(crate) struct Instance {
    listener: UnixListener,
    path: PathBuf,
}

impl Instance {
    /// Claims the data directory for this process.
    ///
    /// A socket file left behind by a crashed process is removed; a socket
    /// owned by a live process makes this return [`Acquire::AlreadyRunning`].
    pub(crate) fn acquire(data_dir: &Path) -> io::Result<Acquire> {
        let path = data_dir.join(SOCKET_FILE);
        for _ in 0..2 {
            match UnixListener::bind(&path) {
                Ok(listener) => {
                    listener.set_nonblocking(true)?;
                    return Ok(Acquire::Owner(Self { listener, path }));
                }
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                    if notify_owner(&path) {
                        return Ok(Acquire::AlreadyRunning);
                    }
                    fs::remove_file(&path)?;
                }
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "the socket file could not be reclaimed",
        ))
    }

    /// Answers every pending request from other processes, returning how
    /// many asked for the window. Never blocks.
    pub(crate) fn poll(&self) -> usize {
        let mut requests = 0;
        while let Ok((mut stream, _)) = self.listener.accept() {
            let mut request = String::new();
            let _ = stream.read_to_string(&mut request);
            if request.trim() == SHOW_REQUEST.trim() {
                requests += 1;
            }
        }
        requests
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Delivers a show request to the process owning `path`, if any.
pub(crate) fn notify_owner(path: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(path) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
    stream.write_all(SHOW_REQUEST.as_bytes()).is_ok()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn data_dir() -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "llmeter-single-instance-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn first_process_owns_the_socket_and_later_processes_only_notify_it() {
        let dir = data_dir();
        let owner = match Instance::acquire(&dir).unwrap() {
            Acquire::Owner(instance) => instance,
            Acquire::AlreadyRunning => panic!("nothing else is running"),
        };
        assert!(owner.path.exists());

        assert!(notify_owner(&owner.path));
        assert!(matches!(
            Instance::acquire(&dir).unwrap(),
            Acquire::AlreadyRunning
        ));
        assert_eq!(owner.poll(), 2, "both requests reach the owner");
        assert_eq!(owner.poll(), 0, "polling drains the queue");

        drop(owner);
        assert!(!dir.join(SOCKET_FILE).exists(), "drop removes the socket");
        assert!(matches!(
            Instance::acquire(&dir).unwrap(),
            Acquire::Owner(_)
        ));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn socket_left_behind_by_a_crashed_process_is_reclaimed() {
        let dir = data_dir();
        fs::write(dir.join(SOCKET_FILE), b"stale").unwrap();
        assert!(matches!(
            Instance::acquire(&dir).unwrap(),
            Acquire::Owner(_)
        ));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unrelated_traffic_does_not_count_as_a_request() {
        let dir = data_dir();
        let owner = match Instance::acquire(&dir).unwrap() {
            Acquire::Owner(instance) => instance,
            Acquire::AlreadyRunning => panic!("nothing else is running"),
        };
        let mut stream = UnixStream::connect(&owner.path).unwrap();
        stream.write_all(b"hello").unwrap();
        drop(stream);
        assert_eq!(owner.poll(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }
}
