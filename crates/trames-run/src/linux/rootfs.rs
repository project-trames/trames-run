// SPDX-License-Identifier: GPL-3.0-or-later
//! The engine supplies an unpacked directory. Only the embedding grants
//! native paths. Every destination, cwd and executable is resolved by VFS.
use super::Init;
use crate::{cli::Network, Result};
use std::{path::Path, sync::Arc};
use trames_oci::{Mount, Process, Resources, Spec};
use trames_vfs::{Credentials, Errno, NetworkMode, Vfs, AT_FDCWD};

pub fn prepare(init: &Init) -> Result<Vfs> {
    let spec = &init.spec;
    if spec
        .linux
        .cgroups_path
        .as_ref()
        .is_some_and(|s| !s.is_empty())
    {
        return Err("host cgroupsPath requires a delegated cgroup".into());
    }
    if spec
        .linux
        .rootfs_propagation
        .as_deref()
        .is_some_and(|s| !matches!(s, "" | "private" | "rprivate"))
    {
        return Err("only private rootfs propagation is supported".into());
    }
    for ns in &spec.linux.namespaces {
        if ns.path.as_ref().is_some_and(|s| !s.is_empty())
            || matches!(ns.kind.as_str(), "user" | "time")
        {
            return Err(format!("unsupported {} namespace configuration", ns.kind).into());
        }
    }
    if let Some(p) = &spec.process {
        if !p.rlimits.is_empty() {
            return Err("process.rlimits not supported".into());
        }
        credentials(p)?;
    }
    let mut vfs = Vfs::default();
    match init.launch.network {
        Network::None => vfs.configure_local_fabric(NetworkMode::Loopback)?,
        Network::Virtual => vfs.configure_local_fabric(NetworkMode::Outbound)?,
        Network::Direct => vfs.configure_network(NetworkMode::Outbound)?,
        Network::Host => vfs.configure_network(NetworkMode::Full)?,
        Network::Sandbox => {
            return Err("sandbox network requires an authorized packet interface".into())
        }
    }
    vfs.set_runtime_info(1, Default::default());
    if let Some(name) = &spec.hostname {
        vfs.set_uts_name(false, name.as_bytes())?;
    }
    if let Some(name) = &spec.domainname {
        vfs.set_uts_name(true, name.as_bytes())?;
    }
    resources(&mut vfs, &spec.linux.resources)?;
    vfs.mkdir_at(AT_FDCWD, b"/rootfs", 0o755)?;
    let source = init.bundle.join(&spec.root.path);
    vfs.mount_host(b"/rootfs", &source, spec.root.readonly)
        .map_err(|e| format!("root.path {}: {e}", source.display()))?;
    vfs.chroot(b"/rootfs")?;
    vfs.chdir(b"/")?;
    for mount in &spec.mounts {
        attach(&mut vfs, mount).map_err(|e| format!("mount {}: {e}", mount.destination))?;
    }
    protect(&mut vfs, spec)?;
    Ok(vfs)
}

fn write_control(v: &mut Vfs, path: &str, value: &str) -> Result {
    let fd = v
        .open_at(AT_FDCWD, path.as_bytes(), 1, 0)
        .map_err(|e| format!("{path}: {e}"))?;
    let written = v
        .write(fd, value.as_bytes())
        .map_err(|e| format!("{path}={value}: {e}"))?;
    v.close(fd)?;
    if written != value.len() {
        return Err(format!("short write to {path}").into());
    }
    Ok(())
}

fn resources(v: &mut Vfs, r: &Resources) -> Result {
    let mut controllers = vec![];
    let mut limits = vec![];
    if let Some(pids) = &r.pids {
        if pids.limit == 0 {
            return Err("linux.resources.pids.limit leaves no room for PID 1".into());
        }
        if pids.limit > 0 {
            controllers.push("+pids");
            limits.push(("pids.max", pids.limit.to_string()));
        }
    }
    if r.cpu.quota.is_some() || r.cpu.period.is_some() {
        controllers.push("+cpu");
        let quota = r
            .cpu
            .quota
            .filter(|&v| v > 0)
            .map_or("max".into(), |v| v.to_string());
        limits.push((
            "cpu.max",
            format!("{quota} {}", r.cpu.period.unwrap_or(100000)),
        ));
    }
    if let Some(limit) = r.memory.limit.filter(|v| *v > 0) {
        controllers.push("+memory");
        limits.push(("memory.max", limit.to_string()));
    }
    if limits.is_empty() {
        return Ok(());
    }
    write_control(
        v,
        "/sys/fs/cgroup/cgroup.subtree_control",
        &controllers.join(" "),
    )?;
    v.mkdir_at(AT_FDCWD, b"/sys/fs/cgroup/container", 0o755)?;
    for (file, value) in limits {
        write_control(v, &format!("/sys/fs/cgroup/container/{file}"), &value)?;
    }
    write_control(v, "/sys/fs/cgroup/container/cgroup.procs", "0")
}

fn directory(v: &mut Vfs, path: &str) -> Result {
    let mut part = String::new();
    for name in path.split('/').filter(|s| !s.is_empty() && *s != ".") {
        part.push('/');
        part.push_str(name);
        match v.stat_at_flags(AT_FDCWD, part.as_bytes(), true) {
            Ok(_) => (),
            Err(Errno(2)) => v.mkdir_at(AT_FDCWD, part.as_bytes(), 0o755)?,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn attach(v: &mut Vfs, m: &Mount) -> Result {
    let mut flags = 0u64;
    let mut data = vec![];
    let mut bind = m.kind.as_deref() == Some("bind");
    for opt in &m.options {
        match opt.as_str() {
            "defaults" | "private" | "rprivate" => (),
            "bind" | "rbind" => bind = true,
            "ro" => flags |= 1,
            "rw" => flags &= !1,
            "nosuid" => flags |= 2,
            "suid" => flags &= !2,
            "nodev" => flags |= 4,
            "dev" => flags &= !4,
            "noexec" => flags |= 8,
            "exec" => flags &= !8,
            "noatime" => flags |= 1024,
            "nodiratime" => flags |= 2048,
            "relatime" => flags |= 1 << 21,
            other => data.push(other),
        }
    }
    let dst = m.destination.as_bytes();
    if bind {
        if !data.is_empty() {
            return Err(format!("unsupported bind options {data:?}").into());
        }
        let src = m.source.as_deref().ok_or("missing bind source")?;
        if !Path::new(src).is_absolute() {
            return Err("bind source must be absolute".into());
        }
        if !Path::new(src).is_dir() {
            return Err("bind source is not a directory".into());
        }
        directory(v, &m.destination)?;
        v.mount_host(dst, src, flags & 1 != 0)?;
        if flags & !7 != 0 {
            v.mount(None, dst, None, flags | 4096 | 32 | 2 | 4, None)?;
        }
        return Ok(());
    }
    let kind = m.kind.as_deref().ok_or("missing mount type")?;
    if !matches!(
        kind,
        "proc" | "sysfs" | "devpts" | "tmpfs" | "mqueue" | "cgroup2"
    ) {
        return Err(format!("unsupported filesystem {kind}").into());
    }
    directory(v, &m.destination)?;
    let options = data.join(",");
    v.mount(
        m.source.as_deref().map(str::as_bytes),
        dst,
        Some(kind.as_bytes()),
        flags,
        (!options.is_empty()).then_some(options.as_bytes()),
    )?;
    if dst == b"/dev" && kind == "tmpfs" {
        for (name, major, minor) in [
            ("null", 1, 3),
            ("zero", 1, 5),
            ("full", 1, 7),
            ("random", 1, 8),
            ("urandom", 1, 9),
            ("tty", 5, 0),
        ] {
            v.mknod_at(
                AT_FDCWD,
                format!("/dev/{name}").as_bytes(),
                0o20666,
                major * 256 + minor,
            )?;
        }
        for (name, link) in [
            ("ptmx", "pts/ptmx"),
            ("fd", "/proc/self/fd"),
            ("stdin", "/proc/self/fd/0"),
            ("stdout", "/proc/self/fd/1"),
            ("stderr", "/proc/self/fd/2"),
        ] {
            v.symlink_at(link.as_bytes(), AT_FDCWD, format!("/dev/{name}").as_bytes())?;
        }
    }
    Ok(())
}

fn protect(v: &mut Vfs, spec: &Spec) -> Result {
    for (mask, paths) in [
        (true, &spec.linux.masked_paths),
        (false, &spec.linux.readonly_paths),
    ] {
        for path in paths {
            let path = path.as_bytes();
            match v.stat_at(AT_FDCWD, path) {
                Err(Errno(2)) => continue,
                Err(e) => return Err(e.into()),
                Ok(_) => (),
            }
            if mask {
                match v.mount(Some(b"tmpfs"), path, Some(b"tmpfs"), 15, Some(b"mode=000")) {
                    Err(Errno(20)) => v.mount(Some(b"/dev/null"), path, None, 4096, None)?,
                    r => r?,
                }
            } else {
                v.mount(Some(path), path, None, 4096, None)?;
                v.mount(None, path, None, 4096 | 32 | 1 | 2 | 4 | 8, None)?;
            }
        }
    }
    Ok(())
}

const CAPS: &[&str] = &[
    "CHOWN",
    "DAC_OVERRIDE",
    "DAC_READ_SEARCH",
    "FOWNER",
    "FSETID",
    "KILL",
    "SETGID",
    "SETUID",
    "SETPCAP",
    "LINUX_IMMUTABLE",
    "NET_BIND_SERVICE",
    "NET_BROADCAST",
    "NET_ADMIN",
    "NET_RAW",
    "IPC_LOCK",
    "IPC_OWNER",
    "SYS_MODULE",
    "SYS_RAWIO",
    "SYS_CHROOT",
    "SYS_PTRACE",
    "SYS_PACCT",
    "SYS_ADMIN",
    "SYS_BOOT",
    "SYS_NICE",
    "SYS_RESOURCE",
    "SYS_TIME",
    "SYS_TTY_CONFIG",
    "MKNOD",
    "LEASE",
    "AUDIT_WRITE",
    "AUDIT_CONTROL",
    "SETFCAP",
    "MAC_OVERRIDE",
    "MAC_ADMIN",
    "SYSLOG",
    "WAKE_ALARM",
    "BLOCK_SUSPEND",
    "AUDIT_READ",
    "PERFMON",
    "BPF",
    "CHECKPOINT_RESTORE",
];
fn caps(list: &[String]) -> Result<u64> {
    let mut mask = 0;
    for name in list {
        let idx = name
            .strip_prefix("CAP_")
            .and_then(|s| CAPS.iter().position(|&k| k == s))
            .ok_or_else(|| format!("unknown capability {name}"))?;
        mask |= 1u64 << idx;
    }
    Ok(mask)
}

fn credentials(p: &Process) -> Result<Credentials> {
    let mut c = Credentials::user(p.user.uid, p.user.gid);
    c.groups = p.user.additional_gids.clone();
    let sets = p.capabilities.clone().unwrap_or_default();
    c.caps.bounding = caps(&sets.bounding)?;
    c.caps.permitted = caps(&sets.permitted)?;
    c.caps.effective = caps(&sets.effective)?;
    c.caps.inheritable = caps(&sets.inheritable)?;
    c.caps.ambient = caps(&sets.ambient)?;
    if c.caps.effective & !c.caps.permitted != 0
        || c.caps.ambient & !(c.caps.permitted & c.caps.inheritable) != 0
    {
        return Err("invalid OCI capability sets".into());
    }
    if p.no_new_privileges {
        c.caps.no_new_privs.set();
    }
    Ok(c)
}

pub fn process(v: &mut Vfs, p: &Process) -> Result<(Arc<trames_vfs::ExecutableFile>, Vec<String>)> {
    let mut c = credentials(p)?;
    c.user_namespace = v.credentials.user_namespace.clone();
    c.landlock = v.credentials.landlock.clone();
    v.credentials = c;
    v.set_umask(p.user.umask.unwrap_or(0o022));
    v.chdir(p.cwd.as_bytes())
        .map_err(|e| format!("cwd {}: {e}", p.cwd))?;
    let name = &p.args[0];
    let open = |file: &str| v.executable_file_at(AT_FDCWD, file.as_bytes(), 0);
    if name.contains('/') {
        return Ok((
            open(name).map_err(|e| format!("execute {name}: {e}"))?,
            p.args.clone(),
        ));
    }
    let path = p
        .env
        .iter()
        .find_map(|s| s.strip_prefix("PATH="))
        .unwrap_or("/bin:/usr/bin");
    let mut failure = Errno(2);
    for entry in path.split(':') {
        let file = if entry.is_empty() {
            name.clone()
        } else {
            format!("{entry}/{name}")
        };
        match open(&file) {
            Ok(image) => {
                // ELF keeps the caller's argv[0]. A shebang interpreter needs
                // the actual script path selected by the PATH search.
                let mut argv = p.args.clone();
                let mut source = trames_vfs::ExecutableRead::new(image.clone())?;
                if source.file_len() >= 2 && source.read_range(0..2)?.as_deref() == Some(b"#!") {
                    argv[0] = file;
                }
                return Ok((image, argv));
            }
            Err(Errno(2 | 20)) => (),
            Err(e) => failure = e,
        }
    }
    Err(format!("execute {name} on PATH: {failure}").into())
}
