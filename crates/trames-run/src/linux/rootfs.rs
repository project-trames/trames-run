// SPDX-License-Identifier: GPL-3.0-or-later
//! The engine supplies an unpacked directory. Only the embedding grants
//! native paths. Every destination, cwd and executable is resolved by VFS.
use super::Init;
use crate::{kernel, Result};
use std::{
    collections::VecDeque,
    ffi::CString,
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};
use trames_vfs::Vfs;

/// Resolve the caller's source once. Classify the inode without activating
/// devices/FIFOs, and reopen only this pinned object with the required access.
pub(super) fn grant(path: &Path, readonly: bool, directory_only: bool) -> Result<(File, bool)> {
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

pub struct Grant {
    pub file: File,
    pub directory: bool,
    pub readonly: bool,
}

pub struct Sources {
    pub grants: VecDeque<Grant>,
    pub owner: (u32, u32),
}

impl Sources {
    pub fn open(init: &Init) -> Result<Self> {
        let spec = &init.spec;
        kernel::validate(spec)?;
        let source = init.bundle.join(&spec.root.path);
        let (file, directory) = grant(&source, spec.root.readonly, true)?;
        let mut grants = VecDeque::from([Grant {
            file,
            directory,
            readonly: spec.root.readonly,
        }]);
        for binding in kernel::bindings(spec) {
            let (path, readonly) = binding?;
            let (file, directory) = grant(Path::new(path), readonly, false)?;
            grants.push_back(Grant {
                file,
                directory,
                readonly,
            });
        }
        for (n, hook) in spec.hooks.create_container.iter().enumerate() {
            let (file, directory) = grant(Path::new(&hook.path), true, false)
                .map_err(|e| format!("createContainer[{n}] {}: {e}", hook.path))?;
            if directory {
                return Err(format!("createContainer[{n}] {} is a directory", hook.path).into());
            }
            grants.push_back(Grant {
                file,
                directory,
                readonly: true,
            });
        }
        // Without a user namespace the embedding projects the grant
        // owner to guest root. An explicit map instead needs the actual
        // native numbers, including IDs outside its ranges.
        let owner = if spec.linux.uid_mappings.is_empty() {
            (0, 0)
        } else {
            // SAFETY: querying real IDs has no memory arguments or effects.
            unsafe { (libc::getuid(), libc::getgid()) }
        };
        Ok(Self { grants, owner })
    }
}

impl kernel::Grants for Sources {
    fn is_directory(&self) -> Result<bool> {
        Ok(self
            .grants
            .front()
            .ok_or("missing filesystem grant")?
            .directory)
    }
    fn mount(&mut self, vfs: &mut Vfs, target: &[u8], readonly: bool) -> Result {
        let g = self.grants.pop_front().ok_or("missing filesystem grant")?;
        if readonly != g.readonly {
            return Err("filesystem grant mismatch".into());
        }
        let (uid, gid) = self.owner;
        vfs.mount_host_file_as(target, g.file, readonly, uid, gid)?;
        Ok(())
    }
}

pub fn prepare(
    init: &Init,
    network: &mut super::network::Setup,
    cpus: usize,
) -> Result<kernel::Mounts> {
    let mut grants = Sources::open(init)?;
    let mut vfs = Vfs::default();
    network.hosted(&mut vfs, &init.launch)?;
    kernel::prepare(vfs, &init.spec, &mut grants, cpus)
}
