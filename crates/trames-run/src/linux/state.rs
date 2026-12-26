// SPDX-License-Identifier: GPL-3.0-or-later
//! State is private to a uid. Directory ownership pins a particular generation
//! of an ID. A stale client must never signal or delete a replacement.
use crate::{cli::Backend, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process,
};
use trames_oci::{validate_id, State, Status};

fn uid() -> u32 {
    // SAFETY: getuid has no parameters.
    unsafe { libc::getuid() }
}

pub fn root(path: Option<&Path>) -> Result<PathBuf> {
    let root = if let Some(path) = path {
        std::path::absolute(path)?
    } else if uid() == 0 {
        PathBuf::from("/run/trames-run")
    } else if let Some(base) = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        base.join("trames-run")
    } else {
        PathBuf::from(format!("/tmp/trames-run-{}", uid()))
    };
    match DirBuilder::new().recursive(true).mode(0o700).create(&root) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let meta = fs::symlink_metadata(&root)?;
    if !meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o022 != 0 {
        return Err(format!(
            "{} must be a directory owned by the caller without group/other write access",
            root.display()
        )
        .into());
    }
    Ok(root.canonicalize()?)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result {
    let temp = path.with_file_name(format!(".trames-{}.tmp", process::id()));
    let mut f = OpenOptions::new()
        .create_new(true)
        .mode(0o600)
        .write(true)
        .open(&temp)?;
    if let Err(e) = f.write_all(bytes).and_then(|_| fs::rename(&temp, path)) {
        let _ = fs::remove_file(temp);
        return Err(e.into());
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    #[serde(flatten)]
    pub state: State,
    pub backend: Backend,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<crate::cli::Publish>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<super::network::Address>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub poststart: Vec<trames_oci::Hook>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub poststop: Vec<trames_oci::Hook>,
    pub owner: u32,
    pub birth: u64,
    pub boot_id: String,
    #[serde(default)]
    pub exit: Option<u8>,
}

fn process_birth(pid: u32) -> io::Result<Option<u64>> {
    let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    // comm may contain whitespace, right parentheses, even a newline.
    let mut rest = stat
        .rsplit_once(')')
        .ok_or_else(|| io::Error::other("malformed process stat"))?
        .1
        .split_whitespace();
    if matches!(rest.next(), Some("Z" | "X")) {
        return Ok(None);
    }
    let start = rest
        .nth(18)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| io::Error::other("missing process birth time"))?;
    Ok(Some(start))
}
fn boot_id() -> io::Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .into())
}

pub(super) fn pidfd(pid: u32) -> io::Result<File> {
    // SAFETY: pidfd_open returns a fresh owned file description or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful syscall transferred ownership.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

pub(super) fn check_procfs() -> Result {
    process_birth(process::id())?.ok_or("missing process birth time")?;
    if boot_id()?.is_empty() {
        return Err("empty boot ID".into());
    }
    Ok(())
}

impl Record {
    pub fn new(state: State, backend: Backend) -> Result<Self> {
        let owner = process::id();
        Ok(Self {
            state,
            owner,
            backend,
            ports: vec![],
            network: None,
            poststart: vec![],
            poststop: vec![],
            birth: process_birth(owner)?.ok_or("missing boot process")?,
            boot_id: boot_id()?,
            exit: None,
        })
    }
    /// Open first, then compare identity. Waits and forced termination always
    /// use this pinned task, never kill(2) on a pid from state.json.
    pub fn live(&self) -> Result<Option<File>> {
        if self.boot_id != boot_id()? {
            return Ok(None);
        }
        let fd = match pidfd(self.owner) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok((process_birth(self.owner)? == Some(self.birth)).then_some(fd))
    }
    pub fn stop(&mut self, code: Option<u8>) {
        self.state.status = Status::Stopped;
        self.state.pid = None;
        self.exit = code;
    }
}

pub struct Directory {
    pub path: PathBuf,
    file: File,
}
impl Directory {
    pub fn create(root: &Path, id: &str) -> Result<Self> {
        validate_id(id)?;
        let path = root.join(id);
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| format!("create container {id}: {e}"))?;
        Self::open(root, id)
    }
    pub fn open(root: &Path, id: &str) -> Result<Self> {
        validate_id(id)?;
        let path = root.join(id);
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&path)?;
        let meta = file.metadata()?;
        if meta.uid() != uid() || meta.permissions().mode() & 0o077 != 0 {
            return Err("unsafe container state directory permissions".into());
        }
        Ok(Self { path, file })
    }
    pub fn lock(&self) -> Result {
        self.file.lock()?;
        let meta = fs::symlink_metadata(&self.path)?;
        let pinned = self.file.metadata()?;
        if (meta.dev(), meta.ino()) != (pinned.dev(), pinned.ino()) {
            return Err("container was replaced".into());
        }
        Ok(())
    }
    pub fn unlock(&self) -> Result {
        Ok(self.file.unlock()?)
    }
    pub fn entry(&self, name: &str) -> PathBuf {
        // In particular this keeps the AF_UNIX path within sun_path for a
        // 64-byte engine ID below an arbitrarily long --root.
        PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd())).join(name)
    }
    pub fn save(&self, record: &Record) -> Result {
        atomic_write(&self.entry("state.json"), &serde_json::to_vec(record)?)
    }
    pub fn record(&self) -> Result<Record> {
        let read = || -> Result<Record> {
            let record: Record = serde_json::from_reader(File::open(self.entry("state.json"))?)?;
            if self.path.file_name() != Some(record.state.id.as_ref()) {
                return Err("state ID mismatch".into());
            }
            Ok(record)
        };
        let mut rec = read()?;
        if rec.state.status != Status::Stopped && rec.live()?.is_none() {
            rec = read()?;
            if rec.state.status != Status::Stopped {
                rec.stop(None);
            }
        }
        Ok(rec)
    }
    pub fn remove(&self) -> Result {
        self.lock()?;
        // SIGKILL can interrupt a state replacement before rename. Only
        // remove the exact runtime-owned temporary name pattern.
        for entry in fs::read_dir(self.entry("."))? {
            let entry = entry?;
            let name = entry.file_name();
            if name
                .to_str()
                .and_then(|n| n.strip_prefix(".trames-"))
                .and_then(|n| n.strip_suffix(".tmp"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            {
                fs::remove_file(entry.path())?;
            }
        }
        for name in [
            "control.sock",
            "control.exec",
            "state.json",
            "poststop.json",
        ] {
            match fs::remove_file(self.entry(name)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => (),
            }
        }
        Ok(fs::remove_dir(&self.path)?)
    }
}

pub fn wait_exit(pidfd: &File) -> Result {
    let mut wait = trames_linux::HostWait::new()?;
    wait.begin();
    wait.watch(pidfd, false)?;
    wait.wait()?;
    Ok(())
}

pub fn force_stop(pidfd: &File) -> Result {
    // SAFETY: signal the exact sandbox we opened. No userspace siginfo.
    if unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    } < 0
    {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ESRCH) {
            return Err(e.into());
        }
    }
    Ok(())
}
