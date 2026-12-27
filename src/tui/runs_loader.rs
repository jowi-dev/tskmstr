//! Loads `tm runs watch`'s cards on a background thread (GitHub issue #290).
//!
//! The watch reloads its cards every other tick. On the event-loop thread
//! a slow load blocked every key press until it finished. [`RunsLoader`]
//! runs the load on its own thread instead: the loop sends a request and
//! goes back to reading keys, then picks up finished loads each iteration
//! with [`RunsLoader::drain`].
//!
//! The worker builds its load function on its own thread from a
//! [`RunsLoadBuilder`], so the store connection it uses never has to be
//! `Send`.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use crate::tui::app::RunCard;

/// The result of one load: the cards, or the error to show.
pub type RunsLoad = Result<Vec<RunCard>, String>;

/// One load, run on the worker thread each time the loop asks.
pub type RunsLoadFn = Box<dyn FnMut() -> RunsLoad>;

/// Builds the worker's [`RunsLoadFn`] on the worker thread.
pub type RunsLoadBuilder = Box<dyn FnOnce() -> RunsLoadFn + Send>;

/// A handle to the watch's background load thread. The thread exits when
/// the handle is dropped.
pub struct RunsLoader {
    requests: Sender<()>,
    results: Receiver<RunsLoad>,
}

impl RunsLoader {
    /// Start the worker thread, which first builds its load function with
    /// `build`.
    pub fn spawn(build: RunsLoadBuilder) -> Self {
        let (requests, request_rx) = mpsc::channel();
        let (result_tx, results) = mpsc::channel();
        thread::spawn(move || run(build, request_rx, result_tx));
        Self { requests, results }
    }

    /// A loader that opens its own connection to the run store at
    /// `db_path` and loads with [`crate::tui::event::load_run_cards`]. When
    /// the store will not open, every load reports that error.
    pub fn for_store(db_path: PathBuf) -> Self {
        Self::spawn(Box::new(move || {
            match crate::runs::RunStore::open(&db_path) {
                Ok(store) => Box::new(move || crate::tui::event::load_run_cards(&store)),
                Err(err) => {
                    let err = err.to_string();
                    Box::new(move || Err(err.clone()))
                }
            }
        }))
    }

    /// Ask for a fresh load without waiting for it. Requests that arrive
    /// while a load runs collapse into one more load after it, so a slow
    /// load never builds a backlog.
    pub fn request(&self) {
        let _ = self.requests.send(());
    }

    /// Every load finished since the last call, oldest first, without
    /// blocking. Call once per event-loop iteration.
    pub fn drain(&self) -> Vec<RunsLoad> {
        self.results.try_iter().collect()
    }
}

/// The worker loop: wait for a request, drop any queued behind it, load,
/// send the result. Stops when either channel's other end is gone.
fn run(build: RunsLoadBuilder, requests: Receiver<()>, results: Sender<RunsLoad>) {
    let mut load = build();
    while requests.recv().is_ok() {
        while requests.try_recv().is_ok() {}
        if results.send(load()).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(5);

    /// A loader whose every load says it started on the returned receiver,
    /// then blocks until the test sends on the returned sender, standing in
    /// for a slow load. Each load returns no cards.
    fn gated_loader() -> (RunsLoader, Receiver<()>, Sender<()>) {
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let loader = RunsLoader::spawn(Box::new(move || {
            Box::new(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Ok(Vec::new())
            })
        }));
        (loader, entered, release)
    }

    /// Drain `loader` until `count` loads have arrived, failing after
    /// [`WAIT`].
    fn wait_for(loader: &RunsLoader, count: usize) -> Vec<RunsLoad> {
        let deadline = Instant::now() + WAIT;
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

    #[test]
    fn request_returns_while_the_load_is_still_running() {
        let (loader, entered, release) = gated_loader();

        loader.request();
        entered.recv_timeout(WAIT).expect("the load should start");

        assert!(loader.drain().is_empty(), "the load is still blocked");
        release.send(()).unwrap();
        assert_eq!(wait_for(&loader, 1), vec![Ok(Vec::new())]);
    }

    #[test]
    fn requests_made_during_a_load_collapse_into_one_more_load() {
        let (loader, entered, release) = gated_loader();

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
    fn a_store_loader_reads_the_store_at_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runs.db");
        let store = crate::runs::RunStore::open(&path).unwrap();
        store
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
        let loader = RunsLoader::for_store(path);

        loader.request();
        let loads = wait_for(&loader, 1);

        let cards = loads[0].as_ref().expect("the load should succeed");
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].ticket, "GH-1");
    }

    #[test]
    fn a_store_that_will_not_open_reports_the_error_for_each_request() {
        // A directory is not a database file, so opening it fails.
        let dir = tempfile::tempdir().unwrap();
        let loader = RunsLoader::for_store(dir.path().to_path_buf());

        loader.request();
        let loads = wait_for(&loader, 1);

        assert!(loads[0].is_err(), "got {:?}", loads[0]);
    }
}
