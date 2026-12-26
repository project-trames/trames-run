// SPDX-License-Identifier: GPL-3.0-or-later
mod console;
mod control;
mod doctor;
use trames_cli_common::{signals::Signals, terminal::RawTerminal};
mod exec;
mod hooks;
mod inspect;
mod network;
mod rootfs;
mod sandbox;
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
    if cli.command == "doctor" {
        return doctor::run(cli.json);
    }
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
        "ps" => inspect::ps(&dir, cli.json)?,
        "stats" => inspect::stats(&dir, cli.json)?,
        "network" => {
            let rec = dir.record()?;
            let link = match rec.state.status {
                Status::Created | Status::Running | Status::Paused => rec.network,
                _ => None,
            };
            if cli.json {
                println!("{}", serde_json::to_string(&link)?);
            } else if let Some(link) = link {
                println!(
                    "{} {} {} {}",
                    link.segment.as_deref().unwrap_or("-"),
                    link.name,
                    link.ipv4,
                    link.ipv6
                );
            }
        }
        "ports" => {
            let rec = dir.record()?;
            let ports = match rec.state.status {
                Status::Created | Status::Running | Status::Paused => rec.ports,
                _ => Vec::new(),
            };
            if cli.json {
                println!("{}", serde_json::to_string(&ports)?);
            } else {
                for p in ports {
                    let protocol = match p.protocol {
                        crate::cli::Protocol::Tcp => "tcp",
                        crate::cli::Protocol::Udp => "udp",
                    };
                    println!("{}/{protocol} -> {}", p.port, p.host);
                }
            }
        }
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
        "start" => start(&dir)?,
        "pause" => control::request(&dir, control::PAUSE)?,
        "resume" => control::request(&dir, control::RESUME)?,
        "kill" => {
            let sig = signal_number(cli.args.first().map_or("TERM", String::as_str))?;
            control::request(&dir, control::signal_request(sig, cli.all))?;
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

fn start(dir: &Directory) -> Result {
    let record = dir.record()?;
    control::request(dir, control::START)?;
    hooks::started(record);
    Ok(())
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
    hooks::remove(dir, Some(rec))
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
        let (boot, mut pipe) = spawn_session("__boot", None)?;
        child = Some(boot);
        send_init(&mut pipe, &request)?;
        if cli.command == "run" {
            start(&dir)?;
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
        if let Err(cleanup) = hooks::remove(&dir, dir.record().ok()) {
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
        hooks::remove(&dir, Some(dir.record()?))?;
    }
    Ok(code)
}

/// Start one independently waitable session. Descriptor 3 is the private
/// bootstrap socket. A detached exec additionally retains its original,
/// already connected sandbox endpoint on descriptor 4.
// Used in pre_exec. Keep the error path allocation-free.
fn close_on_exec_from(first: u32) -> io::Result<()> {
    // SAFETY: only scalar arguments. This sets FD_CLOEXEC without closing.
    if unsafe {
        libc::syscall(
            libc::SYS_close_range,
            first,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn spawn_session(mode: &str, endpoint: Option<&UnixStream>) -> Result<(Child, UnixStream)> {
    let (pipe, other) = UnixStream::pair()?;
    let child_fd = other.as_raw_fd();
    let endpoint = endpoint.map(AsRawFd::as_raw_fd);
    // The directory and connected endpoint are opened before the socket pair.
    // Never overwrite a live source in the descriptor shuffle.
    if endpoint == Some(3) {
        return Err("reserved bootstrap descriptor in use".into());
    }
    let mut command = Command::new(std::env::current_exe()?);
    command.arg(mode);
    // SAFETY: no allocation, environment access or locking between fork and
    // exec. CLOEXEC leaves the Command error channel intact on exec failure.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::setsid() == -1
                || libc::dup2(child_fd, 3) == -1
                || libc::fcntl(3, libc::F_SETFD, 0) == -1
            {
                return Err(io::Error::last_os_error());
            }
            close_on_exec_from(4)?;
            if let Some(fd) = endpoint {
                if libc::dup2(fd, 4) == -1 || libc::fcntl(4, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    Ok((child, pipe))
}

fn send_init(pipe: &mut UnixStream, request: &impl Serialize) -> Result {
    pipe.write_all(&serde_json::to_vec(request)?)?;
    pipe.shutdown(std::net::Shutdown::Write)?;
    control::response(pipe)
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
fn inherited(descriptor: i32) -> Result<UnixStream> {
    // SAFETY: validate the inherited fd before taking ownership. Reject an
    // accidental interactive invocation without a bootstrap socket.
    let pipe = unsafe {
        let fd = libc::fcntl(descriptor, libc::F_DUPFD_CLOEXEC, 5);
        if fd == -1 {
            return Err("missing bootstrap channel".into());
        }
        libc::close(descriptor);
        UnixStream::from_raw_fd(fd)
    };
    pipe.peer_addr()?;
    Ok(pipe)
}

pub fn exec_proxy() -> Result<u8> {
    exec::proxy()
}

pub fn boot() -> Result<u8> {
    let pipe = inherited(3)?;
    let result = prepare(&pipe);
    match result {
        Err(e) => {
            let _ = control::reply(&pipe, Err(e.to_string()));
            Ok(1)
        }
        Ok(mut sandbox) => {
            let result = sandbox.run(pipe);
            sandbox.finish(&result)?;
            result
        }
    }
}

fn prepare(pipe: &UnixStream) -> Result<sandbox::Sandbox> {
    let mut init: Init = serde_json::from_reader(pipe)?;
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
    let mut record = Record::new(state, init.launch.backend)?;
    record.poststart = std::mem::take(&mut init.spec.hooks.poststart);
    record.poststop = std::mem::take(&mut init.spec.hooks.poststop);
    dir.save(&record)?;
    sandbox::Sandbox::prepare(init, dir, record)
}
