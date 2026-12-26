// SPDX-License-Identifier: GPL-3.0-or-later
mod console;
mod control;
use trames_cli_common::{signals::Signals, terminal::RawTerminal};
mod exec;
mod hosted;
mod rootfs;
mod state;

use crate::{
    cli::{Cli, Launch},
    Result,
};
use serde::{Deserialize, Serialize};
use state::{Directory, Record};
use std::{
    fs,
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{self, Child, Command},
};
use trames_oci::{Operation, Spec, State, Status, OCI_VERSION};

#[derive(Serialize, Deserialize)]
struct Init {
    id: String,
    root: PathBuf,
    bundle: PathBuf,
    spec: Spec,
    launch: Launch,
}

pub fn dispatch(cli: Cli) -> Result<u8> {
    let root = state::root(cli.root.as_deref())?;
    match cli.command.as_str() {
        "create" | "run" => return launch(cli, root),
        "list" => return list(&root, cli.json),
        _ => (),
    }
    let dir = match Directory::open(&root, &cli.id) {
        Err(e)
            if cli.force
                && e.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            return Ok(0)
        }
        r => r?,
    };
    match cli.command.as_str() {
        "state" => println!("{}", serde_json::to_string(&dir.record()?.state)?),
        "wait" => {
            if let Some(pid) = dir.record()?.live()? {
                state::wait_exit(&pid)?;
            }
            println!(
                "{}",
                dir.record()?
                    .exit
                    .ok_or("sandbox died without publishing exit status")?
            );
        }
        "delete" => delete(&dir, cli.force)?,
        "start" => control::request(&dir, control::START)?,
        "pause" => control::request(&dir, control::PAUSE)?,
        "resume" => control::request(&dir, control::RESUME)?,
        "kill" => {
            let sig = signal_number(cli.args.first().map_or("TERM", String::as_str))?;
            if cli.all && sig != 9 {
                return Err("--all currently requires SIGKILL".into());
            }
            control::request(&dir, if cli.all { control::KILL_ALL } else { sig })?;
        }
        "exec" => return exec::exec(&dir, cli),
        _ => unreachable!(),
    }
    Ok(0)
}

fn signal_number(name: &str) -> Result<u8> {
    const SIGNALS: [&str; 32] = [
        "0", "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV",
        "USR2", "PIPE", "ALRM", "TERM", "STKFLT", "CHLD", "CONT", "STOP", "TSTP", "TTIN", "TTOU",
        "URG", "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR", "SYS",
    ];
    let upper = name.to_ascii_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);
    name.parse::<u8>()
        .ok()
        .filter(|&n| n <= control::MAX_SIGNAL)
        .or_else(|| SIGNALS.iter().position(|&s| s == name).map(|i| i as u8))
        .ok_or_else(|| format!("unknown signal {name}").into())
}

fn list(root: &Path, json: bool) -> Result<u8> {
    let mut containers = vec![];
    for e in fs::read_dir(root)? {
        let e = e?;
        if !e.file_type()?.is_dir() {
            continue;
        }
        let Some(id) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(dir) = Directory::open(root, &id) else {
            continue;
        };
        if !dir.entry("state.json").exists() {
            continue;
        }
        containers.push(dir.record()?.state);
    }
    containers.sort_by(|a, b| a.id.cmp(&b.id));
    if json {
        println!("{}", serde_json::to_string(&containers)?);
    } else {
        println!("ID\tPID\tSTATUS\tBUNDLE");
        for s in containers {
            println!(
                "{}\t{}\t{}\t{}",
                s.id,
                s.pid.unwrap_or(0),
                format!("{:?}", s.status).to_ascii_lowercase(),
                s.bundle
            );
        }
    }
    Ok(0)
}

fn delete(dir: &Directory, force: bool) -> Result {
    dir.lock()?;
    let rec = match dir.record() {
        Err(e)
            if force
                && e.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            return dir.remove()
        }
        r => r?,
    };
    if !force {
        rec.state.status.transition(Operation::Delete)?;
    }
    if let Some(pid) = rec.live()? {
        if rec.state.status != Status::Stopped && control::request(dir, control::KILL_ALL).is_err()
        {
            state::force_stop(&pid)?;
        }
        state::wait_exit(&pid)?;
    }
    dir.remove()
}

fn launch(cli: Cli, root: PathBuf) -> Result<u8> {
    let bundle = cli.bundle.canonicalize()?;
    let config = fs::read(bundle.join("config.json"))
        .map_err(|e| format!("read {}/config.json: {e}", bundle.display()))?;
    let spec = Spec::parse(&config)?;
    let foreground = cli.command == "run" && !cli.detach;
    let terminal = spec.process.as_ref().is_some_and(|p| p.terminal);
    if cli.launch.console_socket.is_some() && !terminal {
        return Err("--console-socket requires process.terminal".into());
    }
    if !foreground && terminal && cli.launch.console_socket.is_none() {
        return Err("detached terminal requires --console-socket".into());
    }
    let _raw = RawTerminal::enter(foreground && terminal && cli.launch.console_socket.is_none())?;
    let signals = foreground.then(Signals::install).transpose()?;
    let request = Init {
        id: cli.id,
        root,
        bundle,
        spec,
        launch: cli.launch,
    };
    let dir = Directory::create(&request.root, &request.id)?;
    dir.lock()?;
    let mut child = None;
    let result = (|| -> Result {
        let (mut pipe, other) = UnixStream::pair()?;
        let child_fd = other.as_raw_fd();
        let mut command = Command::new(std::env::current_exe()?);
        command.arg("__boot");
        // SAFETY: the single child uses only async-signal-safe operations until
        // exec. fd 3 is a private bootstrap channel, never a guest descriptor.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1
                    || libc::dup2(child_fd, 3) == -1
                    || libc::fcntl(3, libc::F_SETFD, 0) == -1
                    || libc::syscall(
                        libc::SYS_close_range,
                        4u32,
                        u32::MAX,
                        libc::CLOSE_RANGE_CLOEXEC,
                    ) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        child = Some(command.spawn()?);
        drop(other);
        pipe.write_all(&serde_json::to_vec(&request)?)?;
        pipe.shutdown(std::net::Shutdown::Write)?;
        control::response(&pipe)?;
        if cli.command == "run" {
            control::request(&dir, control::START)?;
        }
        if let Some(path) = cli.pid_file.as_deref() {
            state::atomic_write(path, child.as_ref().unwrap().id().to_string().as_bytes())?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        if let Some(mut child) = child {
            reap(&mut child)
        }
        if let Err(cleanup) = dir.remove() {
            return Err(format!("{e} (rollback failed: {cleanup})").into());
        }
        return Err(e);
    }
    dir.unlock()?;
    if cli.command == "create" || cli.detach {
        return Ok(0);
    }
    let mut child = child.unwrap();
    let code = wait_foreground(&dir, &mut child, signals.as_ref().unwrap())?;
    if dir.path.exists() {
        dir.remove()?;
    }
    Ok(code)
}

fn reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_foreground(dir: &Directory, child: &mut Child, signals: &Signals) -> Result<u8> {
    if let Some(pidfd) = dir.record()?.live()? {
        let mut wait = trames_linux::HostWait::new()?;
        loop {
            wait.begin();
            wait.watch(&pidfd, false)?;
            wait.watch(signals, false)?;
            if child.try_wait()?.is_some() {
                break;
            }
            signals.drain();
            while let Some(sig) = signals.take_signal() {
                let _ = control::request(dir, sig as u8);
            }
            wait.wait()?;
        }
    }
    use std::os::unix::process::ExitStatusExt;
    let status = child.wait()?;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)) as u8)
}

/// Internal re-exec only. The CLI reads config exactly once, and transfers an
/// owned snapshot through a private socket so start never consults the bundle.
pub fn boot() -> Result<u8> {
    // SAFETY: validate the inherited fd before taking ownership. Reject an
    // accidental interactive invocation without a bootstrap socket.
    let pipe = unsafe {
        let fd = libc::fcntl(3, libc::F_DUPFD_CLOEXEC, 4);
        if fd == -1 {
            return Err("missing bootstrap channel".into());
        }
        libc::close(3);
        UnixStream::from_raw_fd(fd)
    };
    pipe.peer_addr()?;
    let result = prepare(&pipe);
    match result {
        Err(e) => {
            let _ = control::reply(&pipe, Err(e.to_string()));
            Ok(1)
        }
        Ok(mut sandbox) => {
            control::reply(&pipe, Ok(()))?;
            drop(pipe);
            let result = sandbox.run();
            sandbox.finish(&result)?;
            result
        }
    }
}

fn prepare(pipe: &UnixStream) -> Result<hosted::Sandbox> {
    let init: Init = serde_json::from_reader(pipe)?;
    init.spec.validate()?;
    let dir = Directory::open(&init.root, &init.id)?;
    let state = State {
        id: init.id.clone(),
        oci_version: OCI_VERSION.into(),
        status: Status::Creating,
        bundle: init.bundle.to_str().ok_or("non UTF-8 bundle path")?.into(),
        pid: Some(process::id()),
        annotations: init.spec.annotations.clone(),
    };
    let record = Record::new(state, init.launch.backend)?;
    dir.save(&record)?;
    // SAFETY: applies only to the sandbox and every thread it will create.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut sandbox = hosted::Sandbox::prepare(init, dir, record)?;
    sandbox.record.state.status = sandbox.record.state.status.transition(Operation::Ready)?;
    sandbox.dir.save(&sandbox.record)?;
    Ok(sandbox)
}
