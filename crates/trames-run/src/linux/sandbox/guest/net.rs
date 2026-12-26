// SPDX-License-Identifier: GPL-3.0-or-later
//! Monitor side of the Session NIC. The control owner drives this queue
//! on packet, socket, DNS and timer events alongside the other devices.
use super::{Board, Result};
use std::collections::VecDeque;
use trames_linux::HostWait;
use trames_net::{
    virtio::{Device, Layout},
    EthernetFrame, EthernetGateway,
};

const COUNT: usize = 256;
pub(super) const VERSION: u64 = 0x5452_4d53_4e45_5431;
const STRIDE: usize = 2048;
fn layout() -> Layout {
    Layout::new(COUNT, STRIDE).unwrap()
}

pub(super) fn grant(base: usize) -> (usize, [(usize, u64); 4]) {
    (
        base + layout().bytes(),
        [
            (19, VERSION),
            (20, base as u64),
            (21, COUNT as u64),
            (22, STRIDE as u64),
        ],
    )
}

pub(super) struct Network<'a> {
    board: &'a Board,
    device: Device,
    gateway: EthernetGateway,
    rx: VecDeque<EthernetFrame>,
}

impl<'a> Network<'a> {
    pub fn attach(board: &'a Board, gateway: EthernetGateway) -> Result<Self> {
        let offset = board.console + 3 * super::ports::STRIDE;
        // SAFETY: the immutable low-RAM layout reserves the full device
        // grant after the consoles. Board outlives this single queue owner.
        let device = unsafe {
            Device::new(
                board.machine.ram().as_ptr().add(offset),
                offset as u64,
                layout(),
            )
        }
        .ok_or("invalid network grant")?;
        Ok(Self {
            board,
            device,
            gateway,
            rx: VecDeque::new(),
        })
    }
    fn reply(&mut self, frame: EthernetFrame) {
        // A stalled guest cannot grow an unbounded backlog. Like an
        // Ethernet device, drop on receive overflow and let TCP recover.
        if self.rx.len() < COUNT {
            self.rx.push_back(frame);
        }
    }
    pub fn pump(&mut self, wait: &mut HostWait) -> Result<bool> {
        let mut changed = false;
        for _ in 0..COUNT {
            let Some(frame) = self.device.pop_tx()? else {
                break;
            };
            changed = true;
            if let Some(reply) = self.gateway.ingress(&frame) {
                self.reply(reply);
            }
        }
        for frame in self.gateway.poll() {
            self.reply(frame);
        }
        while let Some(frame) = self.rx.front() {
            if !self.device.push_rx(frame)? {
                break;
            }
            self.rx.pop_front();
            changed = true;
        }
        if changed {
            self.board.machine.interrupt()?;
        }
        self.gateway.interest(wait)?;
        Ok(changed)
    }
}
