// SPDX-License-Identifier: GPL-3.0-or-later
//! One operation per connection. Stream framing is a single request byte
//! followed by a bounded reply and EOF. Readiness belongs to HostWait.
use super::state::Directory;
use crate::Result;
use std::{
    io::{self, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    time::Duration,
};
use trames_linux::HostWait;

pub const START: u8 = 128;
pub const PAUSE: u8 = 129;
pub const RESUME: u8 = 130;
pub const KILL_ALL: u8 = 131;
pub const MAX_SIGNAL: u8 = 64;

// 0 is a liveness check for either target. Retain the original cancellation
// byte for SIGKILL and keep broadcast signals disjoint from lifecycle ops.
const ALL_OFFSET: u8 = u8::MAX - MAX_SIGNAL;
pub fn signal_request(sig: u8, all: bool) -> u8 {
    match (sig, all) {
        (0, _) | (_, false) => sig,
        (9, true) => KILL_ALL,
        (_, true) => ALL_OFFSET + sig,
    }
}
pub fn target(op: u8) -> (u8, bool) {
    if op > ALL_OFFSET {
        (op - ALL_OFFSET, true)
    } else {
        (op, false)
    }
}

pub fn reply(mut socket: &UnixStream, result: std::result::Result<(), String>) -> io::Result<()> {
    match result {
        Ok(()) => socket.write_all(b"OK\n"),
        Err(msg) => writeln!(socket, "error: {msg}"),
    }
}
pub fn response(socket: &UnixStream) -> Result {
    let mut buf = String::new();
    socket.take(65536).read_to_string(&mut buf)?;
    match buf.as_str() {
        "OK\n" => Ok(()),
        "" => Err("sandbox closed the connection without a reply".into()),
        _ => Err(buf.trim().to_string().into()),
    }
}
pub fn request(dir: &Directory, op: u8) -> Result {
    let mut socket = UnixStream::connect(dir.entry("control.sock"))?;
    // The hook policy can explicitly allow more than a minute or no
    // deadline. Abandoning START midway would give a spurious failure.
    if op != START {
        socket.set_read_timeout(Some(Duration::from_secs(60)))?;
    }
    socket.write_all(&[op])?;
    socket.shutdown(std::net::Shutdown::Write)?;
    response(&socket)
}

pub struct Control {
    socket: UnixListener,
    peers: Vec<UnixStream>,
    generation: u64,
}
impl Control {
    pub fn bind(dir: &Directory) -> Result<Self> {
        let socket = UnixListener::bind(dir.entry("control.sock"))?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            peers: vec![],
            generation: 0,
        })
    }
    pub fn interest(&self, wait: &mut HostWait) -> io::Result<()> {
        wait.watch(&self.socket, false)?;
        for peer in &self.peers {
            wait.watch(peer, false)?;
        }
        Ok(())
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn next(&mut self) -> io::Result<Option<(UnixStream, u8)>> {
        match self.socket.accept() {
            Ok((peer, _)) => {
                peer.set_nonblocking(true)?;
                self.peers.push(peer);
                self.generation = self.generation.wrapping_add(1);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
        let mut i = 0;
        while i < self.peers.len() {
            let mut buf = [0];
            match self.peers[i].read(&mut buf) {
                Ok(1) => return Ok(Some((self.peers.swap_remove(i), buf[0]))),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    i += 1
                }
                _ => {
                    self.peers.swap_remove(i);
                    self.generation = self.generation.wrapping_add(1);
                }
            }
        }
        Ok(None)
    }
    pub fn blocking(&mut self) -> Result<(UnixStream, u8)> {
        let mut wait = HostWait::new()?;
        loop {
            wait.begin();
            self.interest(&mut wait)?;
            if let Some(request) = self.next()? {
                return Ok(request);
            }
            // A just-accepted partial request also needs registration.
            wait.begin();
            self.interest(&mut wait)?;
            wait.wait()?;
        }
    }
}
