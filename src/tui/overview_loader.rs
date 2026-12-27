//! Loads `tm overview`'s rows on a background thread (GitHub issue #291).
//!
//! A refresh reads the run store, asks `thatch` which running lanes wait on
//! a chat reply (about a tenth of a second per `thatch` call, one roster
//! call plus two per lane), and may run `git` to find a worktree's repo
//! root. On the event-loop thread that blocked every key press until the
//! refresh finished. [`OverviewLoader`] runs the same load on its own
//! thread instead: the loop sends a request and goes back to reading keys,
//! then picks up finished loads each iteration with
//! [`OverviewLoader::drain`].
//!
//! The worker owns its own store connection, `thatch` runner and repo-root
//! cache, built on the worker thread by an [`OverviewSourceBuilder`], so
//! none of them has to be `Send`.

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use crate::runs::overview::OverviewRow;
use crate::tui::event::RepoRootCache;

/// What one overview load needs, owned by the worker thread.
pub struct OverviewSource {
    /// The worker's own connection to the run store.
    pub store: crate::runs::RunStore,
    /// Asks `thatch` which running lanes wait on a chat reply.
    pub thatch: Box<dyn crate::work::thatch_chat::ThatchRunner>,
    /// Resolves a row's repo root from its worktree.
    pub repo_roots: RepoRootCache,
}

/// Builds the worker's [`OverviewSource`] on the worker thread. An `Err`
/// (the run store would not open) is reported for every load request.
pub type OverviewSourceBuilder = Box<dyn FnOnce() -> Result<OverviewSource, String> + Send>;

/// The result of one overview load: the rows, or the error to show.
pub type OverviewLoad = Result<Vec<OverviewRow>, String>;

/// A handle to the overview's background load thread. The thread exits
/// when the handle is dropped.
pub struct OverviewLoader {
    requests: Sender<()>,
    results: Receiver<OverviewLoad>,
}

impl OverviewLoader {
    /// Start the worker thread, which first builds its source with `build`.
    pub fn spawn(build: OverviewSourceBuilder) -> Self {
        let (requests, request_rx) = mpsc::channel();
        let (result_tx, results) = mpsc::channel();
        thread::spawn(move || run(build, request_rx, result_tx));
        Self { requests, results }
    }

    /// Ask for a fresh load without waiting for it. Requests that arrive
    /// while a load runs collapse into one more load after it, so a slow
    /// load never builds a backlog.
    pub fn request(&self) {
        let _ = self.requests.send(());
    }

    /// Every load finished since the last call, oldest first, without
    /// blocking. Call once per event-loop iteration.
    pub fn drain(&self) -> Vec<OverviewLoad> {
        self.results.try_iter().collect()
    }
}

/// The worker loop: wait for a request, drop any queued behind it, load,
/// send the result. Stops when either channel's other end is gone.
fn run(build: OverviewSourceBuilder, requests: Receiver<()>, results: Sender<OverviewLoad>) {
    let source = build();
    while requests.recv().is_ok() {
        while requests.try_recv().is_ok() {}
        let load = match &source {
            Ok(source) => crate::tui::event::load_overview_rows(
                &source.store,
                source.thatch.as_ref(),
                &source.repo_roots,
            ),
            Err(err) => Err(err.clone()),
        };
        if results.send(load).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::thatch_chat::{ThatchError, ThatchRunner};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// A [`ThatchRunner`] whose every call says it started on `entered`,
    /// then blocks until the test sends on `release`, standing in for a
    /// slow `thatch`. It prints nothing, so a load makes exactly one call
    /// (the roster lookup).
    struct GatedThatch {
        entered: Sender<()>,
        release: Mutex<Receiver<()>>,
    }

    impl ThatchRunner for GatedThatch {
        fn available(&self) -> bool {
            true
        }

        fn run(&self, _args: &[String]) -> Result<String, ThatchError> {
            let _ = self.entered.send(());
            let _ = self.release.lock().unwrap().recv();
            Ok(String::new())
        }
    }

    /// A store holding one running lane with a chat session, so a load
    /// asks `thatch` about it.
    fn store_with_running_lane(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("runs.db");
        let store = crate::runs::RunStore::open(&path).unwrap();
        let id = store
            .start_run(&crate::runs::StartRun {
                scope: "github:a/b".to_string(),
                ticket: "GH-1".to_string(),
                lane: "backend".to_string(),
                worktree: "/tmp/wt".to_string(),
                branch: None,
                pid: None,
                kind: "lane".to_string(),
                log_path: None,
            })
            .unwrap();
        store.update_session_id(id, "sess-1").unwrap();
        path
    }

    /// A loader over the store at `path` whose `thatch` is gated; returns
    /// the loader, the "call started" receiver, and the release sender.
    fn gated_loader(path: std::path::PathBuf) -> (OverviewLoader, Receiver<()>, Sender<()>) {
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let loader = OverviewLoader::spawn(Box::new(move || {
            Ok(OverviewSource {
                store: crate::runs::RunStore::open(&path).map_err(|e| e.to_string())?,
                thatch: Box::new(GatedThatch {
                    entered: entered_tx,
                    release: Mutex::new(release_rx),
                }),
                repo_roots: RepoRootCache::new(Box::new(|_| None)),
            })
        }));
        (loader, entered, release)
    }

    /// Drain `loader` until `count` loads have arrived, failing after 5s.
    fn wait_for(loader: &OverviewLoader, count: usize) -> Vec<OverviewLoad> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut loads = Vec::new();
        while loads.len() < count {
            assert!(
                Instant::now() < deadline,
                "only {} loads arrived",
                loads.len()
            );
            loads.extend(loader.drain());
            thread::sleep(Duration::from_millis(5));
        }
        loads
    }

    const WAIT: Duration = Duration::from_secs(5);

    #[test]
    fn request_returns_while_the_load_is_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let (loader, entered, release) = gated_loader(store_with_running_lane(dir.path()));

        loader.request();
        entered.recv_timeout(WAIT).expect("the load should start");

        assert!(loader.drain().is_empty(), "the load is still blocked");
        release.send(()).unwrap();
        let loads = wait_for(&loader, 1);
        let rows = loads[0].as_ref().expect("the load should succeed");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key.ticket, "GH-1");
    }

    #[test]
    fn requests_made_during_a_load_collapse_into_one_more_load() {
        let dir = tempfile::tempdir().unwrap();
        let (loader, entered, release) = gated_loader(store_with_running_lane(dir.path()));

        loader.request();
        entered
            .recv_timeout(WAIT)
            .expect("the first load should start");
        loader.request();
        loader.request();
        loader.request();
        release.send(()).unwrap();
        entered
            .recv_timeout(WAIT)
            .expect("one more load should start");
        release.send(()).unwrap();

        assert_eq!(wait_for(&loader, 2).len(), 2);
        thread::sleep(Duration::from_millis(50));
        assert!(
            entered.try_recv().is_err(),
            "the queued requests should have run as a single load"
        );
        assert!(loader.drain().is_empty());
    }

    #[test]
    fn a_source_that_fails_to_build_reports_the_error_for_each_request() {
        let loader = OverviewLoader::spawn(Box::new(|| Err("cannot open runs.db".to_string())));

        loader.request();
        let loads = wait_for(&loader, 1);

        assert_eq!(loads[0], Err("cannot open runs.db".to_string()));
    }
}
