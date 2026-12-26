// SPDX-License-Identifier: GPL-3.0-or-later
//! The engine supplies an unpacked directory. Only the embedding grants
//! native paths. Every destination, cwd and executable is resolved by VFS.
use super::Init;
use crate::{cli::Network, Result};
use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
    sync::Arc,
};
use trames_oci::{Mount, Process, Resources, Spec};
use trames_vfs::{Credentials, DeviceGrant, Errno, NetworkMode, Vfs, AT_FDCWD};

/// Resolve the caller's source once. Classify the inode without activating
/// devices/FIFOs, and reopen only this pinned object with the required access.
fn grant(path: &Path, readonly: bool, directory_only: bool) -> Result<(File, bool)> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: all-zero is the extensible open_how initialization required by Linux.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_NO_MAGICLINKS;
    // SAFETY: live C string and a fully initialized open_how of the stated length.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD,
            name.as_ptr(),
            &how,
            std::mem::size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(format!(
            "open grant {}: {}",
            path.display(),
            io::Error::last_os_error()
        )
        .into());
    }
    // SAFETY: openat2 returned a new descriptor owned by this call.
    let pin = unsafe { File::from_raw_fd(fd as i32) };
    let meta = pin.metadata()?;
    if !meta.is_dir() && (directory_only || !meta.is_file()) {
        return Err(format!("unsupported source type {}", path.display()).into());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(!readonly && meta.is_file())
        .open(format!("/proc/self/fd/{}", pin.as_raw_fd()))?;
    Ok((file, meta.is_dir()))
}

pub fn prepare(init: &Init) -> Result<Vfs> {
    let spec = &init.spec;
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
        credentials(p)?;
    }
    let mut vfs = Vfs::default();
    vfs.set_umask(0);
    if let Some(p) = &spec.process {
        for limit in &p.rlimits {
            if limit.resource()? == 7 && limit.hard > u64::from(vfs.descriptor_ceiling().get()) {
                return Err("RLIMIT_NOFILE exceeds guest nr_open".into());
            }
        }
    }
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
    for (name, value) in &spec.linux.sysctl {
        let file = format!("/proc/sys/{}", name.replace('.', "/"));
        write_control(&mut vfs, &file, value)?;
    }
    resources(
        &mut vfs,
        &spec.linux.resources,
        spec.linux.cgroups_path.as_deref(),
    )?;
    if spec.linux.namespaces.iter().any(|ns| ns.kind == "cgroup") {
        vfs.unshare_cgroup()?;
    }
    vfs.mkdir_at(AT_FDCWD, b"/rootfs", 0o755)?;
    let source = init.bundle.join(&spec.root.path);
    let (root, _) = grant(&source, spec.root.readonly, true)?;
    vfs.mount_host_file(b"/rootfs", root, spec.root.readonly)
        .map_err(|e| format!("root.path {}: {e}", source.display()))?;
    vfs.chroot(b"/rootfs")?;
    vfs.chdir(b"/")?;
    for mount in &spec.mounts {
        attach(&mut vfs, mount).map_err(|e| format!("mount {}: {e}", mount.destination))?;
    }
    devices(&mut vfs, spec)?;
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

fn resources(v: &mut Vfs, r: &Resources, placement: Option<&str>) -> Result {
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
    if let Some(shares) = r.cpu.shares.filter(|s| *s != 0) {
        if !controllers.contains(&"+cpu") {
            controllers.push("+cpu");
        }
        let weight = 1 + (shares - 2) * 9999 / 262142;
        limits.push(("cpu.weight", weight.to_string()));
    }
    for (key, list) in [("cpuset.cpus", &r.cpu.cpus), ("cpuset.mems", &r.cpu.mems)] {
        if let Some(mask) = list.as_ref().filter(|s| !s.is_empty()) {
            if !controllers.contains(&"+cpuset") {
                controllers.push("+cpuset");
            }
            limits.push((key, mask.clone()));
        }
    }
    // The engine's path names a node inside this sandbox. It is never
    // concatenated with, or written to, the host's cgroup filesystem.
    let path = placement.filter(|s| !s.trim_matches('/').is_empty());
    if limits.is_empty() && path.is_none() {
        return Ok(());
    }
    let mut group = "/sys/fs/cgroup".to_owned();
    let enable = controllers.join(" ");
    for name in path
        .unwrap_or("container")
        .split('/')
        .filter(|s| !s.is_empty())
    {
        if !enable.is_empty() {
            write_control(v, &format!("{group}/cgroup.subtree_control"), &enable)?;
        }
        group.push('/');
        group.push_str(name);
        v.mkdir_at(AT_FDCWD, group.as_bytes(), 0o755)?;
    }
    for (file, value) in limits {
        write_control(v, &format!("{group}/{file}"), &value)?;
    }
    write_control(v, &format!("{group}/cgroup.procs"), "0")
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
            "relatime" => flags = (flags & !(1024 | (1 << 24))) | (1 << 21),
            "strictatime" => flags = (flags & !(1024 | (1 << 21))) | (1 << 24),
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
        let readonly = flags & 1 != 0;
        let (source, is_dir) = grant(Path::new(src), readonly, false)?;
        if is_dir {
            directory(v, &m.destination)?;
        } else if let Err(e) = v.stat_at(AT_FDCWD, dst) {
            if e != Errno(2) {
                return Err(e.into());
            }
            let parent = m.destination.rsplit_once('/').unwrap().0;
            directory(v, parent)?;
            let fd = v.open_at(
                AT_FDCWD,
                dst,
                (libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY) as u32,
                0o644,
            )?;
            v.close(fd)?;
        }
        v.mount_host_file(dst, source, readonly)?;
        if flags & !7 != 0 {
            v.mount(None, dst, None, flags | 4096 | 32 | 2 | 4, None)?;
        }
        return Ok(());
    }
    let kind = m.kind.as_deref().ok_or("missing mount type")?;
    // OCI engines use the generic cgroup name for a unified hierarchy too.
    let kind = if kind == "cgroup" { "cgroup2" } else { kind };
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

fn devices(v: &mut Vfs, spec: &Spec) -> Result {
    // Authorize virtual devices only. A wildcard permission can never create
    // a host device grant. Apply OCI changes in order for each exposed number.
    let mut numbers = std::collections::BTreeSet::new();
    for minor in [3, 5, 7, 8, 9] {
        numbers.insert((false, 1, Some(minor)));
    }
    numbers.insert((false, 5, Some(0)));
    numbers.insert((false, 5, Some(2)));
    for major in 136..=143 {
        numbers.insert((false, major, None));
    }
    if spec.process.as_ref().is_some_and(|p| p.terminal) {
        numbers.insert((false, 5, Some(1)));
        if matches!(v.stat_at(AT_FDCWD, b"/dev/console"), Err(Errno(2))) {
            v.symlink_at(b"/dev/tty", AT_FDCWD, b"/dev/console")?;
        }
    }

    for dev in &spec.linux.devices {
        let mode = match dev.kind.as_str() {
            "c" | "u" => 0o20000,
            "b" => 0o60000,
            "p" => 0o10000,
            _ => return Err("invalid device type".into()),
        };
        if mode != 0o10000 {
            numbers.insert((mode == 0o60000, dev.major, Some(dev.minor)));
        }
        let path = dev.path.as_bytes();
        directory(v, dev.path.rsplit_once('/').unwrap().0)?;
        let encoded = (dev.major << 8) | (dev.minor & 0xff) | ((dev.minor & !0xff) << 12);
        v.mknod_at(
            AT_FDCWD,
            path,
            mode | dev.file_mode.unwrap_or(0o666),
            encoded.into(),
        )
        .map_err(|e| format!("create virtual device {}: {e}", dev.path))?;
        if dev.uid.is_some() || dev.gid.is_some() {
            v.chown_at(
                AT_FDCWD,
                path,
                dev.uid.unwrap_or(0),
                dev.gid.unwrap_or(0),
                true,
            )?;
        }
    }
    let mut grants = Vec::new();
    for (block, major, minor) in numbers {
        let base = DeviceGrant {
            allow: true,
            block,
            major,
            minor,
            access: 7,
        };
        grants.push(base);
        for r in &spec.linux.resources.devices {
            if r.kind
                .as_deref()
                .is_some_and(|k| k != "a" && (k == "b") != block)
                || r.major.is_some_and(|n| n >= 0 && n != i64::from(major))
            {
                continue;
            }
            let selected = r.minor.and_then(|n| u32::try_from(n).ok());
            if minor.zip(selected).is_some_and(|(a, b)| a != b) {
                continue;
            }
            grants.push(DeviceGrant {
                allow: r.allow,
                minor: minor.or(selected),
                access: r.access_mask()?,
                ..base
            });
        }
    }
    v.seal_device_grants(grants)?;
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

pub fn apply_process(v: &mut Vfs, p: &Process) -> Result {
    let mut c = credentials(p)?;
    if v.credentials.caps.no_new_privs.get() {
        c.caps.no_new_privs.set();
    }
    c.user_namespace = v.credentials.user_namespace.clone();
    c.landlock = v.credentials.landlock.clone();
    v.credentials = c;
    v.set_umask(p.user.umask.unwrap_or(0o022));
    v.chdir(p.cwd.as_bytes())
        .map_err(|e| format!("cwd {}: {e}", p.cwd))?;
    Ok(())
}

pub fn process(v: &mut Vfs, p: &Process) -> Result<(Arc<trames_vfs::ExecutableFile>, Vec<String>)> {
    apply_process(v, p)?;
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
