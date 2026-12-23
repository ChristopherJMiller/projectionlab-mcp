//! Shared access to the browser session: background startup, retry after a
//! failed start, and prompt shutdown even while startup is in progress.

use crate::browser::BrowserSession;
use anyhow::Result;
use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{watch, Mutex, MutexGuard};
use tracing::{error, info};

/// How long a tool call waits for the browser before giving up.
const READY_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq)]
enum State {
    Idle,
    Starting,
    Ready,
    Failed(String),
    Closed,
}

struct Inner {
    /// Never held while starting up, so shutdown can't be blocked by it.
    slot: Mutex<Option<BrowserSession>>,
    state: watch::Sender<State>,
    startup: StdMutex<Option<tokio::task::JoinHandle<()>>>,
}

#[derive(Clone)]
pub struct BrowserHandle(Arc<Inner>);

impl Default for BrowserHandle {
    fn default() -> Self {
        Self::with(None, State::Idle)
    }
}

impl BrowserHandle {
    fn with(session: Option<BrowserSession>, state: State) -> Self {
        Self(Arc::new(Inner {
            slot: Mutex::new(session),
            state: watch::Sender::new(state),
            startup: StdMutex::new(None),
        }))
    }

    /// Wrap a session that is already running (used by the command-line tools).
    pub fn from_session(session: BrowserSession) -> Self {
        Self::with(Some(session), State::Ready)
    }

    /// Start the browser in the background if it isn't starting or running.
    /// A failed start is retried.
    pub fn start(&self) {
        self.start_with(BrowserSession::new());
    }

    fn start_with(&self, launch: impl Future<Output = Result<BrowserSession>> + Send + 'static) {
        let mut startup = self.0.startup.lock().unwrap_or_else(|e| e.into_inner());
        let begin = self.0.state.send_if_modified(|s| {
            let go = matches!(s, State::Idle | State::Failed(_));
            if go {
                *s = State::Starting;
            }
            go
        });
        if !begin {
            return;
        }
        let this = self.clone();
        *startup = Some(tokio::spawn(async move {
            info!("Starting browser session...");
            let next = match launch.await {
                Ok(session) => {
                    *this.0.slot.lock().await = Some(session);
                    info!("Browser session ready!");
                    State::Ready
                }
                Err(e) => {
                    error!("Failed to start browser session: {:#}", e);
                    State::Failed(format!("{:#}", e))
                }
            };
            this.0.state.send_if_modified(|s| {
                let open = *s != State::Closed;
                if open {
                    *s = next;
                }
                open
            });
        }));
    }

    /// Lock the running session, starting (or restarting) the browser if needed.
    /// On success the guard always holds `Some`.
    pub async fn lock(&self) -> Result<MutexGuard<'_, Option<BrowserSession>>> {
        self.start();
        self.wait_ready(READY_TIMEOUT).await?;
        let guard = self.0.slot.lock().await;
        anyhow::ensure!(guard.is_some(), "The browser session has been shut down");
        Ok(guard)
    }

    async fn wait_ready(&self, timeout: Duration) -> Result<()> {
        let mut rx = self.0.state.subscribe();
        let settled = rx.wait_for(|s| !matches!(s, State::Idle | State::Starting));
        // Clone out of the watch so its lock isn't held any longer than needed.
        let state = tokio::time::timeout(timeout, settled)
            .await
            .map(|r| r.map(|s| s.clone()).unwrap_or(State::Closed));
        match state {
            Err(_) => anyhow::bail!(
                "The browser is still starting after {}s. If a ProjectionLab login window is open, log in there, then try again.",
                timeout.as_secs()
            ),
            Ok(State::Failed(e)) => {
                anyhow::bail!("Browser session failed to start (the next call will retry): {e}")
            }
            Ok(State::Closed) => anyhow::bail!("The browser session has been shut down"),
            Ok(_) => Ok(()),
        }
    }

    /// Shut down for good. A startup in progress is cancelled, which drops the
    /// half-built session and stops its processes.
    pub async fn close(&self) {
        let startup = {
            let mut startup = self.0.startup.lock().unwrap_or_else(|e| e.into_inner());
            self.0.state.send_replace(State::Closed);
            startup.take()
        };
        if let Some(task) = startup {
            task.abort();
            let _ = task.await;
        }
        if let Some(mut session) = self.0.slot.lock().await.take() {
            session.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_start_reports_the_cause_and_can_retry() {
        let h = BrowserHandle::default();
        h.start_with(async { anyhow::bail!("no network") });
        let e = h.wait_ready(Duration::from_secs(5)).await.unwrap_err().to_string();
        assert!(e.contains("no network"), "{e}");
        h.start_with(async { anyhow::bail!("second attempt") });
        let e = h.wait_ready(Duration::from_secs(5)).await.unwrap_err().to_string();
        assert!(e.contains("second attempt"), "{e}");
    }

    #[tokio::test]
    async fn start_is_ignored_while_already_starting() {
        let h = BrowserHandle::default();
        h.start_with(std::future::pending());
        h.start_with(async { anyhow::bail!("should not run") });
        let e = h.wait_ready(Duration::from_millis(50)).await.unwrap_err().to_string();
        assert!(e.contains("still starting"), "{e}");
    }

    #[tokio::test]
    async fn close_cancels_a_startup_in_progress() {
        struct SetOnDrop(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let on_drop = SetOnDrop(dropped.clone());
        let h = BrowserHandle::default();
        h.start_with(async move {
            let _on_drop = on_drop;
            std::future::pending().await
        });
        tokio::time::timeout(Duration::from_secs(5), h.close()).await.expect("close must not hang");
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst), "startup was not cancelled");
        // Nothing may start after close.
        h.start_with(async { anyhow::bail!("should not run") });
        let e = h.wait_ready(Duration::from_secs(5)).await.unwrap_err().to_string();
        assert!(e.contains("shut down"), "{e}");
    }
}
