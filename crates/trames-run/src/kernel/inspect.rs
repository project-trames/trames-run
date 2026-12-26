// SPDX-License-Identifier: GPL-3.0-or-later
//! Inspection runs on the original kernel owner. Avoid reflecting argv,
//! environment, host identities or filenames from other namespaces.
use super::alloc::collections::BTreeMap;
use super::{Result, String, Vec, Vfs};
use serde::{Deserialize, Serialize};

pub const PS: u8 = 1;
pub const STATS: u8 = 2;

#[derive(Serialize, Deserialize)]
pub struct Process {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    pub gid: u32,
    pub threads: usize,
    pub state: char,
    pub command: String,
}

#[derive(Serialize, Deserialize)]
pub struct Stats {
    pub processes: usize,
    pub threads: usize,
    pub cpus: usize,
    pub cpu_ms: u64,
    pub uptime_ms: u64,
    pub context_switches: u64,
    pub resident_bytes: usize,
    pub memory_limit: Option<usize>,
}

pub fn read(vfs: &Vfs, kind: u8) -> Result<Vec<u8>> {
    if !matches!(kind, PS | STATS) {
        return Err("unknown inspection operation".into());
    }
    let mut resident_bytes = 0;
    let info = vfs
        .session_snapshot((kind == STATS).then_some(&mut resident_bytes))
        .ok_or("task directory unavailable")?;
    let ns = vfs.pid_namespace();
    let user = &vfs.credentials.user_namespace;
    let mut groups = BTreeMap::<u32, usize>::new();
    let mut threads = 0;
    for task in &info.processes {
        let pid = ns.local(task.tgid);
        if pid != 0 {
            threads += 1;
            *groups.entry(pid).or_default() += 1;
        }
    }
    if kind == STATS {
        return Ok(serde_json::to_vec(&Stats {
            processes: groups.len(),
            threads,
            cpus: info.cpu_count,
            // ProcCounters publishes per-CPU usage in 10 ms ticks.
            cpu_ms: info.cpu_user_ticks.saturating_mul(10),
            uptime_ms: info.uptime.as_millis() as u64,
            context_switches: info.context_switches,
            resident_bytes,
            memory_limit: (info.memory_limit > 0).then_some(info.memory_limit),
        })?);
    }
    let mut result = Vec::with_capacity(groups.len());
    for task in info.processes {
        if task.tgid != task.pid {
            continue;
        }
        let pid = ns.local(task.pid);
        let Some(&threads) = groups.get(&pid) else {
            continue;
        };
        result.push(Process {
            pid,
            ppid: ns.local(task.parent),
            threads,
            uid: user.visible(false, task.credentials.euid),
            gid: user.visible(true, task.credentials.egid),
            state: task.state,
            command: String::from_utf8_lossy(&task.command)
                .trim_end_matches('\0')
                .into(),
        });
    }
    result.sort_unstable_by_key(|p| p.pid);
    Ok(serde_json::to_vec(&result)?)
}
