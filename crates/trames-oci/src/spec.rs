// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Result, OCI_VERSION};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    format,
    string::{String, ToString},
    vec::Vec,
};
use serde::{Deserialize, Serialize};

pub type Annotations = BTreeMap<String, String>;

// Unhandled properties must never silently remove an isolation requirement.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Spec {
    pub oci_version: String,
    pub root: Root,
    #[serde(default)]
    pub process: Option<Process>,
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub domainname: Option<String>,
    #[serde(default)]
    pub mounts: Vec<Mount>,
    #[serde(default)]
    pub linux: Linux,
    #[serde(default)]
    pub annotations: Annotations,
    #[serde(default)]
    pub hooks: Hooks,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Root {
    pub path: String,
    #[serde(default)]
    pub readonly: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Hooks {
    #[serde(default)]
    pub prestart: Vec<Hook>,
    #[serde(default)]
    pub create_runtime: Vec<Hook>,
    #[serde(default)]
    pub create_container: Vec<Hook>,
    #[serde(default)]
    pub start_container: Vec<Hook>,
    #[serde(default)]
    pub poststart: Vec<Hook>,
    #[serde(default)]
    pub poststop: Vec<Hook>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    pub path: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub env: Option<Vec<String>>,
    pub timeout: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub destination: String,
    pub source: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Process {
    pub args: Vec<String>,
    pub cwd: String,
    pub user: User,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub terminal: bool,
    pub console_size: Option<ConsoleSize>,
    pub capabilities: Option<Capabilities>,
    pub apparmor_profile: Option<String>,
    pub oom_score_adj: Option<i32>,
    #[serde(default)]
    pub no_new_privileges: bool,
    #[serde(default)]
    pub rlimits: Vec<Rlimit>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConsoleSize {
    pub height: u16,
    pub width: u16,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct User {
    pub uid: u32,
    pub gid: u32,
    #[serde(default)]
    pub additional_gids: Vec<u32>,
    pub umask: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Capabilities {
    pub bounding: Vec<String>,
    pub effective: Vec<String>,
    pub permitted: Vec<String>,
    pub inheritable: Vec<String>,
    pub ambient: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rlimit {
    #[serde(rename = "type")]
    pub kind: String,
    pub hard: u64,
    pub soft: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Linux {
    pub sysctl: BTreeMap<String, String>,
    pub seccomp: Option<crate::seccomp::Seccomp>,
    pub devices: Vec<Device>,
    pub namespaces: Vec<Namespace>,
    pub uid_mappings: Vec<IdMapping>,
    pub gid_mappings: Vec<IdMapping>,
    pub resources: Resources,
    pub masked_paths: Vec<String>,
    pub readonly_paths: Vec<String>,
    pub cgroups_path: Option<String>,
    pub rootfs_propagation: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IdMapping {
    #[serde(rename = "containerID")]
    pub container_id: u32,
    #[serde(rename = "hostID")]
    pub host_id: u32,
    pub size: u32,
}

impl IdMapping {
    pub fn resolve(maps: &[Self], id: u32) -> Option<u32> {
        if id == u32::MAX {
            return None;
        }
        if maps.is_empty() {
            return Some(id);
        }
        maps.iter().find_map(|m| {
            let offset = id.checked_sub(m.container_id)?;
            if offset < m.size {
                m.host_id.checked_add(offset)
            } else {
                None
            }
        })
    }
    /// One write to uid_map or gid_map in the shared kernel.
    pub fn table(maps: &[Self]) -> String {
        use core::fmt::Write;
        let mut out = String::new();
        for m in maps {
            writeln!(out, "{} {} {}", m.container_id, m.host_id, m.size).unwrap();
        }
        out
    }
    fn validate(maps: &[Self], user: bool, name: &str) -> Result<()> {
        if maps.is_empty() && !user {
            return Ok(());
        }
        if !user || Self::resolve(maps, 0).is_none() || maps.is_empty() {
            return Err(format!(
                "{name} mappings require a user namespace and mapped root"
            ));
        }
        // Reject overlarge procfs writes at create, including when Guest
        // defers construction of its namespace until start.
        if maps.len() > 340 || Self::table(maps).len() >= 4096 {
            return Err(format!("{name} mappings exceed the kernel map limits"));
        }
        for parent in [false, true] {
            let mut ranges: Vec<_> = maps
                .iter()
                .map(|m| (if parent { m.host_id } else { m.container_id }, m.size))
                .collect();
            ranges.sort_unstable();
            let mut end = 0;
            for (first, count) in ranges {
                if count == 0 || first < end {
                    return Err(format!("empty or overlapping {name} mapping"));
                }
                // The exclusive end may equal, but never include, (uid_t)-1.
                end = first
                    .checked_add(count)
                    .ok_or_else(|| format!("invalid {name} mapping"))?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Namespace {
    #[serde(rename = "type")]
    pub kind: String,
    pub path: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Resources {
    #[serde(rename = "blockIO")]
    pub block_io: Option<BlockIo>,
    pub devices: Vec<DeviceRule>,
    pub memory: Memory,
    pub cpu: Cpu,
    pub pids: Option<Pids>,
    pub unified: BTreeMap<String, String>,
}

impl Resources {
    /// The kernel validates the controller and value. The key must name
    /// exactly one file. Keep membership and lifecycle under Session control.
    fn validate_unified(&self) -> Result<()> {
        for (name, value) in &self.unified {
            let Some((controller, field)) = name.split_once('.') else {
                return Err(format!("expected controller.file in unified: {name:?}"));
            };
            if controller.is_empty()
                || field.is_empty()
                || !controller
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || name.contains(['/', '\0'])
                || value.contains('\0')
                || value.trim().is_empty()
                || controller == "cgroup"
                    && !matches!(name.as_str(), "cgroup.max.depth" | "cgroup.max.descendants")
            {
                return Err(format!("invalid unified resource {name:?}"));
            }
            let duplicate = match name.as_str() {
                "cpu.max" => self.cpu.quota.is_some() || self.cpu.period.is_some(),
                "cpu.weight" => self.cpu.shares.is_some_and(|n| n != 0),
                "cpuset.cpus" => self.cpu.cpus.as_ref().is_some_and(|s| !s.is_empty()),
                "cpuset.mems" => self.cpu.mems.as_ref().is_some_and(|s| !s.is_empty()),
                "memory.max" => self.memory.limit.is_some(),
                "pids.max" => self.pids.is_some(),
                _ => false,
            };
            if duplicate {
                return Err(format!("duplicate resource for unified {name}"));
            }
        }
        Ok(())
    }

    /// Quota is a scheduling budget. If it reduces the default slot count,
    /// preserve the CPU numbers named by a placement request. The cgroup
    /// parser remains authoritative for syntax, topology and actual limits.
    pub fn default_cpus(&self, available: usize) -> usize {
        let budget = self
            .cpu
            .quota
            .filter(|q| *q > 0)
            .map(|q| (q as u64, self.cpu.period.unwrap_or(100_000)))
            .or_else(|| {
                let mut fields = self.unified.get("cpu.max")?.split_whitespace();
                let quota = fields.next()?.parse::<u64>().ok()?;
                let period = fields.next().unwrap_or("100000").parse::<u64>().ok()?;
                Some((quota, period))
            });
        let Some((quota, period)) = budget.filter(|(q, p)| *q != 0 && *p != 0) else {
            return available;
        };
        let highest = self
            .cpu
            .cpus
            .as_ref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.unified.get("cpuset.cpus"))
            .and_then(|s| {
                s.trim()
                    .split([',', '-'])
                    .filter_map(|v| v.parse::<usize>().ok())
                    .max()
            });
        available
            .min((quota.div_ceil(period) as usize).max(highest.map_or(1, |n| n.saturating_add(1))))
    }
}

/// Some engines always emit an empty blockIO object. Nonempty policies
/// require an explicit virtual block device mapping.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BlockIo {}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Memory {
    pub limit: Option<i64>,
    pub swap: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Cpu {
    pub shares: Option<u64>,
    pub cpus: Option<String>,
    pub mems: Option<String>,
    pub quota: Option<i64>,
    pub period: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pids {
    pub limit: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Device {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub major: u32,
    pub minor: u32,
    pub file_mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRule {
    pub allow: bool,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub major: Option<i64>,
    pub minor: Option<i64>,
    pub access: Option<String>,
}

impl DeviceRule {
    pub fn access_mask(&self) -> Result<u32> {
        let mut mask = 0;
        for byte in self.access.as_deref().unwrap_or("rwm").bytes() {
            mask |= match byte {
                b'm' => 1,
                b'r' => 2,
                b'w' => 4,
                _ => return Err("invalid device access".into()),
            };
        }
        if mask == 0 {
            return Err("empty device access".into());
        }
        Ok(mask)
    }
}

impl Rlimit {
    /// Linux amd64 and aarch64 share this resource numbering.
    pub fn resource(&self) -> Result<u64> {
        let names = [
            "CPU",
            "FSIZE",
            "DATA",
            "STACK",
            "CORE",
            "RSS",
            "NPROC",
            "NOFILE",
            "MEMLOCK",
            "AS",
            "LOCKS",
            "SIGPENDING",
            "MSGQUEUE",
            "NICE",
            "RTPRIO",
            "RTTIME",
        ];
        self.kind
            .strip_prefix("RLIMIT_")
            .and_then(|name| names.iter().position(|&s| s == name))
            .map(|n| n as u64)
            .ok_or_else(|| format!("unknown resource {}", self.kind))
    }
}

fn valid_env(entries: &[String]) -> bool {
    entries.iter().all(|entry| {
        !entry.contains('\0')
            && entry
                .split_once('=')
                .is_some_and(|(key, _)| !key.is_empty())
    })
}

pub fn absolute(path: &str) -> bool {
    path.starts_with('/') && !path.contains('\0')
}

impl Process {
    pub fn validate(&self) -> Result<()> {
        if self.args.first().is_none_or(String::is_empty)
            || self.args.iter().any(|s| s.contains('\0'))
        {
            return Err("process.args must name an executable and contain no NULs".into());
        }
        if !absolute(&self.cwd) {
            return Err("process.cwd must be absolute".into());
        }
        if !valid_env(&self.env) {
            return Err("invalid process.env (expected NAME=VALUE)".into());
        }
        if self.user.uid == u32::MAX
            || self.user.gid == u32::MAX
            || self.user.additional_gids.contains(&u32::MAX)
            || self.user.umask.is_some_and(|m| m > 0o777)
        {
            return Err("invalid process.user".into());
        }
        if self
            .apparmor_profile
            .as_deref()
            .is_some_and(|p| !matches!(p, "" | "unconfined"))
        {
            return Err("a named AppArmor profile cannot be applied to this guest".into());
        }
        if self
            .oom_score_adj
            .is_some_and(|n| !(-1000..=1000).contains(&n))
        {
            return Err("invalid process.oomScoreAdj".into());
        }
        let mut limits = BTreeSet::new();
        for r in &self.rlimits {
            if !limits.insert(r.resource()?) || r.soft > r.hard {
                return Err(format!("invalid or duplicate process.rlimits {}", r.kind));
            }
        }
        Ok(())
    }
}

impl Spec {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let spec: Self = serde_json::from_slice(bytes).map_err(|e| format!("config.json: {e}"))?;
        spec.validate()?;
        Ok(spec)
    }

    pub fn validate(&self) -> Result<()> {
        let version: Vec<_> = self.oci_version.split('.').collect();
        if !matches!(version.as_slice(), ["1", "0" | "1" | "2", n] if n.parse::<u32>().is_ok_and(|v| v.to_string() == *n))
        {
            return Err(format!(
                "unsupported ociVersion {} (supported through {OCI_VERSION})",
                self.oci_version
            ));
        }
        if self.root.path.is_empty() || self.root.path.contains('\0') {
            return Err("invalid root.path".into());
        }
        if let Some(p) = &self.process {
            p.validate()?;
        }
        for name in [&self.hostname, &self.domainname].into_iter().flatten() {
            if name.len() > 64 || name.contains('\0') {
                return Err("invalid UTS name".into());
            }
        }
        for m in &self.mounts {
            if !absolute(&m.destination)
                || m.destination.split('/').any(|s| s == "..")
                || m.source.as_ref().is_some_and(|s| s.contains('\0'))
                || m.options.iter().any(|s| s.contains('\0'))
            {
                return Err(format!("invalid mount at {:?}", m.destination));
            }
        }
        for path in self
            .linux
            .masked_paths
            .iter()
            .chain(&self.linux.readonly_paths)
        {
            if !absolute(path) || path.split('/').any(|s| s == "..") {
                return Err(format!("invalid protected path {path:?}"));
            }
        }
        let mut namespaces = BTreeSet::new();
        for ns in &self.linux.namespaces {
            if !namespaces.insert(&ns.kind)
                || !matches!(
                    ns.kind.as_str(),
                    "pid" | "network" | "mount" | "ipc" | "uts" | "user" | "cgroup" | "time"
                )
                || ns
                    .path
                    .as_ref()
                    .is_some_and(|s| !s.is_empty() && !absolute(s))
            {
                return Err(format!("invalid or duplicate namespace {}", ns.kind));
            }
        }
        let user = self.linux.namespaces.iter().any(|ns| ns.kind == "user");
        let (uids, gids) = (&self.linux.uid_mappings, &self.linux.gid_mappings);
        IdMapping::validate(uids, user, "UID")?;
        IdMapping::validate(gids, user, "GID")?;
        if let Some(process) = &self.process {
            if IdMapping::resolve(uids, process.user.uid).is_none()
                || IdMapping::resolve(gids, process.user.gid).is_none()
                || process
                    .user
                    .additional_gids
                    .iter()
                    .any(|&g| IdMapping::resolve(gids, g).is_none())
            {
                return Err("unmapped process identity".into());
            }
        }
        for (name, value) in &self.linux.sysctl {
            if name
                .split('.')
                .any(|component| component.is_empty() || component.contains(['/', '\0']))
                || value.contains('\0')
            {
                return Err(format!("invalid sysctl {name:?}"));
            }
        }
        if let Some(path) = &self.linux.cgroups_path {
            if path.contains('\0') || path.split('/').any(|s| matches!(s, "." | "..")) {
                return Err(format!("invalid cgroupsPath {path:?}"));
            }
        }
        let mut devices = BTreeSet::new();
        for device in &self.linux.devices {
            if !absolute(&device.path)
                || device.path.split('/').any(|s| s == "..")
                || !devices.insert(&device.path)
                || !matches!(device.kind.as_str(), "b" | "c" | "u" | "p")
                || device.major > 4095
                || device.minor > 1048575
                || device.file_mode.is_some_and(|n| n > 0o7777)
                || IdMapping::resolve(uids, device.uid.unwrap_or(0)).is_none()
                || IdMapping::resolve(gids, device.gid.unwrap_or(0)).is_none()
            {
                return Err(format!("invalid device {:?}", device.path));
            }
        }
        let r = &self.linux.resources;
        r.validate_unified()?;
        for rule in &r.devices {
            rule.access_mask()?;
            if !matches!(rule.kind.as_deref().unwrap_or("a"), "b" | "c" | "a")
                || rule.major.is_some_and(|n| !(-1..=4095).contains(&n))
                || rule.minor.is_some_and(|n| !(-1..=1048575).contains(&n))
            {
                return Err("invalid device access rule".into());
            }
        }
        if r.memory.limit.is_some_and(|v| v < -1 || v == 0)
            || r.memory
                .swap
                .is_some_and(|v| v < -1 || (v > 0 && r.memory.limit.is_none_or(|m| m < 0 || m > v)))
            || r.cpu
                .shares
                .is_some_and(|s| s != 0 && !(2..=262_144).contains(&s))
            || r.pids
                .as_ref()
                .is_some_and(|p| p.limit < -1 || p.limit == 0)
            || r.cpu.quota.is_some_and(|v| v != -1 && v < 1_000)
            || r.cpu
                .period
                .is_some_and(|p| !(1_000..=1_000_000).contains(&p))
        {
            return Err("invalid linux.resources limit".into());
        }
        let h = &self.hooks;
        for hook in [
            &h.prestart,
            &h.create_runtime,
            &h.create_container,
            &h.start_container,
            &h.poststart,
            &h.poststop,
        ]
        .into_iter()
        .flatten()
        {
            if !absolute(&hook.path)
                || hook.args.iter().any(|s| s.contains('\0'))
                || hook.env.as_ref().is_some_and(|env| !valid_env(env))
                || hook.timeout == Some(0)
            {
                return Err(format!("invalid hook {:?}", hook.path));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn bundle() -> serde_json::Value {
        json!({"ociVersion":"1.2.0","root":{"path":"rootfs"},"process":{
            "args":["sh","-c","echo $1","","a b"],"cwd":"/","env":[],
            "user":{"uid":123,"gid":456,"additionalGids":[7,9]}}})
    }
    #[test]
    fn literal_process_and_optional_process() {
        let mut b = bundle();
        let p = Spec::parse(b.to_string().as_bytes())
            .unwrap()
            .process
            .unwrap();
        assert_eq!(p.args[3..], ["", "a b"]);
        assert!(p.env.is_empty());
        assert_eq!(p.user.additional_gids, [7, 9]);
        b.as_object_mut().unwrap().remove("process");
        assert!(Spec::parse(b.to_string().as_bytes())
            .unwrap()
            .process
            .is_none());
    }
    #[test]
    fn id_map_must_fit_one_kernel_write() {
        let mut rows: Vec<_> = (0..341)
            .map(|i| IdMapping {
                container_id: i,
                host_id: i,
                size: 1,
            })
            .collect();
        assert!(IdMapping::validate(&rows, true, "UID").is_err());
        rows.pop();
        assert!(IdMapping::validate(&rows, true, "UID").is_ok());
        for m in &mut rows {
            m.host_id += 1_000_000_000;
        }
        assert!(IdMapping::validate(&rows, true, "UID").is_err());
    }
    #[test]
    fn id_maps_validate_both_views_and_cover_process_ids() {
        let mut v = bundle();
        let root = json!({"containerID":0,"hostID":1000,"size":1});
        v["linux"] = json!({"namespaces":[{"type":"user"}],"uidMappings":[root,{"containerID":1,"hostID":100000,"size":65536}],"gidMappings":[root]});
        v["process"]["user"] = json!({"uid":333,"gid":0});
        let ok = Spec::parse(v.to_string().as_bytes()).unwrap();
        assert_eq!(
            IdMapping::resolve(&ok.linux.uid_mappings, 333),
            Some(100332)
        );
        for (inside, outside, count) in [
            (0u32, 2u32, 1u32),
            (1, 1000, 1),
            (1, 8, 0),
            (1, u32::MAX, 500),
            (u32::MAX, 2, 1),
            (1, 2, 332),
        ] {
            let mut bad = v.clone();
            bad["linux"]["uidMappings"][1] =
                json!({"containerID":inside,"hostID":outside,"size":count});
            assert!(Spec::parse(bad.to_string().as_bytes()).is_err(), "{bad}");
        }
        let mut extra = v.clone();
        extra["process"]["user"]["additionalGids"] = json!([1]);
        assert!(Spec::parse(extra.to_string().as_bytes()).is_err());
        v["linux"]["namespaces"] = json!([]);
        assert!(Spec::parse(v.to_string().as_bytes()).is_err());
    }

    #[test]
    fn unified_names_and_placement_are_checked_before_launch() {
        let mut v = bundle();
        for invalid in [
            json!({"unified":{"../cpu.max":"max"}}),
            json!({"unified":{"cpu.max/../../cgroup.procs":"0"}}),
            json!({"unified":{"cpu":"max"}}),
            json!({"unified":{"cpu.max":"1\0max"}}),
            json!({"unified":{"cgroup.kill":"1"}}),
            json!({"unified":{"memory.max":"64M"}, "memory":{"limit":123}}),
            json!({"unified":{"pids.max":"16"}, "pids":{"limit":32}}),
            json!({"unified":{"cpu.max":"max"}, "cpu":{"period":2000}}),
            json!({"unified":{"cpuset.cpus":"2"}, "cpu":{"cpus":"1"}}),
        ] {
            v["linux"] = json!({"resources":invalid});
            assert!(Spec::parse(v.to_string().as_bytes()).is_err(), "{v}");
        }
        for (resources, expected) in [
            (
                json!({"unified":{"cpu.max":"50000 100000","cpuset.cpus":"0,3-4"}}),
                5,
            ),
            (json!({"unified":{"cpu.max":"200000"}}), 2),
            (json!({"cpu":{"quota":50000,"period":100000,"cpus":"1"}}), 2),
            (json!({"cpu":{"quota":50000,"period":100000}}), 1),
            (json!({"unified":{"cpu.max":"max 100000"}}), 8),
            (json!({"unified":{"cpu.max":"1 0"}}), 8),
        ] {
            v["linux"] = json!({"resources":resources});
            let r = Spec::parse(v.to_string().as_bytes())
                .unwrap()
                .linux
                .resources;
            assert_eq!(r.default_cpus(8), expected);
            assert_eq!(r.default_cpus(1), 1);
        }
    }
    #[test]
    fn invalid_inputs_fail_closed() {
        for (key, val) in [
            ("args", json!([])),
            ("args", json!(["a\0b"])),
            ("cwd", json!("relative")),
            ("env", json!([" bad"])),
            ("user", json!({"uid":0})),
            ("apparmorProfile", json!("extra")),
        ] {
            let mut v = bundle();
            v["process"][key] = val;
            assert!(Spec::parse(v.to_string().as_bytes()).is_err(), "{v}");
        }
        for bad in ["1.2", "2.0.0", "1.2.00", "1.02.0", "1.2.0x"] {
            let mut v = bundle();
            v["ociVersion"] = bad.into();
            assert!(Spec::parse(v.to_string().as_bytes()).is_err());
        }
        for linux in [
            json!({"namespaces":[{"type":"pid"},{"type":"pid"}]}),
            json!({"namespaces":[{"type":"network","path":"relative"}]}),
            json!({"resources":{"memory":{"limit":-2}}}),
            json!({"resources":{"pids":{"limit":0}}}),
            json!({"resources":{"cpu":{"quota":999}}}),
            json!({"resources":{"unified":{"io.max":"   "}}}),
            json!({"sysctl":{"../bad":"1"}}),
            json!({"cgroupsPath":"/a/../b"}),
            json!({"resources":{"devices":[{"allow":true,"access":"x"}]}}),
            json!({"resources":{"blockIO":{"weight":10}}}),
            json!({"readonlyPaths":["../x"]}),
        ] {
            let mut v = bundle();
            v["linux"] = linux;
            assert!(Spec::parse(v.to_string().as_bytes()).is_err(), "{v}");
        }
    }
}
