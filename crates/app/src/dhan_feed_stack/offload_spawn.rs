//! Small RAII + spawner helpers shared by `LiveIngest::spawn_offload_writer_with`
//! and `DepthIngest::spawn_offload_writer_with` so both offload threads spawn
//! via `.name(...).spawn(...)?` BEFORE any writer split, and a failed rescue
//! spawn unwinds and joins the already-parked primary writer thread cleanly.

/// Thin builder-shaped adapter around an injectable thread-spawn function.
///
/// Production passes `|name, task| std::thread::Builder::new().name(name).spawn(task)`;
/// unit tests inject a closure that simulates `EAGAIN` on the primary or rescue
/// thread spawn while keeping the production `.name(...).spawn(...)?` shape
/// intact for wiring guards.
pub(super) struct OffloadThreadSpawner<S> {
    spawn_fn: S,
    name: String,
}

impl<S> OffloadThreadSpawner<S>
where
    S: FnMut(
        String,
        Box<dyn FnOnce() + Send + 'static>,
    ) -> std::io::Result<std::thread::JoinHandle<()>>,
{
    pub(super) fn new(spawn_fn: S) -> Self {
        Self {
            spawn_fn,
            name: String::new(),
        }
    }

    pub(super) fn name(&mut self, name: String) -> &mut Self {
        self.name = name;
        self
    }

    pub(super) fn spawn<F>(&mut self, f: F) -> std::io::Result<std::thread::JoinHandle<()>>
    where
        F: FnOnce() + Send + 'static,
    {
        let name = std::mem::take(&mut self.name);
        (self.spawn_fn)(name, Box::new(f))
    }
}

/// RAII rollback guard for a parked primary writer thread.
///
/// If spawning the sibling rescue thread fails via `?`, dropping this guard
/// drops `sink_tx` first (waking the parked primary writer from `sink_rx.recv()`
/// so it exits immediately) and joins its handle so ZERO thread outlives the
/// failed spawn. Once both threads exist, [`Self::handoff`] disarms the guard
/// and hands the split sink + queue to the primary writer thread.
pub(super) struct ParkedWriterRollback<T> {
    state: Option<(std::sync::mpsc::SyncSender<T>, std::thread::JoinHandle<()>)>,
    label: &'static str,
}

impl<T> ParkedWriterRollback<T> {
    pub(super) fn new(
        sink_tx: std::sync::mpsc::SyncSender<T>,
        handle: std::thread::JoinHandle<()>,
        label: &'static str,
    ) -> Self {
        Self {
            state: Some((sink_tx, handle)),
            label,
        }
    }

    /// Disarms rollback, sends `payload` to the parked primary writer thread,
    /// and returns `(send_ok, writer_handle)`.
    pub(super) fn handoff(mut self, payload: T) -> (bool, Option<std::thread::JoinHandle<()>>) {
        let Some((sink_tx, handle)) = self.state.take() else {
            return (false, None);
        };
        (sink_tx.send(payload).is_ok(), Some(handle))
    }
}

impl<T> Drop for ParkedWriterRollback<T> {
    fn drop(&mut self) {
        if let Some((sink_tx, handle)) = self.state.take() {
            drop(sink_tx);
            if handle.join().is_err() {
                tracing::debug!(
                    writer = self.label,
                    "parked writer thread panicked during rescue-spawn rollback"
                );
            }
        }
    }
}
