// SPDX-License-Identifier: GPL-3.0-or-later
//! Small deterministic Linux service used by network.py.
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream, ToSocketAddrs, UdpSocket},
    time::Duration,
};

fn client(name: &str, expected: &str) -> io::Result<()> {
    let found = (name, 8080).to_socket_addrs();
    if expected == "absent" {
        assert!(
            found.is_err() || found?.next().is_none(),
            "unexpected DNS record: {name}"
        );
        return Ok(());
    }
    let peer = expected.parse::<std::net::IpAddr>().unwrap();
    let addr = found?.find(|a| a.ip() == peer).expect("live DNS record");
    eprintln!("{name} resolved to {peer}");
    if std::env::args().nth(1).as_deref() == Some("resolve") {
        return Ok(());
    }
    let timeout = Duration::from_secs(6);
    for i in 0..3 {
        let mut tcp = TcpStream::connect_timeout(&addr, timeout)?;
        tcp.set_read_timeout(Some(timeout))?;
        tcp.write_all(b"GET /binary HTTP/1.1\r\nHost: db.trames\r\n\r\n")?;
        let mut data = Vec::new();
        tcp.read_to_end(&mut data)?;
        let payload = data
            .strip_prefix(b"HTTP/1.1 200 OK\r\nContent-Length: 132113\r\nConnection: close\r\n\r\n")
            .unwrap();
        assert_eq!(payload.len(), 132_113);
        assert!(payload
            .iter()
            .copied()
            .eq((0u8..=255).cycle().take(132_113)));
        eprintln!("tcp {i} ok");
    }
    let udp = UdpSocket::bind(if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })?;
    udp.set_read_timeout(Some(timeout))?;
    for size in [4, 1240, 11] {
        let payload = vec![0x23; size];
        udp.send_to(&payload, addr)?;
        let mut buf = [0; 1500];
        let (n, from) = udp.recv_from(&mut buf)?;
        assert_eq!(from, addr);
        assert_eq!(&buf[..n], payload);
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let args = std::env::args().collect::<Vec<_>>();
    if matches!(args.get(1).map(String::as_str), Some("client" | "resolve")) {
        return client(&args[2], &args[3]);
    }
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
