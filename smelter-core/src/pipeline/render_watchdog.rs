use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

/// Detects a render thread that stopped making progress, e.g. because the GPU driver never
/// finished submitted work.
///
/// A stuck render thread holds the renderer lock, so every other thread that needs the renderer or
/// the pipeline blocks too. There is no way to interrupt a thread that waits inside the driver, so
/// `on_timeout` is expected to terminate the process.
pub(super) struct RenderWatchdog {
    started_at: Arc<Mutex<Option<Instant>>>,
}

impl RenderWatchdog {
    /// The watchdog thread stops after `RenderWatchdog` is dropped or `on_timeout` is called.
    pub fn spawn(timeout: Duration, on_timeout: impl FnOnce() + Send + 'static) -> Self {
        let started_at = Arc::new(Mutex::new(None::<Instant>));
        let weak = Arc::downgrade(&started_at);
        let check_interval = (timeout / 10).clamp(Duration::from_millis(1), Duration::from_secs(1));

        thread::Builder::new()
            .name("Render watchdog".to_string())
            .spawn(move || {
                while let Some(started_at) = weak.upgrade() {
                    let started_at = *started_at.lock().unwrap();
                    if started_at.is_some_and(|started_at| started_at.elapsed() > timeout) {
                        on_timeout();
                        return;
                    }
                    thread::sleep(check_interval);
                }
            })
            .unwrap();

        Self { started_at }
    }

    /// Work is measured until the returned guard is dropped.
    pub fn watch(&self) -> RenderWatchdogGuard<'_> {
        *self.started_at.lock().unwrap() = Some(Instant::now());
        RenderWatchdogGuard(self)
    }
}

#[must_use]
pub(super) struct RenderWatchdogGuard<'a>(&'a RenderWatchdog);

impl Drop for RenderWatchdogGuard<'_> {
    fn drop(&mut self) {
        *self.0.started_at.lock().unwrap() = None;
    }
}

#[cfg(test)]
mod tests {
    use crossbeam_channel::{Receiver, RecvTimeoutError, bounded};

    use super::*;

    const TIMEOUT: Duration = Duration::from_millis(200);

    fn spawn_watchdog() -> (RenderWatchdog, Receiver<()>) {
        let (sender, receiver) = bounded(1);
        let watchdog = RenderWatchdog::spawn(TIMEOUT, move || sender.send(()).unwrap());
        (watchdog, receiver)
    }

    #[test]
    fn fires_when_work_is_stuck() {
        let (watchdog, fired) = spawn_watchdog();
        let _guard = watchdog.watch();
        assert_eq!(fired.recv_timeout(TIMEOUT * 10), Ok(()));
    }

    #[test]
    fn does_not_fire_when_idle_or_progressing() {
        let (watchdog, fired) = spawn_watchdog();
        let start = Instant::now();
        while start.elapsed() < TIMEOUT * 2 {
            let _guard = watchdog.watch();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            fired.recv_timeout(TIMEOUT * 2),
            Err(RecvTimeoutError::Timeout)
        );
    }

    #[test]
    fn stops_after_drop() {
        let (watchdog, fired) = spawn_watchdog();
        drop(watchdog);
        assert_eq!(
            fired.recv_timeout(TIMEOUT * 10),
            Err(RecvTimeoutError::Disconnected)
        );
    }
}
