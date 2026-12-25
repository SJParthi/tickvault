//! The web API's own thread, at a lower OS priority than everything that
//! captures or stores prices (2026-12-24).
//!
//! The API used to run as a task on the main runtime, so a request flood
//! shared worker threads with the database writers and every boot task: a
//! handler that ran long held a worker, and the operating system saw one
//! runtime at one priority. It now has one worker thread of its own, at nice
//! [`API_THREAD_NICE`]. When the writers and the API want the same core, the
//! kernel gives the API about a tenth of the writers' share.
//!
//! The thread inherits its creator's core set, so with the background core
//! pinned it stays off the socket readers' and the frame drain's core.
//!
//! Limits: it shares a core with the writers on the two-core server; a lower
//! priority bounds what a flood takes, it does not make it free. The trading
//! buttons go through the same thread, so a flood can delay one of them.
//!
//! Failure: with no second runtime the API runs on the caller's, as before,
//! with one coded `warn!`. Cold: one thread and one runtime per process,
//! nothing per tick.

use std::future::Future;
use std::sync::OnceLock;

use tickvault_common::error_code::ErrorCode;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;
use tracing::warn;

/// Name of the API's threads, for `top -H` and `perf`.
pub const API_THREAD_NAME: &str = "tv-api";

/// The API threads' nice value. The rest of the app runs at 0; higher yields.
pub const API_THREAD_NICE: i32 = 10;

/// Held for the life of the process: dropping a runtime inside async code
/// panics. `None` when it could not be built.
static API_RUNTIME: OnceLock<Option<Runtime>> = OnceLock::new();

/// Puts the calling thread at [`API_THREAD_NICE`]. Raising the nice value
/// needs no privilege. Linux only, where the call is per thread; elsewhere it
/// would lower the whole process, so nothing is done.
///
/// # Errors
/// The kernel refused the call.
pub fn lower_this_thread_priority() -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    rustix::process::setpriority_process(None, API_THREAD_NICE)?;
    Ok(())
}

/// One worker thread, every thread of the runtime at [`API_THREAD_NICE`].
fn build_api_runtime() -> std::io::Result<Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name(API_THREAD_NAME)
        .on_thread_start(|| {
            if let Err(err) = lower_this_thread_priority() {
                warn!(
                    code = ErrorCode::HotPath03ReaderPinNotApplied.code_str(),
                    source = "api_thread_priority_refused",
                    %err,
                    "a web API thread runs at normal priority"
                );
            }
        })
        .enable_all()
        .build()
}

/// The API runtime, built on first use.
fn api_runtime() -> Option<&'static Runtime> {
    API_RUNTIME
        .get_or_init(|| match build_api_runtime() {
            Ok(runtime) => Some(runtime),
            Err(err) => {
                warn!(
                    code = ErrorCode::HotPath03ReaderPinNotApplied.code_str(),
                    source = "api_runtime_refused",
                    %err,
                    "the web API shares the main runtime: its own could not be built"
                );
                None
            }
        })
        .as_ref()
}

/// Runs `serve` on the API runtime with `listener` moved onto it, or on the
/// caller's runtime when there is none.
///
/// # Errors
/// The bound socket could not be moved to the other runtime.
pub fn spawn_api_server<F, Fut>(listener: TcpListener, serve: F) -> std::io::Result<JoinHandle<()>>
where
    F: FnOnce(TcpListener) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let Some(runtime) = api_runtime() else {
        return Ok(tokio::spawn(serve(listener)));
    };
    // A tokio socket belongs to the runtime it was registered on.
    let socket = listener.into_std()?;
    let _on_api_runtime = runtime.enter();
    Ok(runtime.spawn(serve(TcpListener::from_std(socket)?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn test_spawn_api_server_answers_from_its_own_low_priority_thread() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = spawn_api_server(listener, |listener| async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let name = std::thread::current().name().unwrap_or("").to_string();
            #[cfg(target_os = "linux")]
            let nice = rustix::process::getpriority_process(None).unwrap();
            #[cfg(not(target_os = "linux"))]
            let nice = API_THREAD_NICE;
            stream
                .write_all(format!("{name} {nice}").as_bytes())
                .await
                .unwrap();
        })
        .unwrap();
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut said = String::new();
        client.read_to_string(&mut said).await.unwrap();
        server.await.unwrap();
        assert_eq!(said, format!("{API_THREAD_NAME} {API_THREAD_NICE}"));
    }

    /// Only the calling thread moves: the threads that write prices keep the
    /// priority they had.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_lower_this_thread_priority_leaves_other_threads_alone() {
        let nice = || rustix::process::getpriority_process(None).unwrap();
        let before = nice();
        let lowered = std::thread::spawn(move || {
            lower_this_thread_priority().unwrap();
            nice()
        })
        .join()
        .unwrap();
        assert_eq!(lowered, API_THREAD_NICE);
        assert_eq!(nice(), before);
    }
}
