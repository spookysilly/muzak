use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use symphonia::core::io::MediaSource;

const WAIT_TIMEOUT: Duration = Duration::from_millis(100);

struct StreamBufferState {
    downloaded_len: u64,
    total_len: Option<u64>,
    finished: bool,
    error: Option<String>,
    cancelled: bool,
    committed_path: Option<PathBuf>,
}

pub(crate) struct StreamBuffer {
    part_path: PathBuf,
    state: Mutex<StreamBufferState>,
    cv: Condvar,
}

#[allow(dead_code)]
impl StreamBuffer {
    pub(crate) fn new(part_path: PathBuf, total_len: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            part_path,
            state: Mutex::new(StreamBufferState {
                downloaded_len: 0,
                total_len: total_len.filter(|&len| len > 0),
                finished: false,
                error: None,
                cancelled: false,
                committed_path: None,
            }),
            cv: Condvar::new(),
        })
    }

    pub(crate) fn part_path(&self) -> &Path {
        &self.part_path
    }

    pub(crate) fn set_total_len(&self, total_len: u64) {
        if total_len == 0 {
            return;
        }
        let mut state = self.lock_state();
        state.total_len = Some(total_len);
        self.cv.notify_all();
    }

    pub(crate) fn advance(&self, new_downloaded_len: u64) {
        let mut state = self.lock_state();
        state.downloaded_len = state.downloaded_len.max(new_downloaded_len);
        self.cv.notify_all();
    }

    pub(crate) fn mark_finished(&self, final_len: u64, committed_path: Option<PathBuf>) {
        let mut state = self.lock_state();
        state.downloaded_len = state.downloaded_len.max(final_len);
        state.total_len = Some(state.downloaded_len);
        state.finished = true;
        state.committed_path = committed_path;
        state.error = None;
        self.cv.notify_all();
    }

    pub(crate) fn mark_error(&self, err: String) {
        let mut state = self.lock_state();
        if !state.finished && state.error.is_none() {
            state.error = Some(err);
            self.cv.notify_all();
        }
    }

    pub(crate) fn cancel(&self) {
        let mut state = self.lock_state();
        state.cancelled = true;
        self.cv.notify_all();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.lock_state().cancelled
    }

    pub(crate) fn downloaded_len(&self) -> u64 {
        self.lock_state().downloaded_len
    }

    pub(crate) fn total_len(&self) -> Option<u64> {
        self.lock_state().total_len
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.lock_state().finished
    }

    pub(crate) fn error(&self) -> Option<String> {
        self.lock_state().error.clone()
    }

    pub(crate) fn committed_path(&self) -> Option<PathBuf> {
        self.lock_state().committed_path.clone()
    }

    pub(crate) fn set_committed_path(&self, path: Option<PathBuf>) {
        let mut state = self.lock_state();
        state.committed_path = path;
    }

    pub(crate) fn wait_until_ready(&self, min_bytes: u64) -> Result<u64, String> {
        let mut state = self.lock_state();
        loop {
            if state.cancelled {
                return Err("cancelled".to_string());
            }
            let has_enough = (min_bytes > 0 && state.downloaded_len >= min_bytes)
                || state
                    .total_len
                    .is_some_and(|total| total > 0 && state.downloaded_len >= total)
                || (state.finished && state.downloaded_len > 0);
            if has_enough {
                return Ok(state.downloaded_len);
            }
            if let Some(ref err) = state.error {
                return Err(err.clone());
            }
            if state.finished {
                return Err("stream finished with zero bytes".to_string());
            }
            if min_bytes == 0 {
                return Ok(state.downloaded_len);
            }
            let (guard, _) = self
                .cv
                .wait_timeout(state, WAIT_TIMEOUT)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
    }

    pub(crate) fn wait_until_finished(&self) -> Result<(u64, Option<PathBuf>), String> {
        let mut state = self.lock_state();
        loop {
            if state.cancelled {
                return Err("cancelled".to_string());
            }
            if state.finished {
                return Ok((state.downloaded_len, state.committed_path.clone()));
            }
            if let Some(ref err) = state.error {
                return Err(err.clone());
            }
            let (guard, _) = self
                .cv
                .wait_timeout(state, WAIT_TIMEOUT)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
    }

    pub(crate) fn open_reader(self: &Arc<Self>) -> Result<ProgressiveStreamSource, String> {
        let file = match File::open(&self.part_path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if let Some(committed_path) = self.committed_path() {
                    File::open(&committed_path).map_err(|commit_err| {
                        format!(
                            "failed to open progressive stream file {} (or committed {}): {commit_err}",
                            self.part_path.display(),
                            committed_path.display()
                        )
                    })?
                } else {
                    return Err(format!(
                        "failed to open progressive stream file {}: {err}",
                        self.part_path.display()
                    ));
                }
            }
            Err(err) => {
                return Err(format!(
                    "failed to open progressive stream file {}: {err}",
                    self.part_path.display()
                ));
            }
        };

        Ok(ProgressiveStreamSource {
            buffer: Arc::clone(self),
            file,
            cursor: 0,
            file_pos: 0,
            seekable: Arc::new(AtomicBool::new(false)),
        })
    }

    fn lock_state(&self) -> MutexGuard<'_, StreamBufferState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) struct ProgressiveStreamSource {
    buffer: Arc<StreamBuffer>,
    file: File,
    cursor: u64,
    file_pos: u64,
    seekable: Arc<AtomicBool>,
}

impl ProgressiveStreamSource {
    pub(crate) fn seekable_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.seekable)
    }
}

impl Read for ProgressiveStreamSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        let avail = {
            let mut state = self.buffer.lock_state();
            loop {
                if state.cancelled {
                    return Err(cancelled_io_error());
                }
                if self.cursor < state.downloaded_len {
                    break usize::try_from(state.downloaded_len - self.cursor)
                        .unwrap_or(usize::MAX);
                }
                if state.finished {
                    return Ok(0);
                }
                if let Some(ref err) = state.error {
                    return Err(io::Error::other(err.clone()));
                }
                let (guard, _) = self
                    .buffer
                    .cv
                    .wait_timeout(state, WAIT_TIMEOUT)
                    .unwrap_or_else(PoisonError::into_inner);
                state = guard;
            }
        };

        let to_read = buf.len().min(avail);
        if self.file_pos != self.cursor {
            self.file.seek(SeekFrom::Start(self.cursor))?;
            self.file_pos = self.cursor;
        }

        let n = loop {
            match self.file.read(&mut buf[..to_read]) {
                Ok(n) => break n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                    if self.buffer.is_cancelled() {
                        return Err(cancelled_io_error());
                    }
                }
                Err(err) => return Err(err),
            }
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "progressive stream file truncated",
            ));
        }

        self.cursor += n as u64;
        self.file_pos = self.cursor;
        Ok(n)
    }
}

impl Seek for ProgressiveStreamSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if self.buffer.is_cancelled() {
            return Err(cancelled_io_error());
        }

        match pos {
            SeekFrom::Start(offset) => {
                self.cursor = offset;
                Ok(offset)
            }
            SeekFrom::Current(delta) => {
                let next = checked_seek_offset(self.cursor, delta)?;
                self.cursor = next;
                Ok(next)
            }
            SeekFrom::End(delta) => {
                let base = {
                    let mut state = self.buffer.lock_state();
                    loop {
                        if state.cancelled {
                            return Err(cancelled_io_error());
                        }
                        if let Some(total_len) = state.total_len {
                            break total_len;
                        }
                        if state.finished {
                            break state.downloaded_len;
                        }
                        if let Some(ref err) = state.error {
                            return Err(io::Error::other(err.clone()));
                        }
                        let (guard, _) = self
                            .buffer
                            .cv
                            .wait_timeout(state, WAIT_TIMEOUT)
                            .unwrap_or_else(PoisonError::into_inner);
                        state = guard;
                    }
                };
                let next = checked_seek_offset(base, delta)?;
                self.cursor = next;
                Ok(next)
            }
        }
    }
}

impl MediaSource for ProgressiveStreamSource {
    fn is_seekable(&self) -> bool {
        self.seekable.load(Ordering::Acquire)
    }

    fn byte_len(&self) -> Option<u64> {
        let state = self.buffer.lock_state();
        state
            .total_len
            .or_else(|| state.finished.then_some(state.downloaded_len))
    }
}

// Symphonia's MediaSourceStream retries indefinitely on ErrorKind::Interrupted.
fn cancelled_io_error() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "stream cancelled")
}

fn checked_seek_offset(base: u64, delta: i64) -> io::Result<u64> {
    let next = i128::from(base) + i128::from(delta);
    u64::try_from(next).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid seek to a negative or overflowing position",
        )
    })
}
