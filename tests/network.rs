// SPDX-License-Identifier: GPL-3.0-or-later
//! Small deterministic Linux service used by network.py.
use std::{
    io::{self, BufRead, BufReader, Write},
    net::{TcpListener, UdpSocket},
    time::Duration,
};

fn main() -> io::Result<()> {
    let addr = if std::env::args().nth(1).as_deref() == Some("v6") {
        "[::]:8080"
    } else {
        "0.0.0.0:8080"
    };
    let tcp = TcpListener::bind(addr)?;
    let udp = UdpSocket::bind(addr)?;
    let payload: Vec<u8> = (0..=255).cycle().take(132_113).collect();
    println!("ready");
    for _ in 0..3 {
        let (mut stream, _) = tcp.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(8)))?;
        let mut input = BufReader::new(&stream);
        let mut line = String::new();
        input.read_line(&mut line)?;
        assert_eq!(line, "GET /binary HTTP/1.1\r\n");
        loop {
            line.clear();
            let n = input.read_line(&mut line)?;
            if n == 0 || line == "\r\n" {
                break;
            }
        }
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )?;
        stream.write_all(&payload)?;
    }
    udp.set_read_timeout(Some(Duration::from_secs(8)))?;
    let mut buf = [0; 1500];
    for _ in 0..3 {
        let (n, addr) = udp.recv_from(&mut buf)?;
        udp.send_to(&buf[..n], addr)?;
    }
    Ok(())
}
