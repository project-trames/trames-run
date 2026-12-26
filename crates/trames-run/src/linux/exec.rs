// SPDX-License-Identifier: GPL-3.0-or-later
//! Engine exec uses one already connected stream and one waitable transport
//! process per detached command. PID 1 and the session scheduler stay in place.
use super::{
    control, rootfs,
    state::{self, Directory},
};
use crate::{cli::Cli, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Read, Write},
    os::{fd::AsFd, unix::net::UnixStream},
    path::PathBuf,
    process,
    time::Duration,
};
use trames_cli_common::{
    exec::{self as streams, relay},
    signals::Signals,
    terminal::window_size,
};
use trames_host::exec::{self as transport, Admission, Request, ADMIT_MAGIC, LIMIT};
use trames_linux::{HostAttributes, HostSpawn};
use trames_oci::{Operation, Process};

#[derive(Serialize, Deserialize)]
enum Context {
    Inherit,
    Numeric(u32, Option<u32>, Option<String>),
    Process(Box<Process>),
}

#[derive(Serialize, Deserialize)]
struct Start {
    admission: Admission,
    console_socket: Option<PathBuf>,
}

pub(super) fn configure(context: serde_json::Value, launch: &mut HostSpawn) -> Result {
    let context: Context = serde_json::from_value(context)?;
    match context {
        Context::Inherit => (),
        Context::Numeric(uid, gid, cwd) => {
            let gid = gid.unwrap_or(launch.vfs.credentials.egid);
            if uid == u32::MAX || gid == u32::MAX {
                return Err("invalid numeric identity".into());
            }
            transport::set_identity(&mut launch.vfs, uid, gid);
            if let Some(cwd) = cwd {
                launch.vfs.chdir(cwd.as_bytes())?;
            }
        }
        Context::Process(mut p) => {
            // Only argv travels in the common launch envelope. The OCI
            // environment replaces the init environment, even when empty.
            p.args = launch
                .argv
                .iter()
                .map(|a| String::from_utf8(a.clone()))
                .collect::<std::result::Result<_, _>>()?;
            p.validate()?;
            rootfs::apply_process(&mut launch.vfs, &p)?;
            launch.environment = p.env.into_iter().map(String::into_bytes).collect();
            let mut attrs = HostAttributes {
                oom_score_adj: p.oom_score_adj,
                ..Default::default()
            };
            for limit in p.rlimits {
                attrs
                    .limits
                    .push((limit.resource()?, (limit.soft, limit.hard)));
            }
            launch.process.set_attributes(attrs)?;
        }
    }
    Ok(())
}

fn start(cli: &mut Cli) -> Result<Start> {
    let mut request = Request {
        argv: std::mem::take(&mut cli.args),
        environment: std::mem::take(&mut cli.env),
        cwd: cli.cwd.take(),
        user: cli.user.take(),
        tty: cli.tty,
        size: window_size(),
    };
    if request
        .cwd
        .as_deref()
        .is_some_and(|s| !trames_oci::absolute(s))
    {
        return Err("--cwd must be absolute".into());
    }
    let context = if let Some(path) = &cli.process {
        let mut p: Process = serde_json::from_slice(&fs::read(path)?)?;
        p.validate()?;
        request.argv = std::mem::take(&mut p.args);
        request.tty = p.terminal;
        request.size = p.console_size.map(|s| (s.height, s.width)).or(request.size);
        Context::Process(Box::new(p))
    } else if let Some(value) = request
        .user
        .as_deref()
        .filter(|s| s.contains(':') || s.bytes().all(|b| b.is_ascii_digit()))
    {
        let (uid, gid) = value
            .split_once(':')
            .map_or((value, None), |(u, g)| (u, Some(g)));
        let context = Context::Numeric(
            uid.parse()?,
            gid.map(str::parse).transpose()?,
            request.cwd.take(),
        );
        request.user = None;
        context
    } else {
        Context::Inherit
    };
    if cli.launch.console_socket.is_some() && !(request.tty && cli.detach) {
        return Err("exec --console-socket requires a detached terminal".into());
    }
    if request.tty && cli.detach && cli.launch.console_socket.is_none() {
        return Err("detached terminal requires --console-socket".into());
    }
    Ok(Start {
        admission: Admission {
            request,
            context: serde_json::to_value(context)?,
        },
        console_socket: cli.launch.console_socket.take(),
    })
}

pub fn exec(dir: &Directory, mut cli: Cli) -> Result<u8> {
    dir.record()?.state.status.transition(Operation::Exec)?;
    let start = start(&mut cli)?;
    let endpoint = UnixStream::connect(transport::path(&dir.entry("control.sock")))?;
    if !cli.detach {
        return run(start, endpoint, |result| {
            if let Err(message) = result {
                eprintln!("trames-run: {message}");
            } else if let Some(path) = &cli.pid_file {
                state::atomic_write(path, process::id().to_string().as_bytes())?;
            }
            Ok(())
        });
    }
    let (mut child, mut pipe) = super::spawn_session("__exec", Some(&endpoint))?;
    drop(endpoint);
    let result = super::send_init(&mut pipe, &start).and_then(|()| {
        if let Some(path) = &cli.pid_file {
            state::atomic_write(path, child.id().to_string().as_bytes())?;
        }
        Ok(())
    });
    if let Err(e) = result {
        super::reap(&mut child);
        return Err(e);
    }
    Ok(0)
}

pub fn proxy() -> Result<u8> {
    let mut pipe = Some(super::inherited(3)?);
    let result = (|| {
        let endpoint = super::inherited(4)?;
        let start = serde_json::from_reader(pipe.as_ref().unwrap())?;
        run(start, endpoint, |result| {
            control::reply(&pipe.take().unwrap(), result)?;
            Ok(())
        })
    })();
    if let Some(pipe) = pipe {
        let msg = result
            .as_ref()
            .err()
            .map_or_else(|| "exec failed before admission".into(), |e| e.to_string());
        let _ = control::reply(&pipe, Err(msg));
        return Ok(1);
    }
    result
}

fn run(
    start: Start,
    mut endpoint: UnixStream,
    admitted: impl FnOnce(std::result::Result<(), String>) -> Result,
) -> Result<u8> {
    let mut request = start.admission;
    if let Some(path) = &start.console_socket {
        let size = request
            .request
            .size
            .map(|(height, width)| trames_oci::ConsoleSize { height, width });
        super::console::attach(path, size)?;
        request.request.size = window_size().or(request.request.size);
    }
    let signals = Signals::install()?;
    let bytes = serde_json::to_vec(&request)?;
    if bytes.len() > LIMIT {
        return Err("exec request exceeds the transport limit".into());
    }
    endpoint.set_write_timeout(Some(Duration::from_secs(30)))?;
    endpoint.set_read_timeout(Some(Duration::from_secs(60)))?;
    endpoint.write_all(ADMIT_MAGIC)?;
    endpoint.write_all(&(bytes.len() as u32).to_be_bytes())?;
    endpoint.write_all(&bytes)?;
    // Read exactly one acknowledgement. Even an immediate exit may already
    // have output and a wait status queued behind this frame.
    let mut header = [0; 5];
    endpoint.read_exact(&mut header)?;
    let n = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
    if n > LIMIT {
        return Err("invalid exec handshake length".into());
    }
    let mut message = vec![0; n];
    endpoint.read_exact(&mut message)?;
    if header[0] == 4 {
        let mut status = [0; 9];
        endpoint.read_exact(&mut status)?;
        if status[..5] != [3, 0, 0, 0, 4] {
            return Err("missing exec failure status".into());
        }
        let errno = i32::from_be_bytes(status[5..].try_into().unwrap());
        admitted(Err(String::from_utf8_lossy(&message).into_owned()))?;
        return Ok(if matches!(errno, -2 | -20) { 127 } else { 126 });
    }
    if header[0] != 5 || n != 4 || message == [0; 4] {
        return Err("exec process was not admitted".into());
    }
    endpoint.set_read_timeout(None)?;
    let input = fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
    admitted(Ok(()))?;
    let request = streams::Request {
        tty: request.request.tty,
        size: request.request.size,
        ..Default::default()
    };
    Ok(relay(
        endpoint,
        &request,
        input,
        &mut io::stdout(),
        &mut io::stderr(),
        None,
        Some(&signals),
    )?)
}
