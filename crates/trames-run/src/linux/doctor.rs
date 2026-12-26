// SPDX-License-Identifier: GPL-3.0-or-later
//! Diagnose the calling user's KVM access and Linux prerequisites. Do not
//! create a state directory, reserve network endpoints or run guest code.
use super::{rootfs, sandbox, state, Result};
use std::{collections::BTreeMap, path::Path};

pub(super) fn run(json: bool) -> Result<u8> {
    let kvm = trames_kvm::Doctor::inspect();
    let mut checks = BTreeMap::new();
    checks.insert("kvm", kvm.require_probe().map_err(|e| e.to_string()).err());
    checks.insert(
        "pidfd_open",
        state::pidfd(std::process::id())
            .err()
            .map(|e| e.to_string()),
    );
    checks.insert("procfs", state::check_procfs().err().map(|e| e.to_string()));
    checks.insert(
        "openat2",
        rootfs::grant(Path::new("/proc"), true, true)
            .err()
            .map(|e| e.to_string()),
    );
    // No valid file descriptor can reach UINT_MAX. Probe the flag without
    // changing the caller's descriptor table.
    checks.insert(
        "close_range_cloexec",
        super::close_on_exec_from(u32::MAX)
            .err()
            .map(|e| e.to_string()),
    );
    let image = sandbox::capacity();
    checks.insert("guest_image", image.as_ref().err().map(|e| e.to_string()));
    let (guest_cpus, guest_memory_bytes) = image.unwrap_or_default();
    let ok = checks.values().all(Option::is_none);
    let arch = if cfg!(target_arch = "x86_64") {
        "amd64"
    } else {
        "aarch64"
    };
    // SAFETY: geteuid has no pointer arguments.
    let uid = unsafe { libc::geteuid() };
    let available = std::thread::available_parallelism().map_or(1, |n| n.get());
    if json {
        println!(
            "{}",
            serde_json::json!({
                "ok":ok, "arch":arch, "uid":uid, "available_cpus":available,
                "page_size":kvm.host_page_size, "kvm_api":kvm.kvm_api_version,
                "kvm_max_vcpus":kvm.max_vcpus, "guest_max_cpus":guest_cpus,
                "guest_memory_bytes":guest_memory_bytes, "checks":checks
            })
        );
    } else {
        println!(
            "Linux/{arch}  uid={uid}  available CPUs={available}  page size={}",
            kvm.host_page_size.unwrap_or(0)
        );
        println!(
            "Guest image  {guest_cpus} CPU slots  {} MiB addressable",
            guest_memory_bytes >> 20
        );
        for (name, error) in &checks {
            println!("{name:<22} {}", error.as_deref().unwrap_or("ok"));
        }
    }
    Ok(u8::from(!ok))
}
