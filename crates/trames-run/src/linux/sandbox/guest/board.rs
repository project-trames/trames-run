// SPDX-License-Identifier: GPL-3.0-or-later
//! All host offsets and access rights are fixed before the first KVM_RUN.
//! Never reconstruct a host address from the guest's mutable control page.
use super::{ports, Init, Result};
use crate::linux::network::Setup;
use crate::linux::rootfs::Sources;
use std::{
    io,
    mem::size_of,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use trames_kvm::resident::{Machine, Processor, Ram, HEADER};
use trames_net::EthernetGateway;
use trames_vfs::{
    disk_provider::device::{Packet, VERSION},
    fuse::NativeFilesystem,
    Errno,
};

#[cfg(target_arch = "aarch64")]
const IMAGE: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../target/guest/aarch64/session.trm"
));
#[cfg(target_arch = "x86_64")]
const IMAGE: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../target/guest/amd64/session.trm"
));
const DIRECT: u64 = if cfg!(target_arch = "aarch64") {
    0xffff_0000_0000_0000
} else {
    0xffff_8000_0000_0000
};
const PAGE: usize = 4096;
const WINDOW: usize = 65536 + PAGE;

pub(in crate::linux::sandbox) struct Prepared {
    devices: Vec<Arc<dyn NativeFilesystem>>,
    payload: Vec<u8>,
    gateway: Option<EthernetGateway>,
    cpus: usize,
    template: Template,
}
pub(super) struct Board {
    pub machine: Arc<Machine>,
    pub console: usize,
    devices: Vec<Arc<dyn NativeFilesystem>>,
    disk: usize,
    entropy: Vec<usize>,
    heap: std::ops::Range<usize>,
}

fn take_word(bytes: &mut &[u8]) -> Result<usize> {
    let (value, rest) = bytes.split_at_checked(8).ok_or("truncated kernel image")?;
    *bytes = rest;
    Ok(u64::from_le_bytes(value.try_into()?) as usize)
}
/// Parse the immutable section table once, without allocating guest RAM.
/// A plain create can reject excess CPUs and still defer boot until start.
struct Template {
    sections: Vec<(usize, &'static [u8])>,
    end: usize,
    size: usize,
    cpus: usize,
    stack: usize,
    stride: usize,
}

pub(in crate::linux) fn capacity() -> Result<(usize, usize)> {
    let image = template()?;
    Ok((image.cpus, image.size))
}

fn template() -> Result<Template> {
    let mut bytes = IMAGE.strip_prefix(b"TRMRAM01").ok_or("bad kernel image")?;
    let end = take_word(&mut bytes)?;
    let mut sections = Vec::new();
    let mut header = None;
    let mut last = 0;
    while !bytes.is_empty() {
        let offset = take_word(&mut bytes)?;
        let size = take_word(&mut bytes)?;
        let (data, rest) = bytes.split_at_checked(size).ok_or("short kernel section")?;
        if offset < last
            || size == 0
            || !size.is_multiple_of(PAGE)
            || !offset.is_multiple_of(PAGE)
            || offset.checked_add(size).is_none_or(|n| n > end)
        {
            return Err("invalid kernel layout".into());
        }
        last = offset + size;
        if (offset..last).contains(&HEADER) {
            let p = HEADER - offset;
            header = data.get(p..p + PAGE);
        }
        sections.push((offset, data));
        bytes = rest;
    }
    let header = header.ok_or("missing kernel header")?;
    let word = |index: usize| {
        let p = index * 8;
        u64::from_le_bytes(header[p..p + 8].try_into().unwrap())
    };
    let size = word(2) as usize;
    if size <= end
        || end < HEADER + PAGE
        || !size.is_multiple_of(PAGE)
        || size > isize::MAX as usize
    {
        return Err("invalid kernel memory grant".into());
    }
    if word(5) as usize != end {
        return Err("wrong kernel arena offset".into());
    }
    let stack = word(0)
        .checked_sub(DIRECT)
        .ok_or("wrong kernel architecture")? as usize;
    Ok(Template {
        sections,
        end,
        size,
        cpus: word(16).max(1) as usize,
        stack,
        stride: word(17) as usize,
    })
}

impl Template {
    fn unpack(self) -> Result<Ram> {
        let mut ram = Ram::allocate(self.size)?;
        for (p, data) in self.sections {
            ram.bytes()[p..p + data.len()].copy_from_slice(data);
        }
        // Only complete pages of the immutable embedded ELF data. After
        // unpacking, the VM owns its copy. Let the kernel reclaim the clean
        // page-cache mapping in this process without evicting other sandboxes.
        let first = (IMAGE.as_ptr() as usize).next_multiple_of(PAGE);
        let last = (IMAGE.as_ptr() as usize + IMAGE.len()) & !(PAGE - 1);
        if last > first {
            unsafe { libc::madvise(first as *mut _, last - first, libc::MADV_DONTNEED) };
        }
        Ok(ram)
    }
}

fn replenish(ram: &Ram, offset: usize) -> io::Result<()> {
    // The bootstrap page is owned by this CPU alone. Only the monitor
    // writes during initialization or a synchronous entropy request.
    let mut n = 0;
    while n < PAGE {
        let got = unsafe { libc::getrandom(ram.as_ptr().add(offset + n).cast(), PAGE - n, 0) };
        if got < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if got == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        n += got as usize;
    }
    Ok(())
}

impl Prepared {
    pub fn open(
        init: &Init,
        state: &trames_oci::State,
        cpus: usize,
        network: &mut Setup,
    ) -> Result<Self> {
        let template = template()?;
        let count = template.cpus;
        let cpus = if init.launch.cpus.is_some() {
            cpus
        } else {
            cpus.min(count)
        };
        if cpus == 0 || cpus > count {
            return Err(format!("guest image supports 1..={count} CPUs").into());
        }
        let sources = Sources::open(init)?;
        let gateway = network.guest(&init.launch)?;
        let directories: Vec<_> = sources.grants.iter().map(|g| g.directory).collect();
        let mut payload = b"TRMESOC8".to_vec();
        let hooks = &init.spec.hooks;
        let state = (!hooks.create_container.is_empty() || !hooks.start_container.is_empty())
            .then_some(state);
        serde_json::to_writer(
            &mut payload,
            &(&init.spec, directories, state, network.node()),
        )?;
        let mut devices = Vec::new();
        let (uid, gid) = sources.owner;
        for grant in sources.grants {
            devices.push(trames_vfs::export_host_grant_as(
                grant.file,
                grant.readonly,
                uid,
                gid,
            )?);
        }
        Ok(Self {
            devices,
            payload,
            gateway,
            cpus,
            template,
        })
    }
    pub(super) fn boot(
        self,
        init: &Init,
    ) -> Result<(Board, Vec<Processor>, Option<EthernetGateway>)> {
        let Template {
            end: start,
            cpus: count,
            stack,
            stride,
            ..
        } = self.template;
        let cpus = self.cpus;
        let mut ram = self.template.unpack()?;
        let image = ram.bytes();
        let mut entropy = Vec::new();
        for cpu in 0..cpus {
            let page = if count == 1 {
                0x101000
            } else {
                stack + cpu * stride + PAGE
            };
            if page + PAGE > start || !page.is_multiple_of(PAGE) {
                return Err("bad entropy slot".into());
            }
            entropy.push(page);
        }
        let end = start + self.payload.len();
        let disk = end.next_multiple_of(PAGE);
        let console = disk + WINDOW * cpus;
        let base = console + 3 * ports::STRIDE;
        let (heap, nic) = if self.gateway.is_some() {
            super::net::grant(base)
        } else {
            (base, [(19, 0), (20, 0), (21, 0), (22, 0)])
        };
        let ceiling = image.len();
        if heap >= ceiling.min(3 << 30) {
            return Err("launch data exceeds low RAM".into());
        }
        image[start..end].copy_from_slice(&self.payload);
        let size = init
            .spec
            .process
            .as_ref()
            .and_then(|p| p.console_size)
            .map(|s| (u64::from(s.height) << 16) | u64::from(s.width))
            .unwrap_or(0);
        for (index, value) in [
            (
                1,
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64,
            ),
            (3, start as u64),
            (4, self.payload.len() as u64),
            (5, heap as u64),
            (16, cpus as u64),
            (18, 1),
            (23, VERSION),
            (24, disk as u64),
            (25, WINDOW as u64),
            (27, 0x54524d5354545931),
            (28, console as u64),
            (29, ports::SIZE as u64),
            (30, size),
            // Discard/refault. Idle collection returns free blocks without
            // changing guest capacity or waiting for a host pressure signal.
            (41, 0x5452414d52414d31),
            (59, self.devices.len() as u64),
            (60, 0x54524d5354545932),
        ]
        .into_iter()
        .chain(nic)
        {
            let p = HEADER + index * 8;
            image[p..p + 8].copy_from_slice(&value.to_le_bytes());
        }
        for &page in &entropy {
            replenish(&ram, page)?;
        }
        let (machine, processors) = Machine::create(ram, cpus)?;
        Ok((
            Board {
                machine,
                console,
                devices: self.devices,
                disk,
                entropy,
                heap: heap..ceiling,
            },
            processors,
            self.gateway,
        ))
    }
}

impl Board {
    pub fn entropy(&self, cpu: usize) -> io::Result<()> {
        replenish(self.machine.ram(), self.entropy[cpu])
    }
    pub fn release(&self, cpu: usize) -> io::Result<()> {
        // Session transferred this dead arena extent and holds it until the
        // reply. Neither header, granted devices nor stacks belong to it.
        let base = self.machine.ram().as_ptr();
        let exchange = unsafe { base.add(self.entropy[cpu] + 64).cast::<[u64; 3]>() };
        let [start, len, kind] = unsafe { exchange.read_volatile() };
        let (start, len) = (start as usize, len as usize);
        if kind != 0
            || !self.heap.contains(&start)
            || len == 0
            || len > self.heap.end - start
            || (start | len) & 0x1f_ffff != 0
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let released =
            unsafe { libc::madvise(base.add(start).cast(), len, libc::MADV_DONTNEED) == 0 };
        unsafe {
            exchange
                .cast::<u64>()
                .add(2)
                .write_volatile(u64::from(released))
        };
        Ok(())
    }

    pub fn disk(&self, cpu: usize) -> io::Result<()> {
        // The issuing CPU is out of KVM_RUN. Each CPU owns a disjoint,
        // page-aligned window and the wire packet contains only integers.
        let p = unsafe {
            self.machine
                .ram()
                .as_ptr()
                .add(self.disk + WINDOW * cpu)
                .cast::<Packet>()
        };
        let mut packet = unsafe { p.read_volatile() };
        let (index, [op, id, n]) = packet
            .request
            .export_args()
            .ok_or(io::ErrorKind::InvalidData)?;
        if n > packet.length
            || packet.length as usize > WINDOW - size_of::<Packet>()
            || op > u32::MAX.into()
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let body = unsafe { p.add(1).cast::<u8>() };
        let mut input = vec![0; n as usize];
        unsafe { std::ptr::copy_nonoverlapping(body, input.as_mut_ptr(), input.len()) };
        let reply = self
            .devices
            .get(index as usize)
            .ok_or(Errno(9))
            .and_then(|grant| grant.request(op as u32, id, &input));
        packet.reply = [0; 3];
        packet.error = match reply {
            Ok(data) if data.len() <= packet.length as usize => {
                unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), body, data.len()) };
                packet.reply[0] = data.len() as u64;
                0
            }
            Ok(_) => 75,
            Err(e) => u64::from(e.0),
        };
        unsafe { p.write_volatile(packet) };
        Ok(())
    }
    /// Access the diagnostic and report only after all workers have joined.
    pub fn report(&self, result: Result<u8>) -> Result<u8> {
        let p = unsafe { self.machine.ram().as_ptr().add(HEADER) };
        let mut bytes = [0u8; PAGE];
        unsafe {
            std::ptr::copy_nonoverlapping(p, bytes.as_mut_ptr(), PAGE);
        }
        let message = bytes[1024..].split(|&x| x == 0).next().unwrap();
        let status = u64::from_le_bytes(bytes[67 * 8..68 * 8].try_into()?);
        match result {
            Err(e) if !message.is_empty() => {
                Err(format!("{e}: {}", String::from_utf8_lossy(message)).into())
            }
            Ok(code) if status != u64::from(code) => Err("inconsistent kernel exit record".into()),
            r => r,
        }
    }
}
