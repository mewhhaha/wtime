//! Internal WASI Preview 1 state: file descriptor table, arguments, environment, clocks, and RNG.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::PathBuf;

use wtime_runtime::Memory;

use crate::clock::WasiClock;
use crate::random::RandomEngine;
use crate::stdio::{MemoryPipe, StdinStream, StdoutStream};
use crate::types::{DirPerms, Errno, FilePerms, FileType, rights};

/// Maximum number of open file descriptors permitted simultaneously per `WasiCtx`.
pub(crate) const MAX_OPEN_FDS: usize = 4096;

/// Prefix embedded in the `wtime_runtime::Error` trap message emitted by `proc_exit`.
pub(crate) const PROC_EXIT_TRAP_PREFIX: &str = "wasi proc_exit: ";

pub(crate) struct DirEntry {
    /// Canonical path of the preopened root (or attenuated subdir root) bounding all lookups.
    pub root_canonical: PathBuf,
    /// Canonical path of this directory handle (always satisfies `path.starts_with(&root_canonical)`).
    pub path: PathBuf,
    /// Guest preopen mount path when this descriptor was preopened (`None` for opened subdirectories).
    pub preopen_name: Option<String>,
    /// Directory capability permissions.
    pub dir_perms: DirPerms,
    /// Inherited file capability permissions.
    pub file_perms: FilePerms,
    /// Active WASI base rights mask.
    pub rights_base: u64,
    /// Active WASI inheriting rights mask.
    pub rights_inheriting: u64,
    /// Descriptor flags (`fdflags`).
    pub flags: u16,
}

pub(crate) struct FileEntry {
    /// Primary host file handle (opened without OS `O_APPEND` so positional `fd_pwrite` works).
    pub file: File,
    /// Dedicated OS `O_APPEND` write handle used by `fd_write` when [`crate::types::fdflags::APPEND`] is set.
    pub append_file: Option<File>,
    /// Canonical preopen root bounding this file handle (used to verify lazy `O_APPEND` re-opens).
    pub root_canonical: PathBuf,
    /// Canonical host path (used for cross-platform metadata fallback and `O_APPEND` handle opens).
    pub path: PathBuf,
    /// Active WASI base rights mask.
    pub rights_base: u64,
    /// Active WASI inheriting rights mask.
    pub rights_inheriting: u64,
    /// Descriptor flags (`fdflags`, including dynamic `APPEND`).
    pub flags: u16,
}

pub(crate) enum FdEntry {
    Stdin {
        stream: StdinStream,
        rights_base: u64,
        flags: u16,
    },
    Stdout {
        stream: StdoutStream,
        rights_base: u64,
        flags: u16,
    },
    Dir(DirEntry),
    File(FileEntry),
}

impl FdEntry {
    pub(crate) fn filetype(&self) -> FileType {
        match self {
            Self::Stdin { .. } | Self::Stdout { .. } => FileType::CharacterDevice,
            Self::Dir(_) => FileType::Directory,
            Self::File(_) => FileType::RegularFile,
        }
    }

    pub(crate) fn flags(&self) -> u16 {
        match self {
            Self::Stdin { flags, .. } | Self::Stdout { flags, .. } => *flags,
            Self::Dir(d) => d.flags,
            Self::File(f) => f.flags,
        }
    }

    pub(crate) fn set_flags(&mut self, new_flags: u16) {
        match self {
            Self::Stdin { flags, .. } | Self::Stdout { flags, .. } => *flags = new_flags,
            Self::Dir(d) => d.flags = new_flags,
            Self::File(f) => f.flags = new_flags,
        }
    }

    pub(crate) fn rights_base(&self) -> u64 {
        match self {
            Self::Stdin { rights_base, .. } | Self::Stdout { rights_base, .. } => *rights_base,
            Self::Dir(d) => d.rights_base,
            Self::File(f) => f.rights_base,
        }
    }

    pub(crate) fn rights_inheriting(&self) -> u64 {
        match self {
            Self::Stdin { .. } | Self::Stdout { .. } => 0,
            Self::Dir(d) => d.rights_inheriting,
            Self::File(f) => f.rights_inheriting,
        }
    }

    pub(crate) fn narrow_rights(
        &mut self,
        new_base: u64,
        new_inheriting: u64,
    ) -> Result<(), Errno> {
        let cur_base = self.rights_base();
        let cur_inh = self.rights_inheriting();
        if (new_base & !cur_base) != 0 || (new_inheriting & !cur_inh) != 0 {
            return Err(Errno::NotCapable);
        }
        match self {
            Self::Stdin { rights_base, .. } | Self::Stdout { rights_base, .. } => {
                *rights_base = new_base;
            }
            Self::Dir(d) => {
                d.rights_base = new_base;
                d.rights_inheriting = new_inheriting;
            }
            Self::File(f) => {
                f.rights_base = new_base;
                f.rights_inheriting = new_inheriting;
            }
        }
        Ok(())
    }

    pub(crate) fn require_right(&self, required: u64) -> Result<(), Errno> {
        if (self.rights_base() & required) == required {
            Ok(())
        } else {
            Err(Errno::NotCapable)
        }
    }
}

pub(crate) struct PreopenSpec {
    pub host_canonical: PathBuf,
    pub guest_path: String,
    pub dir_perms: DirPerms,
    pub file_perms: FilePerms,
}

pub(crate) struct WasiState {
    pub args: Vec<Vec<u8>>,
    pub envs: Vec<Vec<u8>>,
    pub fds: BTreeMap<u32, FdEntry>,
    pub next_fd: u32,
    pub clock: WasiClock,
    pub random: RandomEngine,
    pub memory: Option<Memory>,
    pub exit_code: Option<i32>,
    pub stdout_pipe: Option<MemoryPipe>,
    pub stderr_pipe: Option<MemoryPipe>,
}

pub(crate) struct WasiStateInit {
    pub args: Vec<Vec<u8>>,
    pub envs: Vec<Vec<u8>>,
    pub stdin: StdinStream,
    pub stdout: StdoutStream,
    pub stderr: StdoutStream,
    pub preopens: Vec<PreopenSpec>,
    pub clock: WasiClock,
    pub random: RandomEngine,
}

impl WasiState {
    pub(crate) fn new(init: WasiStateInit) -> Self {
        let WasiStateInit {
            args,
            envs,
            stdin,
            stdout,
            stderr,
            preopens,
            clock,
            random,
        } = init;
        let stdout_pipe = stdout.pipe().cloned();
        let stderr_pipe = stderr.pipe().cloned();

        let mut fds = BTreeMap::new();
        fds.insert(
            0,
            FdEntry::Stdin {
                stream: stdin,
                rights_base: rights::STDIN_RIGHTS,
                flags: 0,
            },
        );
        fds.insert(
            1,
            FdEntry::Stdout {
                stream: stdout,
                rights_base: rights::STDOUT_RIGHTS,
                flags: 0,
            },
        );
        fds.insert(
            2,
            FdEntry::Stdout {
                stream: stderr,
                rights_base: rights::STDOUT_RIGHTS,
                flags: 0,
            },
        );

        let mut next_fd = 3u32;
        for spec in preopens {
            let rights_base = rights::dir_base_rights(spec.dir_perms);
            let rights_inheriting = rights::dir_inheriting_rights(spec.dir_perms, spec.file_perms);
            fds.insert(
                next_fd,
                FdEntry::Dir(DirEntry {
                    root_canonical: spec.host_canonical.clone(),
                    path: spec.host_canonical,
                    preopen_name: Some(spec.guest_path),
                    dir_perms: spec.dir_perms,
                    file_perms: spec.file_perms,
                    rights_base,
                    rights_inheriting,
                    flags: 0,
                }),
            );
            next_fd += 1;
        }

        Self {
            args,
            envs,
            fds,
            next_fd,
            clock,
            random,
            memory: None,
            exit_code: None,
            stdout_pipe,
            stderr_pipe,
        }
    }

    pub(crate) fn allocate_fd(&mut self, entry: FdEntry) -> Result<u32, Errno> {
        if self.fds.len() >= MAX_OPEN_FDS {
            return Err(Errno::MFile);
        }
        let mut candidate = self.next_fd.max(3);
        while self.fds.contains_key(&candidate) {
            candidate = candidate.checked_add(1).ok_or(Errno::MFile)?;
        }
        self.fds.insert(candidate, entry);
        self.next_fd = candidate.saturating_add(1);
        Ok(candidate)
    }
}
