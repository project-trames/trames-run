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

pub fn hosted(vfs: &mut Vfs, launch: &Launch) -> Result<Vec<Publish>> {
    match launch.network {
        Network::None => vfs.configure_local_fabric(NetworkMode::Loopback)?,
        Network::Virtual => {
            let fabric = Fabric::new()?;
            vfs.configure_virtual_network(&fabric, 2, NetworkMode::Outbound)?;
            let info = vfs.network_info().ok_or("missing virtual network")?;
            return publications(launch, |p, kind| {
                let guest = if p.host.is_ipv4() {
                    (info.ipv4, p.port).into()
                } else {
                    (info.ipv6, p.port).into()
                };
                fabric.publish_bound(p.host, guest, kind)
            });
        }
        Network::Direct => vfs.configure_network(NetworkMode::Outbound)?,
        Network::Host => vfs.configure_network(NetworkMode::Full)?,
        Network::Sandbox => {
            return Err("sandbox network requires an authorized packet interface".into())
        }
    }
    Ok(Vec::new())
}

pub fn guest(launch: &Launch) -> Result<(Option<EthernetGateway>, Vec<Publish>)> {
    match launch.network {
        Network::None => Ok((None, Vec::new())),
        Network::Virtual => {
            let mode = if launch.publish.is_empty() {
                NetworkMode::Outbound
            } else {
                NetworkMode::Full
            };
            let mut gateway = EthernetGateway::new(2, mode)?;
            let ports = publications(launch, |p, kind| gateway.publish(p.host, p.port, kind))?;
            Ok((Some(gateway), ports))
        }
        _ => Err("Guest supports --network none or virtual".into()),
    }
}
