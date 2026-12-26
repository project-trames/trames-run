// SPDX-License-Identifier: GPL-3.0-or-later
//! Port ownership is an explicit launch grant. The bundle and its programs
//! cannot request native listeners. Every listener belongs to one sandbox.
use crate::{
    cli::{Launch, Network, Protocol, Publish},
    Result,
};
use trames_net::{EthernetGateway, Fabric, NetworkMode};
use trames_vfs::Vfs;

fn publications(
    launch: &Launch,
    mut bind: impl FnMut(
        &Publish,
        u32,
    ) -> std::result::Result<std::net::SocketAddr, trames_net::NetError>,
) -> Result<Vec<Publish>> {
    launch
        .publish
        .iter()
        .map(|p| {
            let kind = match p.protocol {
                Protocol::Tcp => 1,
                Protocol::Udp => 2,
            };
            let host =
                bind(p, kind).map_err(|e| format!("publish {} to {}: {e}", p.host, p.port))?;
            Ok(Publish { host, ..*p })
        })
        .collect()
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Address {
    pub segment: Option<String>,
    pub name: String,
    pub ipv4: std::net::Ipv4Addr,
    pub ipv6: std::net::Ipv6Addr,
    pub gateway4: std::net::Ipv4Addr,
    pub gateway6: std::net::Ipv6Addr,
}

pub struct Lease {
    dir: super::state::Directory,
    id: u8,
    _slot: std::fs::File,
}

impl Lease {
    fn reserve(root: &std::path::Path, name: &str) -> Result<Self> {
        use std::fs::{self, DirBuilder, OpenOptions, TryLockError};
        use std::io::ErrorKind;
        use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt};
        trames_oci::validate_id(name)?;
        let base = super::state::root(Some(&root.join("@segments")))?;
        match DirBuilder::new().mode(0o700).create(base.join(name)) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        let dir = super::state::Directory::open(&base, name)?;
        // This lock spans reservation, binding and teardown. Discovery's
        // shorter id/name leases only advertise a *bound* socket to DNS.
        for id in 2..=254 {
            let slot = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(dir.entry(&format!(".slot-{id}")))?;
            if !slot.metadata()?.is_file() {
                return Err("invalid network address lease".into());
            }
            match slot.try_lock() {
                Ok(()) => (),
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
            // SIGKILL drops the file lock but can leave its socket inode.
            // Never unlink a non-socket or an entry owned by another lease.
            let path = dir.entry(&format!("p{id}"));
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
                Ok(_) => return Err("invalid network socket entry".into()),
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            return Ok(Self {
                dir,
                id,
                _slot: slot,
            });
        }
        Err("no free addresses on this segment".into())
    }
}

pub struct Setup {
    pub lease: Option<Lease>,
    pub address: Option<Address>,
    pub ports: Vec<Publish>,
}
impl Setup {
    pub fn reserve(init: &super::Init) -> Result<Self> {
        Ok(Self {
            lease: init
                .launch
                .segment
                .as_deref()
                .map(|name| Lease::reserve(&init.root, name))
                .transpose()?,
            address: None,
            ports: vec![],
        })
    }
    pub fn node(&self) -> u8 {
        self.lease.as_ref().map_or(2, |l| l.id)
    }
    fn record(&mut self, launch: &Launch, info: trames_net::NetworkInfo) {
        self.address = Some(Address {
            segment: launch.segment.clone(),
            name: launch.alias.as_ref().map_or_else(
                || format!("env{}.trames", info.id),
                |alias| format!("{alias}.trames"),
            ),
            ipv4: info.ipv4,
            ipv6: info.ipv6,
            gateway4: info.gateway4,
            gateway6: info.gateway6,
        });
    }
    pub fn hosted(&mut self, vfs: &mut Vfs, launch: &Launch) -> Result {
        match launch.network {
            Network::None => vfs.configure_local_fabric(NetworkMode::Loopback)?,
            Network::Virtual => {
                let fabric = Fabric::new()?;
                vfs.configure_virtual_network(&fabric, self.node(), NetworkMode::Outbound)?;
                if let Some(lease) = &self.lease {
                    fabric.attach_named(
                        &lease.dir.entry("."),
                        lease.id,
                        true,
                        launch.alias.as_deref(),
                    )?;
                }
                let info = vfs.network_info().ok_or("missing virtual network")?;
                self.record(launch, info);
                self.ports = publications(launch, |p, kind| {
                    let guest = if p.host.is_ipv4() {
                        (info.ipv4, p.port).into()
                    } else {
                        (info.ipv6, p.port).into()
                    };
                    fabric.publish_bound(p.host, guest, kind)
                })?;
            }
            Network::Direct => vfs.configure_network(NetworkMode::Outbound)?,
            Network::Host => vfs.configure_network(NetworkMode::Full)?,
            Network::Sandbox => {
                return Err("sandbox network requires an authorized packet interface".into())
            }
        }
        Ok(())
    }
    pub fn guest(&mut self, launch: &Launch) -> Result<Option<EthernetGateway>> {
        match launch.network {
            Network::None => Ok(None),
            Network::Virtual => {
                let mode = if launch.publish.is_empty() {
                    NetworkMode::Outbound
                } else {
                    NetworkMode::Full
                };
                let mut gateway = EthernetGateway::new(self.node(), mode)?;
                if let Some(lease) = &self.lease {
                    gateway.attach_named(&lease.dir.entry("."), launch.alias.as_deref())?;
                }
                self.record(launch, gateway.info());
                self.ports = publications(launch, |p, kind| gateway.publish(p.host, p.port, kind))?;
                Ok(Some(gateway))
            }
            _ => Err("Guest supports --network none or virtual".into()),
        }
    }
}
