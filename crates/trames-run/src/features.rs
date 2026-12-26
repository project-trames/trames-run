// SPDX-License-Identifier: GPL-3.0-or-later
//! Compile-time OCI features. Host availability is checked on create.
use serde_json::{json, Value};
pub(crate) fn document(backend: crate::cli::Backend) -> Value {
    json!({
        "ociVersionMin":"1.0.0",
        "ociVersionMax":trames_oci::OCI_VERSION,
        "hooks":["prestart","createRuntime","createContainer","startContainer","poststart","poststop"],
        "mountOptions":["bind","rbind","private","rprivate","ro","rw","nosuid","suid",
                        "nodev","dev","noexec","exec","noatime","nodiratime","relatime","strictatime"],
        "linux":{
            "namespaces":["pid","network","ipc","uts","mount","cgroup","user"],
            "cgroup":{"v1":false,"v2":true,"systemd":false,"systemdUser":false},
            "seccomp":{
                "enabled":true,
                "actions":["SCMP_ACT_ALLOW","SCMP_ACT_ERRNO","SCMP_ACT_KILL","SCMP_ACT_KILL_PROCESS",
                           "SCMP_ACT_KILL_THREAD","SCMP_ACT_TRAP"],
                "operators":["SCMP_CMP_NE","SCMP_CMP_LT","SCMP_CMP_LE","SCMP_CMP_EQ","SCMP_CMP_GE",
                             "SCMP_CMP_GT","SCMP_CMP_MASKED_EQ"],
                "knownFlags":["SECCOMP_FILTER_FLAG_TSYNC"],
                "supportedFlags":["SECCOMP_FILTER_FLAG_TSYNC"],
                "archs":[if cfg!(target_arch="aarch64"){"SCMP_ARCH_AARCH64"}else{"SCMP_ARCH_X86_64"}]
            },
            "apparmor":{"enabled":false},
            "selinux":{"enabled":false}
        },
        "annotations":{
            "org.trames.runtime.version":env!("CARGO_PKG_VERSION"),
            "org.trames.runtime.backends":"hosted,guest",
            "org.trames.runtime.default":backend,
            "org.trames.runtime.cgroups":"guest"
        }
    })
}
