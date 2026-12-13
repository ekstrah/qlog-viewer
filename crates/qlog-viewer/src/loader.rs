//! Background loading with progress (spec §6.1). A panic in the worker is
//! caught at the thread boundary and reported as an internal error (spec §9.1).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use qlog_core::LoadedFile;

pub struct Loading {
    progress: Arc<AtomicU64>,
    len: u64,
    rx: Receiver<Result<LoadedFile, String>>,
}

impl Loading {
    /// Starts loading `path` on a new thread; `repaint` is called when done.
    pub fn spawn(path: PathBuf, repaint: impl Fn() + Send + 'static) -> Loading {
        let progress = Arc::new(AtomicU64::new(0));
        let len = std::fs::metadata(&path).map_or(0, |m| m.len());
        let (tx, rx) = channel();
        let worker_progress = Arc::clone(&progress);
        std::thread::spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                qlog_core::open(&path, &worker_progress)
            }));
            let msg = match result {
                Ok(Ok(file)) => Ok(file),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("internal error while loading this file".to_owned()),
            };
            // The receiver is gone only if the file was closed meanwhile.
            let _ = tx.send(msg);
            repaint();
        });
        Loading { progress, len, rx }
    }

    /// Fraction of the file read so far, 0.0 to 1.0.
    pub fn fraction(&self) -> f32 {
        if self.len == 0 {
            return 0.0;
        }
        (self.progress.load(Ordering::Relaxed) as f64 / self.len as f64).min(1.0) as f32
    }

    /// The result, once the worker has finished.
    pub fn poll(&self) -> Option<Result<LoadedFile, String>> {
        match self.rx.try_recv() {
            Ok(r) => Some(r),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(
                "internal error: the loader stopped without a result".to_owned(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn wait(l: &Loading) -> Result<LoadedFile, String> {
        let start = Instant::now();
        loop {
            if let Some(r) = l.poll() {
                return r;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "loader timed out"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn loads_a_file_in_the_background() {
        let dir = std::env::temp_dir().join(format!("qlog-viewer-loader-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.qlog");
        std::fs::write(&path, r#"{"file_schema":"urn:ietf:params:qlog:file:contained","serialization_format":"application/qlog+json","traces":[]}"#).unwrap();
        let l = Loading::spawn(path, || {});
        let file = wait(&l).unwrap();
        assert!(file.traces.is_empty());
        let l = Loading::spawn(dir.join("missing.qlog"), || {});
        assert!(wait(&l).unwrap_err().starts_with("cannot read file"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
