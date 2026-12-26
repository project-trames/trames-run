// SPDX-License-Identifier: GPL-3.0-or-later
//! OCI runtime-namespace hooks. Only the trusted bundle can name these host
//! executables. No path from the virtual filesystem is opened by this module.
use super::state::{Directory, Record};
use crate::Result;
use std::{
    fs::File,
    io::{self, Seek, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use trames_oci::{Hook, State, Status};

fn input(state: &State) -> Result<File> {
    // The hook may ignore stdin or block before reading a large annotation.
    // A private in-memory descriptor cannot fill a pipe and stall its timer.
    let fd = unsafe { libc::memfd_create(c"oci-state".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    serde_json::to_writer(&mut file, state)?;
    file.write_all(b"\n")?;
    file.rewind()?;
    Ok(file)
}

fn until(child: &Child, deadline: Instant) -> Result {
    // Our unreaped child retains its PID (and hence process group identity).
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let fd = unsafe { File::from_raw_fd(fd as i32) };
    let mut fds = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let ms = left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128);
        match unsafe { libc::poll(&mut fds, 1, ms as i32) } {
            n if n > 0 => return Ok(()),
            0 if Instant::now() >= deadline => return Err("timeout".into()),
            0 => continue,
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e.into());
                }
            }
        }
    }
}

fn invoke(hook: &Hook, state: &State) -> Result {
    let mut command = Command::new(&hook.path);
    if let Some((first, rest)) = hook.args.split_first() {
        command.arg0(first).args(rest);
    }
    if let Some(env) = &hook.env {
        command.env_clear();
        for entry in env {
            let (key, value) = entry.split_once('=').ok_or("invalid hook environment")?;
            command.env(key, value);
        }
    }
    command
        .stdin(input(state)?)
        .stdout(Stdio::null())
        .process_group(0);
    // No privilege gain, no bootstrap socket, control peers or engine FDs.
    // SAFETY: no allocation or locking between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let deadline = hook
        .timeout
        .map(|s| {
            Instant::now()
                .checked_add(Duration::from_secs(s))
                .ok_or("hook timeout exceeds clock range")
        })
        .transpose()?;
    let mut child = command.spawn()?;
    if let Some(limit) = deadline {
        if let Err(e) = until(&child, limit) {
            // Kill helpers in the same process group before reaping the leader.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    }
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(status.to_string().into())
    }
}

pub fn create(state: &State, hooks: &trames_oci::Hooks) -> Result {
    for (event, list) in [
        ("prestart", &hooks.prestart),
        ("createRuntime", &hooks.create_runtime),
    ] {
        for (n, hook) in list.iter().enumerate() {
            invoke(hook, state).map_err(|e| format!("{event}[{n}] {}: {e}", hook.path))?;
        }
    }
    Ok(())
}
fn notify(state: &State, event: &str, hooks: &[Hook]) {
    for (n, hook) in hooks.iter().enumerate() {
        if let Err(e) = invoke(hook, state) {
            let _ = writeln!(
                io::stderr(),
                "trames-run: warning: {event}[{n}] {}: {e}",
                hook.path
            );
        }
    }
}
pub fn started(mut rec: Record) {
    rec.state.status = Status::Running;
    rec.state.pid = Some(rec.owner);
    notify(&rec.state, "poststart", &rec.poststart);
}

pub fn remove(dir: &Directory, rec: Option<Record>) -> Result {
    dir.remove()?;
    if let Some(mut rec) = rec {
        rec.stop(rec.exit);
        notify(&rec.state, "poststop", &rec.poststop);
    }
    Ok(())
}
