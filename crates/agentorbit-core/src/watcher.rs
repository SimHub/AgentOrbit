use crate::paths::resolve_path;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// Cross-platform filesystem watcher (FSEvents on macOS, inotify on Linux,
/// ReadDirectoryChangesW on Windows) with symlink resolution, noise filtering,
/// and proper debouncing that never spin-loops.
pub struct OrbitWatcher {
    _watcher: RecommendedWatcher,
    rx: Receiver<notify::Result<Event>>,
    debounce: Duration,
    last_emit: Option<Instant>,
}

/// Filters out read-only access events and noisy SQLite/OS sidecar churn
/// (such as `-shm` shared-memory index files or `.DS_Store`) so AgentOrbit
/// never wakes up on its own read activity or irrelevant filesystem noise.
fn is_relevant_event(event: &Event) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    if event.paths.is_empty() {
        return true;
    }
    event.paths.iter().any(|p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.is_empty() {
            return true;
        }
        let ignored = name == ".DS_Store"
            || name.ends_with("-shm")
            || name.ends_with("-journal")
            || name.ends_with(".tmp")
            || name.ends_with(".lock");
        !ignored
    })
}

impl OrbitWatcher {
    pub fn start(paths: &[PathBuf], debounce: Duration) -> notify::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = tx.send(res);
        })?;

        for path in paths {
            let resolved = resolve_path(path);
            if resolved.exists() {
                let mode = if resolved.is_dir() {
                    RecursiveMode::Recursive
                } else {
                    RecursiveMode::NonRecursive
                };
                let _ = watcher.watch(&resolved, mode);
            }
        }

        Ok(Self {
            _watcher: watcher,
            rx,
            debounce,
            last_emit: None,
        })
    }

    /// Blocks up to `timeout` waiting for a relevant filesystem change,
    /// coalescing bursts and enforcing at least `self.debounce` spacing between
    /// emissions so callers never enter a hot spin loop.
    ///
    /// Returns `true` if a relevant filesystem change occurred, or `false` on timeout.
    pub fn wait_for_change(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;

        loop {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);

            match self.rx.recv_timeout(remaining) {
                Ok(Ok(event)) => {
                    if !is_relevant_event(&event) {
                        continue;
                    }

                    // Enforce minimum spacing since the last emitted refresh.
                    if let Some(prev) = self.last_emit {
                        let elapsed = Instant::now().saturating_duration_since(prev);
                        if elapsed < self.debounce {
                            let wait = (self.debounce - elapsed)
                                .min(deadline.saturating_duration_since(Instant::now()));
                            if !wait.is_zero() {
                                thread::sleep(wait);
                            }
                        }
                    }

                    // Short coalescing settle window to absorb multi-file bursts.
                    let settle = self.debounce.min(Duration::from_millis(150));
                    if !settle.is_zero() {
                        thread::sleep(settle);
                    }

                    // Drain all queued burst events accumulated during the settle window.
                    while self.rx.try_recv().is_ok() {}
                    self.last_emit = Some(Instant::now());
                    return true;
                }
                Ok(Err(_)) => {
                    // Watcher backend error: avoid tight spinning.
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => return false,
                Err(RecvTimeoutError::Disconnected) => {
                    let sleep_left = deadline.saturating_duration_since(Instant::now());
                    if !sleep_left.is_zero() {
                        thread::sleep(sleep_left);
                    }
                    return false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, ModifyKind};

    #[test]
    fn filters_access_and_shm_events() {
        let access_ev = Event::new(EventKind::Access(AccessKind::Any))
            .add_path(PathBuf::from("/tmp/conv.db"));
        assert!(!is_relevant_event(&access_ev));

        let shm_ev = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(PathBuf::from("/tmp/conv.db-shm"));
        assert!(!is_relevant_event(&shm_ev));

        let ds_store_ev = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(PathBuf::from("/tmp/.DS_Store"));
        assert!(!is_relevant_event(&ds_store_ev));

        let wal_ev = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(PathBuf::from("/tmp/conv.db-wal"));
        assert!(is_relevant_event(&wal_ev));

        let jsonl_ev = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(PathBuf::from("/tmp/transcript.jsonl"));
        assert!(is_relevant_event(&jsonl_ev));
    }
}
