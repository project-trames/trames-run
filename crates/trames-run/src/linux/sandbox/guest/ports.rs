// SPDX-License-Identifier: GPL-3.0-or-later
//! Single producer / single consumer rings shared with guest/common/console.rs.
//! Arm before checking a queue. A single IRQ covers all channels.
use super::{board::Board, Result, Sandbox};
use std::{
    io,
    os::fd::BorrowedFd,
    sync::atomic::{
        AtomicU32,
        Ordering::{AcqRel, Acquire, Release},
    },
};
use trames_host::resident::Relay;
use trames_linux::{GuestOutput, HostWait, TerminalEvent};

pub(super) const SIZE: usize = 65536;
pub(super) const STRIDE: usize = 4096 + 3 * SIZE;
const INPUT: usize = 0;
const OUTPUT: usize = 1;
const EVENTS: usize = 2;

struct Port<'a> {
    board: &'a Board,
    offset: usize,
}
impl<'a> Port<'a> {
    fn new(board: &'a Board, index: usize) -> Self {
        let p = Self {
            board,
            offset: board.console + STRIDE * index,
        };
        p.reg(8).swap(0, AcqRel);
        p
    }
    fn reg(&self, index: usize) -> &AtomicU32 {
        // Host-chosen, aligned register in the reserved device page.
        unsafe {
            &*self
                .board
                .machine
                .ram()
                .as_ptr()
                .add(self.offset + 64 * index)
                .cast()
        }
    }
    fn region(&self, ring: usize) -> io::Result<(u32, usize)> {
        let head = self.reg(2 * ring).load(Acquire);
        let tail = self.reg(2 * ring + 1).load(Acquire);
        let used = tail.wrapping_sub(head) as usize;
        if used > SIZE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(if ring == OUTPUT {
            (head, used)
        } else {
            (tail, SIZE - used)
        })
    }
    fn data(&self, ring: usize, pos: u32) -> (*mut u8, usize) {
        let i = pos as usize % SIZE;
        let offset = self.offset + 4096 + SIZE * ring + i;
        (
            unsafe { self.board.machine.ram().as_ptr().add(offset) },
            SIZE - i,
        )
    }
    fn put(&self, ring: usize, bytes: &[u8]) -> io::Result<usize> {
        let (tail, left) = self.region(ring)?;
        let (p, room) = self.data(ring, tail);
        let n = bytes.len().min(room).min(left);
        if n != 0 {
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, n) };
            self.reg(2 * ring + 1)
                .store(tail.wrapping_add(n as u32), Release);
        }
        Ok(n)
    }
    fn drain(&self, wait: &mut HostWait, fd: i32, buf: &mut [u8]) -> io::Result<bool> {
        let (head, count) = self.region(OUTPUT)?;
        if count == 0 {
            return Ok(false);
        }
        let (p, room) = self.data(OUTPUT, head);
        let n = count.min(room).min(buf.len()).min(4096);
        unsafe { std::ptr::copy_nonoverlapping(p, buf.as_mut_ptr(), n) };
        // Keep lifecycle traffic responsive when a pipe reader is slow.
        let mut interest = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut interest, 1, 0) };
        let wrote = if ready > 0 {
            unsafe { libc::write(fd, buf.as_ptr().cast(), n) }
        } else {
            ready as isize
        };
        if wrote > 0 {
            self.reg(2).store(head.wrapping_add(wrote as u32), Release);
            return Ok(true);
        }
        if wrote < 0 {
            let e = io::Error::last_os_error();
            match e.kind() {
                io::ErrorKind::Interrupted => return Ok(true),
                io::ErrorKind::WouldBlock => (),
                _ => return Err(e),
            }
        }
        wait.watch(unsafe { BorrowedFd::borrow_raw(fd) }, true)?;
        Ok(false)
    }
    fn input(
        &self,
        sandbox: &mut Sandbox,
        wait: &mut HostWait,
        buf: &mut [u8],
    ) -> io::Result<bool> {
        if self.reg(6).load(Acquire) != 0 {
            return Ok(false);
        }
        let (tail, free) = self.region(INPUT)?;
        if free == 0 {
            return Ok(false);
        }
        let (_, room) = self.data(INPUT, tail);
        let len = free.min(room).min(buf.len());
        match sandbox.poll_stdin(&mut buf[..len]) {
            Ok(0) => self.reg(6).store(1, Release),
            Ok(n) => {
                self.put(INPUT, &buf[..n])?;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                wait.watch(io::stdin(), false)?;
                return Ok(false);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(true),
            Err(e) if e.raw_os_error() == Some(libc::EIO) => self.reg(6).store(2, Release),
            Err(e) => return Err(e),
        }
        Ok(true)
    }
    fn resize(&self, sandbox: &mut Sandbox) -> io::Result<bool> {
        if self.region(EVENTS)?.1 < 8 {
            return Ok(false);
        }
        if let Some(TerminalEvent::Resize { rows, columns }) = sandbox.terminal_event() {
            let mut record = [0u8; 8];
            record[0] = 1;
            record[4..6].copy_from_slice(&columns.to_le_bytes());
            record[6..].copy_from_slice(&rows.to_le_bytes());
            self.put(EVENTS, &record)?;
            return Ok(true);
        }
        Ok(false)
    }
    fn ring(&self, changed: bool) -> bool {
        changed && self.reg(7).swap(1, AcqRel) == 0
    }
}
pub fn pump(
    board: &Board,
    sandbox: &mut Sandbox,
    wait: &mut HostWait,
    relay: &mut Relay,
) -> Result<bool> {
    let stdio = Port::new(board, 0);
    let stderr = Port::new(board, 1);
    let commands = Port::new(board, 2);
    if sandbox.start.is_some() && commands.reg(11).load(Acquire) == 1 {
        sandbox.started()?;
    }
    let mut buf = [0u8; 16384];
    let mut io = stdio.drain(wait, libc::STDOUT_FILENO, &mut buf)?;
    let err = stderr.drain(wait, libc::STDERR_FILENO, &mut buf)?;
    if sandbox.start.is_none() && !sandbox.paused() {
        io |= stdio.input(sandbox, wait, &mut buf)?;
        io |= stdio.resize(sandbox)?;
    }
    let (head, count) = commands.region(OUTPUT)?;
    let mut changed = count != 0;
    if changed {
        let (p, room) = commands.data(OUTPUT, head);
        let n = count.min(room).min(buf.len());
        unsafe { std::ptr::copy_nonoverlapping(p, buf.as_mut_ptr(), n) };
        relay.bus.incoming.extend_from_slice(&buf[..n]);
        commands.reg(2).store(head.wrapping_add(n as u32), Release);
    }
    let progress = relay.tick(wait, &sandbox.dir.entry("control.sock"))?;
    if !relay.bus.outgoing.is_empty() {
        let n = commands.put(INPUT, relay.bus.outgoing.as_slices().0)?;
        relay.bus.outgoing.drain(..n);
        changed |= n != 0;
    }
    if stdio.ring(io) | stderr.ring(err) | commands.ring(changed) {
        board.machine.interrupt()?;
    }
    Ok(io || err || changed || progress)
}
