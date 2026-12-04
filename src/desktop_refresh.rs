use crate::{history_windows::Watch, workspace::inside};
use anyhow::Result;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

pub(super) struct Refresh {
    receiver: mpsc::Receiver<Result<()>>,
    stopped: Arc<AtomicBool>,
    ready_after: Instant,
    changed: bool,
}

impl Refresh {
    pub(super) fn new(ctx: &eframe::egui::Context, volume: PathBuf, workspace: &Path) -> Self {
        let ctx = ctx.clone();
        let excluded = workspace.to_string_lossy().into_owned();
        let (sender, receiver) = mpsc::sync_channel(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stopped);
        std::thread::spawn(move || {
            let result = (|| -> Result<()> {
                let mut watcher = Watch::open(&volume)?;
                while !thread_stop.load(Ordering::Relaxed) {
                    let mut changed = false;
                    let overflow = watcher.consume(|item| {
                        changed |= !inside(&volume.join(item).to_string_lossy(), &excluded);
                    })?;
                    if (changed || overflow) && sender.try_send(Ok(())).is_ok() {
                        ctx.request_repaint();
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
                Ok(())
            })();
            if let Err(error) = result {
                let _ = sender.send(Err(error));
                ctx.request_repaint();
            }
        });
        Self {
            receiver,
            stopped,
            changed: true,
            ready_after: Instant::now(),
        }
    }

    pub(super) fn check(&mut self, ctx: &eframe::egui::Context) -> Result<bool> {
        while let Ok(message) = self.receiver.try_recv() {
            message?;
            self.changed = true;
        }
        if self.changed {
            let interval = self.ready_after.saturating_duration_since(Instant::now());
            if !interval.is_zero() {
                ctx.request_repaint_after(interval);
                return Ok(false);
            }
            self.changed = false;
            self.ready_after = Instant::now() + Duration::from_secs(15);
            return Ok(true);
        }
        Ok(false)
    }
}

impl Drop for Refresh {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}
