// SPDX-License-Identifier: GPL-3.0-or-later
//! Hold a single dirty address space across thread creation and exit.
use std::{
    hint::black_box,
    io::{self, Write},
    sync::Barrier,
    thread,
};

fn stop() {
    println!("ready");
    io::stdout().flush().unwrap();
    let mut line = String::new();
    assert_eq!(io::stdin().read_line(&mut line).unwrap(), 3);
    assert_eq!(line, "go\n");
}

fn main() {
    let memory = vec![0x57u8; 32 * 1024 * 1024];
    black_box(&memory);
    stop();
    let phase = Barrier::new(5);
    thread::scope(|s| {
        let mut workers = Vec::new();
        for _ in 0..4 {
            workers.push(s.spawn(|| {
                assert_eq!(black_box(&memory)[0], 0x57);
                phase.wait();
                phase.wait();
            }));
        }
        phase.wait();
        stop();
        phase.wait();
        for worker in workers {
            worker.join().unwrap();
        }
    });
    stop();
    black_box(memory);
}
