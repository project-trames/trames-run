// SPDX-License-Identifier: GPL-3.0-or-later
//! Concurrent open and append workload for tests/append.py.
use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::Barrier,
    thread,
};

fn main() {
    let args = env::args().collect::<Vec<_>>();
    let root = Path::new(&args[1]);
    let writers = args[2].parse::<u32>().unwrap();
    let rounds = args[3].parse::<u32>().unwrap();
    let existing = args[4] == "existing";
    let exclusive = args[4] == "exclusive";
    let gate = Barrier::new(writers as usize);
    fs::create_dir(root).unwrap();

    // Write one tagged record per successful open. A competitor can win
    // O_EXCL, but a guest must never see internal namespace contention.
    let failures = thread::scope(|scope| {
        let mut jobs = vec![];
        for id in 0..writers {
            let gate = &gate;
            jobs.push(scope.spawn(move || {
                let mut errors = 0;
                for round in 0..rounds {
                    let path = root.join(round.to_string());
                    if id == 0 && existing {
                        fs::File::create(&path).unwrap();
                    }
                    let record = (u64::from(round) << 32 | u64::from(id)).to_le_bytes();
                    gate.wait();
                    let result = OpenOptions::new()
                        .append(true)
                        .create(true)
                        .create_new(exclusive)
                        .open(&path);
                    let (op, error) = match result {
                        Ok(mut file) => match file.write_all(&record) {
                            Ok(()) => continue,
                            Err(e) => ("write", e),
                        },
                        Err(e) if exclusive && e.kind() == io::ErrorKind::AlreadyExists => continue,
                        Err(e) => ("open", e),
                    };
                    if errors < 3 {
                        eprintln!("writer {id} round {round} {op} failed with {error}");
                    }
                    errors += 1;
                }
                errors
            }));
        }
        jobs.into_iter().map(|j| j.join().unwrap()).sum::<usize>()
    });
    let mut bad = 0;
    for round in 0..rounds {
        let bytes = fs::read(root.join(round.to_string())).unwrap_or_default();
        let mut got = bytes
            .chunks_exact(8)
            .map(|record| u64::from_le_bytes(record.try_into().unwrap()))
            .collect::<Vec<_>>();
        got.sort_unstable();
        let base = u64::from(round) << 32;
        let expected = base..base + u64::from(writers);
        let correct = if exclusive {
            got.len() == 1 && expected.contains(&got[0])
        } else {
            got.iter().copied().eq(expected)
        };
        if !bytes.len().is_multiple_of(8) || !correct {
            if bad < 3 {
                eprintln!("round {round} produced {} bytes, tags {got:?}", bytes.len());
            }
            bad += 1;
        }
    }
    println!("{writers} writers {rounds} files, {failures} errors, {bad} invalid files");
    assert_eq!((failures, bad), (0, 0));
}
