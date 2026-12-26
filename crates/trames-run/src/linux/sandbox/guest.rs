// SPDX-License-Identifier: GPL-3.0-or-later
//! The owner waits on OCI peers and device edges. A worker enters KVM once
//! per physical exit, without a host scheduler or an interval timer.
mod board;
mod net;
mod ports;
use super::{control, Init, Result, Sandbox};
pub(in crate::linux) use board::capacity;
use board::Board;
pub(super) use board::Prepared;
use std::{io, sync::mpsc, thread};
use trames_host::{
    multiplex::{SIGNAL, SIGNAL_ALL},
    resident::Relay,
};
use trames_kvm::resident::{Device, Machine};
use trames_linux::{GuestOutput, HostWait};

struct Stop<'a>(&'a Machine);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}
enum Event {
    Created(mpsc::SyncSender<()>),
    Exit(std::result::Result<u8, String>),
}

pub(super) fn execute(sandbox: &mut Sandbox, prepared: Prepared) -> Result<u8> {
    let (board, processors, gateway) = prepared.boot(&sandbox.init)?;
    let mut network = gateway
        .map(|g| net::Network::attach(&board, g))
        .transpose()?;
    let mut wait = HostWait::new()?;
    let mut relay = Relay::default();
    let (send, receive) = mpsc::channel();
    let result = thread::scope(|scope| -> Result<u8> {
        let _stop = Stop(&board.machine);
        for cpu in processors {
            let index = cpu.index();
            let mut creating = sandbox.create.is_some() && index == 0;
            let wake = wait.wake();
            let send = send.clone();
            let b = &board;
            thread::Builder::new()
                .name(format!("vcpu-{index}"))
                .spawn_scoped(scope, move || {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        cpu.run(|device| match device {
                            Device::Entropy => b.entropy(index),
                            Device::Console if creating => {
                                // Before console attachment the boot CPU can
                                // only ring to acknowledge the create phase.
                                // Park in this synchronous exit. Dropping the
                                // sender cancels the wait on every error path.
                                creating = false;
                                let (start, gate) = mpsc::sync_channel(0);
                                send.send(Event::Created(start))
                                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
                                wake.notify();
                                gate.recv().map_err(|_| io::ErrorKind::BrokenPipe.into())
                            }
                            Device::Console | Device::Network => {
                                wake.notify();
                                Ok(())
                            }
                            Device::Disk => b.disk(index),
                            Device::Release => b.release(index),
                        })
                    }));
                    let result = match outcome {
                        Ok(Ok(Some(code))) => Ok(code),
                        Ok(Ok(None)) => return,
                        Ok(Err(e)) => Err(format!("vCPU {index}: {e}")),
                        Err(_) => Err(format!("vCPU {index} panicked")),
                    };
                    let _ = send.send(Event::Exit(result));
                    wake.notify();
                })?;
        }
        drop(send);
        monitor(
            &board,
            sandbox,
            &mut wait,
            &mut relay,
            &mut network,
            receive,
        )
    });
    if sandbox.cancel {
        return Ok(137);
    }
    // A signal accepted while waiting for START has no guest exit record.
    if result.is_ok() && sandbox.record.state.status == trames_oci::Status::Created {
        return result;
    }
    board.report(result)
}
fn monitor(
    board: &Board,
    sandbox: &mut Sandbox,
    wait: &mut HostWait,
    relay: &mut Relay,
    network: &mut Option<net::Network<'_>>,
    receive: mpsc::Receiver<Event>,
) -> Result<u8> {
    if sandbox.create.is_some() {
        let event = loop {
            wait.begin();
            let progress = match network {
                Some(nic) => nic.pump(wait)?,
                None => false,
            };
            match receive.try_recv() {
                Ok(event) => break event,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err("guest stopped during create".into())
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if !progress {
                        wait.wait()?;
                    }
                }
            }
        };
        match event {
            Event::Created(start) => {
                if let Some(code) = sandbox.ready()? {
                    return Ok(code);
                }
                start.send(())?;
            }
            Event::Exit(Err(e)) => return Err(e.into()),
            Event::Exit(Ok(code)) => {
                return Err(format!("kernel exited with {code} during create").into())
            }
        }
    }
    relay.bind(&sandbox.dir.entry("control.sock"))?;
    loop {
        wait.begin();
        sandbox.host_interest(wait)?;
        if let Some(signals) = &sandbox.signals {
            signals.drain();
        }
        let before = sandbox.control.generation();
        let mut progress = false;
        if let Some((peer, op)) = sandbox.control.next()? {
            let result = if op == control::PAUSE && !sandbox.paused() {
                if board.machine.pause() {
                    let r = sandbox.handle(op);
                    if r.is_err() {
                        board.machine.resume();
                    }
                    r
                } else {
                    Err("guest stopped".into())
                }
            } else {
                let r = sandbox.handle(op);
                if op == control::RESUME && r.is_ok() {
                    board.machine.resume();
                }
                r
            };
            let _ = control::reply(&peer, result.map_err(|e| e.to_string()));
            if sandbox.cancel {
                return Ok(137);
            }
            progress = true;
        }
        progress |= before != sandbox.control.generation();
        if let Some(s) = sandbox.all_signal() {
            relay.bus.command(SIGNAL_ALL, u64::from(s));
        }
        while let Some(s) = sandbox.root_signal() {
            relay.bus.command(SIGNAL, u64::from(s));
        }
        if let Some(nic) = network {
            if !sandbox.paused() {
                progress |= nic.pump(wait)?;
            }
        }
        let complete = receive.try_recv();
        progress |= ports::pump(board, sandbox, wait, relay)?;
        match complete {
            Ok(Event::Exit(Ok(code))) if sandbox.start.is_none() => return Ok(code),
            Ok(Event::Exit(Ok(code))) => {
                return Err(format!("kernel exited with {code} before starting init").into())
            }
            Ok(Event::Exit(Err(e))) => return Err(e.into()),
            Ok(Event::Created(_)) => return Err("duplicate guest create acknowledgment".into()),
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err("all guest CPUs went offline".into())
            }
            Err(mpsc::TryRecvError::Empty) => (),
        }
        if !progress {
            wait.wait()?;
        }
    }
}
