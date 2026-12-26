// SPDX-License-Identifier: GPL-3.0-or-later
//! The owner waits on OCI peers and device edges. A worker enters KVM once
//! per physical exit, without a host scheduler or an interval timer.
mod board;
mod ports;
use super::{control, Init, Result, Sandbox};
use board::Board;
pub(super) use board::Prepared;
use std::{sync::mpsc, thread};
use trames_host::{multiplex::SIGNAL, resident::Relay};
use trames_kvm::resident::{Device, Machine};
use trames_linux::{GuestOutput, HostWait};

struct Stop<'a>(&'a Machine);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}
type Completion = std::result::Result<u8, String>;

pub(super) fn execute(sandbox: &mut Sandbox, prepared: Prepared) -> Result<u8> {
    let (board, processors) = prepared.boot(&sandbox.init)?;
    let mut wait = HostWait::new()?;
    let mut relay = Relay::default();
    relay.bind(&sandbox.dir.entry("control.sock"))?;
    let (send, receive) = mpsc::channel();
    let result = thread::scope(|scope| -> Result<u8> {
        let _stop = Stop(&board.machine);
        for cpu in processors {
            let index = cpu.index();
            let wake = wait.wake();
            let send = send.clone();
            let b = &board;
            thread::Builder::new()
                .name(format!("vcpu-{index}"))
                .spawn_scoped(scope, move || {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        cpu.run(|device| match device {
                            Device::Entropy => b.entropy(index),
                            Device::Console => {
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
                    let _ = send.send(result);
                    wake.notify();
                })?;
        }
        drop(send);
        monitor(&board, sandbox, &mut wait, &mut relay, receive)
    });
    if sandbox.cancel {
        return Ok(137);
    }
    board.report(result)
}
fn monitor(
    board: &Board,
    sandbox: &mut Sandbox,
    wait: &mut HostWait,
    relay: &mut Relay,
    receive: mpsc::Receiver<Completion>,
) -> Result<u8> {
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
        while let Some(s) = sandbox.root_signal() {
            relay.bus.command(SIGNAL, u64::from(s));
        }
        let complete = receive.try_recv();
        progress |= ports::pump(board, sandbox, wait, relay)?;
        match complete {
            Ok(Ok(code)) if sandbox.start.is_none() => return Ok(code),
            Ok(Ok(code)) => {
                return Err(format!("kernel exited with {code} before starting init").into())
            }
            Ok(Err(e)) => return Err(e.into()),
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
