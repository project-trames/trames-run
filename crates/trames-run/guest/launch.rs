// SPDX-License-Identifier: GPL-3.0-or-later
// Statically linked inside the freestanding Session, never loaded from a bundle.
use super::{arena, commands, cpu, disk, launch::Launch, word};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use trames_oci::Spec;
use trames_run_kernel as policy;
use trames_session::{MemoryLimits, Runtime, RuntimeOptions};
use trames_vfs::{fuse::NativeFilesystem, Vfs};

type Result<T = ()> = core::result::Result<T, Box<dyn core::error::Error>>;
pub(super) const MAGIC: &[u8] = b"TRMESOC7";
struct Sources<I> {
    devices: I,
    directories: alloc::vec::IntoIter<bool>,
}
impl<I: Iterator<Item = Arc<dyn NativeFilesystem>>> policy::Grants for Sources<I> {
    fn is_directory(&self) -> Result<bool> {
        self.directories
            .as_slice()
            .first()
            .copied()
            .ok_or_else(|| "missing grant type".into())
    }
    fn mount(&mut self, vfs: &mut Vfs, target: &[u8], readonly: bool) -> Result {
        let device = self.devices.next().ok_or("missing board grant")?;
        let directory = self.directories.next().ok_or("missing grant type")?;
        vfs.mount_host_grant(target, readonly, directory, device)?;
        Ok(())
    }
}

pub(super) fn load(transport: arena::BootInput<'_>, mut options: RuntimeOptions) -> Result<Launch> {
    let (spec, directories, mut state, node): (Spec, Vec<bool>, Option<trames_oci::State>, u8) =
        serde_json::from_slice(&transport.bytes()[MAGIC.len()..])?;
    drop(transport);
    if directories.first() != Some(&true) || directories.len() as u64 != word(59) {
        return Err("invalid rootfs grants".into());
    }
    spec.validate()?;
    policy::validate(&spec)?;
    let mut sources = Sources {
        devices: disk::grants()?,
        directories: directories.into_iter(),
    };
    let mut v = Vfs::default();
    v.set_storage_limits(trames_vfs::StorageLimits::memory_capacity(arena::usage().0))?;
    super::nic::configure_node(&mut v, node)?;
    let policy::Mounts {
        root: mut v,
        staging,
    } = policy::prepare(v, &spec, &mut sources)?;
    if sources.directories.len() != 0 {
        return Err("unclaimed rootfs grants".into());
    }
    let total = spec
        .linux
        .resources
        .memory
        .limit
        .filter(|&n| n > 0)
        .map(|n| n as usize);
    options.memory_limits = MemoryLimits::configured(None, total)?;
    let run = |v: &Vfs, state: &trames_oci::State| {
        policy::hooks::run::<cpu::User>(
            v,
            state,
            &spec.hooks,
            options,
            trames_linux::GuestOutput::host_memory_source(&super::Console::default()),
        )
    };
    if let Some(setup) = staging {
        run(&setup, state.as_ref().ok_or("missing OCI hook state")?)?;
        drop(setup);
        // This synchronous doorbell precedes console attachment. The
        // monitor acknowledges it by resuming CPU 0 only after START.
        super::time::notify_console();
    }
    let p = spec
        .process
        .as_ref()
        .ok_or("no process specified in config.json")?;
    if !spec.hooks.start_container.is_empty() {
        let state = state.as_mut().ok_or("missing OCI hook state")?;
        state.status = state.status.transition(trames_oci::Operation::Ready)?;
        run(&v, state)?;
    }
    let (file, argv) = policy::process(&mut v, p)?;
    let session = Runtime::load_file_with_options(file, &argv, &p.env, v, options)?;
    Ok(Launch {
        session,
        process: Some((policy::process_policy(&spec)?, p.terminal)),
        commands: Some(commands::Launch {
            environment: p.env.clone(),
            owner: commands::Owner::Foreground(policy::configure, policy::inspect::read),
        }),
        init: None,
        install: None,
    })
}
