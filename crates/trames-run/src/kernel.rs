// SPDX-License-Identifier: GPL-3.0-or-later
//! One OCI policy implementation for the Hosted and freestanding Session.
//! Neither host file names nor host syscalls confer authority here. Each
//! attachment consumes a previously opened capability in declaration order.
#![cfg_attr(target_os = "none", no_std)]
extern crate alloc;
use self::alloc::{
    borrow::ToOwned,
    boxed::Box,
    collections::BTreeSet,
    format,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use serde::{Deserialize, Serialize};
use trames_host::exec as transport;
use trames_linux::{HostAttributes, HostSpawn};
use trames_oci::{IdMapping, Mount, Process, Resources, Spec};
use trames_session::{seccomp, ProcessPolicy};
use trames_vfs::{Credentials, DeviceGrant, Errno, UserNamespace, Vfs, AT_FDCWD};

type Result<T = ()> = core::result::Result<T, Box<dyn core::error::Error>>;

#[path = "kernel/hooks.rs"]
pub mod hooks;
#[path = "kernel/inspect.rs"]
pub mod inspect;

pub trait Grants {
    fn mount(&mut self, vfs: &mut Vfs, target: &[u8], readonly: bool) -> Result;
    fn is_directory(&self) -> Result<bool>;
}

pub fn process_policy(spec: &trames_oci::Spec) -> Result<ProcessPolicy> {
    let mut policy = ProcessPolicy::default();
    if let Some(p) = &spec.process {
        policy.oom_score_adj = p.oom_score_adj;
        for r in &p.rlimits {
            policy.limits.push((r.resource()?, (r.soft, r.hard)));
        }
    }
    if let Some(profile) = &spec.linux.seccomp {
        #[cfg(target_arch = "aarch64")]
        let abi = trames_oci::seccomp::Abi::Aarch64;
        #[cfg(target_arch = "x86_64")]
        let abi = trames_oci::seccomp::Abi::Amd64;
        if abi.audit() != seccomp::ARCH {
            return Err("guest audit architecture mismatch".into());
        }
        let code = profile
            .compile(abi)?
            .into_iter()
            .map(|i| seccomp::Instruction {
                code: i.code,
                yes: i.yes,
                no: i.no,
                value: i.value,
            })
            .collect();
        let filter = Arc::new(seccomp::Filter::validate(code)?);
        let published = seccomp::Published::new(Default::default());
        published.install(&filter)?;
        policy.seccomp = published.current().clone();
    }
    Ok(policy)
}
#[derive(Serialize, Deserialize)]
pub enum Context {
    Inherit,
    Numeric(u32, Option<u32>, Option<String>),
    Process(Box<Process>),
}

pub fn configure(context: serde_json::Value, launch: &mut HostSpawn) -> Result {
    let context: Context = serde_json::from_value(context)?;
    let mut attrs = HostAttributes {
        external_parent: true,
        ..Default::default()
    };
    match context {
        Context::Inherit => (),
        Context::Numeric(uid, gid, cwd) => {
            let ns = &launch.vfs.credentials.user_namespace;
            let gid = match gid {
                Some(id) => mapped(ns, true, id)?,
                None => launch.vfs.credentials.egid,
            };
            let global = mapped(ns, false, uid)?;
            transport::set_identity(&mut launch.vfs, global, gid);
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
                .collect::<core::result::Result<_, _>>()?;
            p.validate()?;
            apply_process(&mut launch.vfs, &p)?;
            launch.environment = p.env.into_iter().map(String::into_bytes).collect();
            attrs.oom_score_adj = p.oom_score_adj;
            for limit in p.rlimits {
                attrs
                    .limits
                    .push((limit.resource()?, (limit.soft, limit.hard)));
            }
        }
    }
    launch.process.set_attributes(attrs)?;
    Ok(())
}

pub fn validate(spec: &Spec) -> Result {
    if spec
        .linux
        .rootfs_propagation
        .as_deref()
        .is_some_and(|s| !matches!(s, "" | "private" | "rprivate"))
    {
        return Err("only private rootfs propagation is supported".into());
    }
    for ns in &spec.linux.namespaces {
        if ns.path.as_ref().is_some_and(|s| !s.is_empty()) || ns.kind == "time" {
            return Err(format!("unsupported {} namespace configuration", ns.kind).into());
        }
    }
    if let Some(p) = &spec.process {
        credentials(p, &UserNamespace::default())?;
    }
    Ok(())
}

pub struct Mounts {
    pub root: Vfs,
    pub staging: Option<Vfs>,
    pub memory_limits: trames_session::MemoryLimits,
}

/// A Guest with placement, a memory limit or v2 controls applies them before
/// acknowledging creation. Retain deferred boot for a plain bundle.
pub fn prepare_guest_early(spec: &Spec) -> bool {
    let r = &spec.linux.resources;
    !spec.hooks.create_container.is_empty()
        || !r.unified.is_empty()
        || r.memory.limit.is_some_and(|v| v > 0)
        || [&r.cpu.cpus, &r.cpu.mems]
            .into_iter()
            .any(|s| s.as_ref().is_some_and(|s| !s.is_empty()))
}

pub fn prepare(mut vfs: Vfs, spec: &Spec, grants: &mut impl Grants, cpus: usize) -> Result<Mounts> {
    vfs.set_umask(0);
    if let Some(p) = &spec.process {
        for limit in &p.rlimits {
            if limit.resource()? == 7 && limit.hard > u64::from(vfs.descriptor_ceiling().get()) {
                return Err("RLIMIT_NOFILE exceeds guest nr_open".into());
            }
        }
    }
    // cpuset writes happen before the first task refresh. The topology
    // here must match the active slots, including a reduced Guest image.
    vfs.set_runtime_info(
        1,
        trames_vfs::RuntimeInfo {
            cpu_count: cpus,
            ..Default::default()
        },
    );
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
    let total = resources(
        &mut vfs,
        &spec.linux.resources,
        spec.linux.cgroups_path.as_deref(),
    )?;
    let memory_limits = trames_session::MemoryLimits::configured(None, total)?;
    if spec.linux.namespaces.iter().any(|ns| ns.kind == "cgroup") {
        vfs.unshare_cgroup()?;
    }
    // The parent kernel prepares all mounts using namespace root's
    // global identity. Only the final process views enter the new namespace.
    let user = if !spec.linux.uid_mappings.is_empty() {
        let ns = vfs.mapped_user_namespace(
            IdMapping::table(&spec.linux.uid_mappings).as_bytes(),
            IdMapping::table(&spec.linux.gid_mappings).as_bytes(),
        )?;
        let mut setup = Credentials::user(mapped(&ns, false, 0)?, mapped(&ns, true, 0)?);
        setup.user_namespace = vfs.credentials.user_namespace.clone();
        setup.caps = vfs.credentials.caps.clone();
        vfs.credentials = setup;
        Some(ns)
    } else {
        None
    };
    vfs.mkdir_at(AT_FDCWD, b"/rootfs", 0o755)?;
    grants.mount(&mut vfs, b"/rootfs", spec.root.readonly)?;

    // Keep a separate fs context rooted at the staging tree until create
    // hooks finish. Both contexts refer to the very same mount namespace.
    let mut staging = (!spec.hooks.create_container.is_empty()).then(|| vfs.clone());
    vfs.chroot(b"/rootfs")?;
    vfs.chdir(b"/")?;
    for mount in &spec.mounts {
        attach(&mut vfs, mount, grants, user.as_ref())
            .map_err(|e| format!("mount {}: {e}", mount.destination))?;
    }
    devices(&mut vfs, spec)?;
    protect(&mut vfs, spec)?;
    if let Some(setup) = &mut staging {
        hooks::prepare(setup, grants, &spec.hooks.create_container)?;
    }
    if let Some(ns) = user {
        vfs.credentials.enter_user_namespace(ns.clone());
        if let Some(view) = &mut staging {
            view.credentials.enter_user_namespace(ns);
        }
    }
    Ok(Mounts {
        root: vfs,
        staging,
        memory_limits,
    })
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

fn resources(v: &mut Vfs, r: &Resources, placement: Option<&str>) -> Result<Option<usize>> {
    let mut limits = vec![];
    if let Some(pids) = &r.pids {
        if pids.limit > 0 {
            limits.push(("pids.max", pids.limit.to_string()));
        }
    }
    if r.cpu.quota.is_some() || r.cpu.period.is_some() {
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
        limits.push(("memory.max", limit.to_string()));
    }
    if let Some(shares) = r.cpu.shares.filter(|s| *s != 0) {
        let weight = 1 + (shares - 2) * 9999 / 262142;
        limits.push(("cpu.weight", weight.to_string()));
    }
    for (key, list) in [("cpuset.cpus", &r.cpu.cpus), ("cpuset.mems", &r.cpu.mems)] {
        if let Some(mask) = list.as_ref().filter(|s| !s.is_empty()) {
            limits.push((key, mask.clone()));
        }
    }
    limits.extend(r.unified.iter().map(|(k, v)| (k.as_str(), v.clone())));
    // The engine's path names a node inside this sandbox. It is never
    // concatenated with, or written to, the host's cgroup filesystem.
    let path = placement.filter(|s| !s.trim_matches('/').is_empty());
    if limits.is_empty() && path.is_none() {
        return Ok(None);
    }
    let mut group = "/sys/fs/cgroup".to_owned();
    let controllers: BTreeSet<_> = limits
        .iter()
        .filter_map(|(name, _)| name.split_once('.'))
        .map(|(controller, _)| controller)
        .filter(|c| *c != "cgroup")
        .collect();
    let enable = controllers
        .iter()
        .map(|c| format!("+{c}"))
        .collect::<Vec<_>>()
        .join(" ");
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
    let mut total = None;
    for (file, value) in limits {
        let path = format!("{group}/{file}");
        if file == "io.max" {
            // The unified form can contain multiple device commands.
            for line in value.lines() {
                write_control(v, &path, line.trim())?;
            }
        } else {
            write_control(v, &path, &value)?;
        }
        if matches!(file, "memory.max" | "pids.max") {
            // Use the kernel's accepted value, including page rounding and
            // the "max" sentinel, for the Session and hook memory budgets.
            let fd = v.open_at(AT_FDCWD, path.as_bytes(), 0, 0)?;
            let data = v.read(fd, 64)?;
            v.close(fd)?;
            let actual = core::str::from_utf8(&data)?.trim();
            if actual == "0" {
                return Err(format!("{path} leaves no room for PID 1").into());
            }
            if file == "memory.max" && actual != "max" {
                total = Some(actual.parse()?);
            }
        }
    }
    write_control(v, &format!("{group}/cgroup.procs"), "0")?;
    Ok(total)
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

fn options(m: &Mount) -> (bool, u64, Vec<&str>) {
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
    // Rootless bundles commonly spell the read-only sysfs mount as
    // a recursive bind. Resolve this exact pseudo-filesystem alias inside
    // the guest. Never open the host's /sys for that request.
    if bind && system_view(m, flags) {
        bind = false;
    }
    (bind, flags, data)
}

fn system_view(m: &Mount, flags: u64) -> bool {
    matches!(m.kind.as_deref(), None | Some("none" | "bind"))
        && m.destination == "/sys"
        && m.source.as_deref() == Some("/sys")
        && flags & 1 != 0
        && (m.kind.as_deref() == Some("bind")
            || m.options
                .iter()
                .any(|s| matches!(s.as_str(), "rbind" | "bind")))
}

#[cfg(target_os = "linux")]
pub fn bindings(spec: &Spec) -> impl Iterator<Item = Result<(&str, bool)>> {
    spec.mounts.iter().filter_map(|m| {
        let (bind, flags, data) = options(m);
        bind.then(|| {
            if !data.is_empty() {
                return Err(format!("unsupported bind options {data:?}").into());
            }
            let src = m.source.as_deref().ok_or("missing bind source")?;
            if !src.starts_with('/') {
                return Err("bind source must be absolute".into());
            }
            Ok((src, flags & 1 != 0))
        })
    })
}

fn mount_options(kind: &str, data: &[&str], user: Option<&UserNamespace>) -> Result<String> {
    let Some(ns) = user.filter(|_| matches!(kind, "tmpfs" | "devpts")) else {
        return Ok(data.join(","));
    };
    // The parent still owns the mount operation. Convert only UID/GID
    // parameters. Modes, limits and all other data belong to the FS parser.
    let mut out = String::new();
    for (index, entry) in data.iter().flat_map(|item| item.split(',')).enumerate() {
        if index != 0 {
            out.push(',');
        }
        if let Some((key @ ("uid" | "gid"), id)) = entry.split_once('=') {
            let id = mapped(ns, key == "gid", id.parse()?)?;
            out.push_str(key);
            out.push('=');
            out.push_str(&id.to_string());
        } else {
            out.push_str(entry);
        }
    }
    Ok(out)
}

fn attach(
    v: &mut Vfs,
    m: &Mount,
    grants: &mut impl Grants,
    user: Option<&UserNamespace>,
) -> Result {
    let (bind, flags, data) = options(m);
    let dst = m.destination.as_bytes();
    if bind {
        let readonly = flags & 1 != 0;
        if grants.is_directory()? {
            directory(v, &m.destination)?;
        } else if let Err(e) = v.stat_at(AT_FDCWD, dst) {
            if e != Errno(2) {
                return Err(e.into());
            }
            let parent = m.destination.rsplit_once('/').unwrap().0;
            directory(v, parent)?;
            let fd = v.open_at(
                AT_FDCWD, dst, 0o301, /* O_CREAT | O_EXCL | O_WRONLY */
                0o644,
            )?;
            v.close(fd)?;
        }
        grants.mount(v, dst, readonly)?;
        if flags & !7 != 0 {
            v.mount(None, dst, None, flags | 4096 | 32 | 2 | 4, None)?;
        }
        return Ok(());
    }
    let kind = if system_view(m, flags) {
        "sysfs"
    } else {
        m.kind.as_deref().ok_or("missing mount type")?
    };
    // OCI engines use the generic cgroup name for a unified hierarchy too.
    let kind = if kind == "cgroup" { "cgroup2" } else { kind };
    if !matches!(
        kind,
        "proc" | "sysfs" | "devpts" | "tmpfs" | "mqueue" | "cgroup2"
    ) {
        return Err(format!("unsupported filesystem {kind}").into());
    }
    directory(v, &m.destination)?;
    let options = mount_options(kind, &data, user)?;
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
    let mut numbers = BTreeSet::new();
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
                IdMapping::resolve(&spec.linux.uid_mappings, dev.uid.unwrap_or(0))
                    .ok_or("unmapped device UID")?,
                IdMapping::resolve(&spec.linux.gid_mappings, dev.gid.unwrap_or(0))
                    .ok_or("unmapped device GID")?,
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

fn mapped(ns: &UserNamespace, group: bool, id: u32) -> Result<u32> {
    ns.to_global(group, id)
        .ok_or_else(|| format!("unmapped {} {id}", if group { "GID" } else { "UID" }).into())
}

fn credentials(p: &Process, ns: &UserNamespace) -> Result<Credentials> {
    let mut c = Credentials::user_in_namespace(
        ns.clone(),
        mapped(ns, false, p.user.uid)?,
        mapped(ns, true, p.user.gid)?,
    );
    c.groups = p
        .user
        .additional_gids
        .iter()
        .map(|&g| mapped(ns, true, g))
        .collect::<Result<Vec<_>>>()?;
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
    let mut c = credentials(p, &v.credentials.user_namespace)?;
    if v.credentials.caps.no_new_privs.get() {
        c.caps.no_new_privs.set();
    }
    c.landlock = v.credentials.landlock.clone();
    v.credentials = c;
    v.set_umask(p.user.umask.unwrap_or(0o022));
    v.chdir(p.cwd.as_bytes())
        .map_err(|e| format!("cwd {}: {e}", p.cwd))?;
    Ok(())
}

fn script_argv(
    image: &Arc<trames_vfs::ExecutableFile>,
    argv: &[String],
    path: &str,
) -> Result<Vec<String>> {
    let mut argv = argv.to_vec();
    if argv[0] != path {
        let mut source = trames_vfs::ExecutableRead::new(image.clone())?;
        if source.file_len() >= 2 && source.read_range(0..2)?.as_deref() == Some(b"#!") {
            argv[0] = path.to_owned();
        }
    }
    Ok(argv)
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
                let argv = script_argv(&image, &p.args, &file)?;
                return Ok((image, argv));
            }
            Err(Errno(2 | 20)) => (),
            Err(e) => failure = e,
        }
    }
    Err(format!("execute {name} on PATH: {failure}").into())
}
