// SPDX-License-Identifier: GPL-3.0-or-later
//! One request per connection. Query only a running owner, without making
//! the bundle supply a shell, ps, executable grants or a visible procfs.
use super::state::Directory;
use crate::{
    kernel::inspect::{Process, Stats, PS, STATS},
    Result,
};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    time::Duration,
};
use trames_host::exec::{self, INSPECT_MAGIC};

fn query(dir: &Directory, op: u8) -> Result<Vec<u8>> {
    let record = dir.record()?;
    if record.state.status != trames_oci::Status::Running {
        return Err("inspection requires a running container".into());
    }
    let mut socket = UnixStream::connect(exec::path(&dir.entry("control.sock")))?;
    socket.set_read_timeout(Some(Duration::from_secs(15)))?;
    socket.write_all(INSPECT_MAGIC)?;
    socket.write_all(&1u32.to_be_bytes())?;
    socket.write_all(&[op])?;
    let mut data = Vec::new();
    loop {
        let mut header = [0; 5];
        socket.read_exact(&mut header)?;
        let n = u32::from_be_bytes(header[1..].try_into()?) as usize;
        if n > exec::LIMIT {
            return Err("oversized inspection frame".into());
        }
        let mut frame = vec![0; n];
        socket.read_exact(&mut frame)?;
        match header[0] {
            1 => data.extend(frame),
            3 if frame == [0; 4] => return Ok(data),
            4 => return Err(String::from_utf8_lossy(&frame).into_owned().into()),
            _ => return Err("unexpected inspection reply".into()),
        }
    }
}

pub fn ps(dir: &Directory, json: bool) -> Result {
    let rows: Vec<Process> = serde_json::from_slice(&query(dir, PS)?)?;
    if json {
        println!(
            "{}",
            serde_json::to_string(&rows.iter().map(|p| p.pid).collect::<Vec<_>>())?
        );
    } else {
        println!("     PID     PPID      UID      GID  THREADS STATE COMMAND");
        for p in rows {
            let command = p.command.replace(char::is_control, "?");
            println!(
                "{:>8} {:>8} {:>8} {:>8} {:>8} {:>5} {}",
                p.pid, p.ppid, p.uid, p.gid, p.threads, p.state, command
            );
        }
    }
    Ok(())
}
pub fn stats(dir: &Directory, json: bool) -> Result {
    let data = query(dir, STATS)?;
    let row: Stats = serde_json::from_slice(&data)?;
    if json {
        println!("{}", serde_json::to_string(&row)?);
    } else {
        let limit = row
            .memory_limit
            .map_or_else(|| "-".into(), |n| n.to_string());
        println!("PROCESSES THREADS CPUS CPU_MS UPTIME_MS SWITCHES RESIDENT_BYTES MEMORY_LIMIT");
        println!(
            "{} {} {} {} {} {} {} {}",
            row.processes,
            row.threads,
            row.cpus,
            row.cpu_ms,
            row.uptime_ms,
            row.context_switches,
            row.resident_bytes,
            limit
        );
    }
    Ok(())
}
