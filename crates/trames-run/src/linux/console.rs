// SPDX-License-Identifier: GPL-3.0-or-later
//! Bridge an OCI console socket to the existing Trames terminal adapter. The
//! host slave is raw so only the guest line discipline handles echo/signals.
use crate::Result;
use std::{
    io, mem,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
};
use trames_linux::HostWait;
use trames_oci::ConsoleSize;

pub fn attach(path: &Path, size: Option<ConsoleSize>) -> Result {
    let connection = UnixStream::connect(path)?;
    connection.set_nonblocking(true)?;
    let size = size.unwrap_or(ConsoleSize {
        height: 24,
        width: 80,
    });
    let window = libc::winsize {
        ws_row: size.height,
        ws_col: size.width,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let (mut m, mut s) = (-1, -1);
    // SAFETY: openpty fills both descriptors on success. No name buffer.
    let (master, slave) = unsafe {
        if libc::openpty(
            &mut m,
            &mut s,
            std::ptr::null_mut(),
            std::ptr::null(),
            &window,
        ) != 0
        {
            return Err(io::Error::last_os_error().into());
        }
        (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s))
    };
    // SAFETY: the new slave belongs exclusively to this detached session.
    unsafe {
        let mut termios = mem::zeroed();
        if libc::tcgetattr(s, &mut termios) != 0 {
            return Err(io::Error::last_os_error().into());
        }
        libc::cfmakeraw(&mut termios);
        if libc::tcsetattr(s, libc::TCSANOW, &termios) != 0
            || libc::ioctl(s, libc::TIOCSCTTY, 0) != 0
        {
            return Err(io::Error::last_os_error().into());
        }
        for fd in 0..3 {
            if libc::dup2(slave.as_raw_fd(), fd) == -1 {
                return Err(io::Error::last_os_error().into());
            }
        }
    }
    send_master(&connection, &master)?;
    Ok(())
}

fn send_master(socket: &UnixStream, master: &OwnedFd) -> io::Result<()> {
    let mut wait = HostWait::new()?;
    let mut name = *b"/dev/ptmx";
    let mut iov = libc::iovec {
        iov_base: name.as_mut_ptr().cast(),
        iov_len: name.len(),
    };
    // SAFETY: the control buffer is word aligned and accommodates one fd.
    // All pointers remain valid through sendmsg, which takes a new reference.
    unsafe {
        let len = mem::size_of::<libc::c_int>() as u32;
        let mut control = [0usize; 8];
        let mut msg: libc::msghdr = mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(len) as _;
        assert!((msg.msg_controllen as usize) <= mem::size_of_val(&control));
        let head = libc::CMSG_FIRSTHDR(&msg);
        (*head).cmsg_level = libc::SOL_SOCKET;
        (*head).cmsg_type = libc::SCM_RIGHTS;
        (*head).cmsg_len = libc::CMSG_LEN(len) as _;
        libc::CMSG_DATA(head)
            .cast::<libc::c_int>()
            .write_unaligned(master.as_raw_fd());
        loop {
            wait.begin();
            wait.watch(socket, true)?;
            let n = libc::sendmsg(socket.as_raw_fd(), &msg, libc::MSG_NOSIGNAL);
            if n > 0 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            match e.kind() {
                io::ErrorKind::WouldBlock => wait.wait()?,
                io::ErrorKind::Interrupted => (),
                _ => return Err(e),
            }
        }
    }
}
