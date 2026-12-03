//! Standard I/O stream abstractions (in-memory pipes, null streams, and inherited host stdio).

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};

use crate::types::Errno;

/// Default upper bound (64 MiB) for an in-memory capture pipe unless overridden.
pub const DEFAULT_MAX_PIPE_BYTES: usize = 64 * 1024 * 1024;

/// Thread-safe, cloneable in-memory byte pipe usable for deterministic WASI stdin/stdout/stderr.
#[derive(Clone, Debug)]
pub struct MemoryPipe {
    inner: Arc<Mutex<MemoryPipeInner>>,
}

#[derive(Debug)]
struct MemoryPipeInner {
    data: Vec<u8>,
    cursor: usize,
    max_bytes: Option<usize>,
}

impl Default for MemoryPipe {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryPipe {
    /// Creates an empty in-memory pipe with the default [`DEFAULT_MAX_PIPE_BYTES`] write cap.
    pub fn new() -> Self {
        Self::with_capacity_limit(Vec::new(), Some(DEFAULT_MAX_PIPE_BYTES))
    }

    /// Creates an in-memory pipe pre-populated with `bytes` (typically for guest `stdin`).
    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        Self::with_capacity_limit(bytes.into(), Some(DEFAULT_MAX_PIPE_BYTES))
    }

    /// Creates an in-memory pipe with an explicit maximum byte cap (`None` for unbounded).
    pub fn with_capacity_limit(bytes: Vec<u8>, max_bytes: Option<usize>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(MemoryPipeInner {
                data: bytes,
                cursor: 0,
                max_bytes,
            })),
        }
    }

    /// Returns a cloned copy of all bytes currently stored in this pipe.
    pub fn contents(&self) -> Vec<u8> {
        self.inner
            .lock()
            .map(|g| g.data.clone())
            .unwrap_or_default()
    }

    /// Returns the pipe's stored bytes decoded lossily as UTF-8.
    pub fn contents_string(&self) -> String {
        String::from_utf8_lossy(&self.contents()).into_owned()
    }

    /// Returns the number of unread bytes remaining from the current read cursor.
    pub fn remaining(&self) -> usize {
        self.inner
            .lock()
            .map(|g| g.data.len().saturating_sub(g.cursor))
            .unwrap_or(0)
    }

    /// Reads up to `dst.len()` unread bytes from the pipe and advances the read cursor.
    pub(crate) fn read_bytes(&self, dst: &mut [u8]) -> usize {
        let Ok(mut guard) = self.inner.lock() else {
            return 0;
        };
        let avail = guard.data.len().saturating_sub(guard.cursor);
        let n = avail.min(dst.len());
        if n > 0 {
            let start = guard.cursor;
            dst[..n].copy_from_slice(&guard.data[start..start + n]);
            guard.cursor += n;
        }
        n
    }

    /// Appends `src` to the pipe, returning [`Errno::NoSpc`] if the configured byte cap would be exceeded.
    pub(crate) fn write_bytes(&self, src: &[u8]) -> Result<usize, Errno> {
        let Ok(mut guard) = self.inner.lock() else {
            return Err(Errno::Io);
        };
        if let Some(limit) = guard.max_bytes {
            let Some(new_len) = guard.data.len().checked_add(src.len()) else {
                return Err(Errno::NoSpc);
            };
            if new_len > limit {
                return Err(Errno::NoSpc);
            }
        }
        guard
            .data
            .try_reserve(src.len())
            .map_err(|_| Errno::NoMem)?;
        guard.data.extend_from_slice(src);
        Ok(src.len())
    }
}

/// Non-blocking readiness result for polling a [`StdinStream`] in `poll_oneoff`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PollStatus {
    /// Readiness is known: `nbytes` bytes can be read without blocking, and `hangup` marks EOF.
    Ready { nbytes: u64, hangup: bool },
    /// Non-blocking readiness polling is unsupported for this stream (e.g., inherited host stdin).
    Unsupported,
}

/// Configuration for guest standard input (FD 0).
#[derive(Clone, Debug, Default)]
pub enum StdinStream {
    /// Always reads zero bytes (immediate EOF).
    #[default]
    Null,
    /// Reads deterministically from an in-memory [`MemoryPipe`].
    Pipe(MemoryPipe),
    /// Reads from the host process's standard input (`std::io::stdin`).
    Inherit,
}

impl StdinStream {
    /// Convenience constructor for an in-memory byte buffer.
    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        Self::Pipe(MemoryPipe::from_bytes(bytes))
    }

    pub(crate) fn read_bytes(&self, dst: &mut [u8]) -> Result<usize, Errno> {
        match self {
            Self::Null => Ok(0),
            Self::Pipe(pipe) => Ok(pipe.read_bytes(dst)),
            Self::Inherit => io::stdin().read(dst).map_err(io_err_to_errno),
        }
    }

    pub(crate) fn poll_read_ready(&self) -> PollStatus {
        match self {
            Self::Null => PollStatus::Ready {
                nbytes: 0,
                hangup: true,
            },
            Self::Pipe(pipe) => {
                let rem = pipe.remaining();
                PollStatus::Ready {
                    nbytes: rem as u64,
                    hangup: rem == 0,
                }
            }
            Self::Inherit => PollStatus::Unsupported,
        }
    }
}

/// Configuration for guest standard output (FD 1) or standard error (FD 2).
#[derive(Clone, Debug, Default)]
pub enum StdoutStream {
    /// Silently discards all written bytes.
    #[default]
    Null,
    /// Captures all written bytes in a [`MemoryPipe`].
    Pipe(MemoryPipe),
    /// Writes to the host process's standard output (`std::io::stdout`).
    InheritStdout,
    /// Writes to the host process's standard error (`std::io::stderr`).
    InheritStderr,
}

impl StdoutStream {
    /// Creates an empty capturing [`StdoutStream::Pipe`].
    pub fn capture() -> Self {
        Self::Pipe(MemoryPipe::new())
    }

    /// Returns the underlying [`MemoryPipe`] if this stream is backed by one.
    pub fn pipe(&self) -> Option<&MemoryPipe> {
        match self {
            Self::Pipe(pipe) => Some(pipe),
            _ => None,
        }
    }

    pub(crate) fn write_bytes(&self, src: &[u8]) -> Result<usize, Errno> {
        match self {
            Self::Null => Ok(src.len()),
            Self::Pipe(pipe) => pipe.write_bytes(src),
            Self::InheritStdout => {
                let mut out = io::stdout().lock();
                let n = out.write(src).map_err(io_err_to_errno)?;
                let _ = out.flush();
                Ok(n)
            }
            Self::InheritStderr => {
                let mut err = io::stderr().lock();
                let n = err.write(src).map_err(io_err_to_errno)?;
                let _ = err.flush();
                Ok(n)
            }
        }
    }
}

fn io_err_to_errno(err: io::Error) -> Errno {
    match err.kind() {
        io::ErrorKind::BrokenPipe => Errno::Pipe,
        io::ErrorKind::WouldBlock => Errno::Again,
        io::ErrorKind::Interrupted => Errno::Intr,
        io::ErrorKind::InvalidInput => Errno::Inval,
        io::ErrorKind::PermissionDenied => Errno::Acces,
        io::ErrorKind::StorageFull => Errno::NoSpc,
        _ => Errno::Io,
    }
}
