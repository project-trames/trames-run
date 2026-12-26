// SPDX-License-Identifier: GPL-3.0-or-later
//! Reuse the existing binary, full-duplex TRMEXEC1 client and HostSpawn.
use super::state::Directory;
use crate::{cli::Cli, Result};
use trames_cli_common::{
    exec::{run, Request},
    terminal::window_size,
};
use trames_oci::Operation;

pub fn exec(dir: &Directory, cli: Cli) -> Result<u8> {
    dir.record()?.state.status.transition(Operation::Exec)?;
    if cli.detach
        || cli.pid_file.is_some()
        || cli.launch.console_socket.is_some()
        || cli.process.is_some()
    {
        return Err("unsupported exec process option".into());
    }
    if cli.cwd.as_deref().is_some_and(|s| !trames_oci::absolute(s)) {
        return Err("--cwd must be absolute".into());
    }
    Ok(run(
        &dir.entry("control.sock"),
        Request {
            argv: cli.args,
            environment: cli.env,
            cwd: cli.cwd,
            tty: cli.tty,
            size: window_size(),
            user: cli.user,
        },
    )?)
}
