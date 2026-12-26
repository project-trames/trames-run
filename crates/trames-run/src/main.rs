// SPDX-License-Identifier: GPL-3.0-or-later
#![recursion_limit = "1024"]
mod cli;
mod features;
#[cfg(target_os = "linux")]
mod kernel;
#[cfg(target_os = "linux")]
mod linux;

use std::io::Write;
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> std::process::ExitCode {
    let mut log = cli::Log::default();
    match run(&mut log) {
        Ok(code) => code.into(),
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "trames-run: {e}");
            if let Err(err) = log.error(&e.to_string()) {
                eprintln!("trames-run: log: {err}");
            }
            1.into()
        }
    }
}

fn run(log: &mut cli::Log) -> Result<u8> {
    let args: Vec<_> = std::env::args_os()
        .skip(1)
        .map(|s| s.into_string().map_err(|_| "expected UTF-8 arguments"))
        .collect::<std::result::Result<_, _>>()?;
    #[cfg(target_os = "linux")]
    if args == ["__boot"] {
        return linux::boot();
    }
    #[cfg(target_os = "linux")]
    if args == ["__exec"] {
        return linux::exec_proxy();
    }
    let cli = cli::Cli::parse(args, log)?;
    match cli.command.as_str() {
        "help" => print!("{}", cli::HELP),
        "version" => println!(
            "trames-run {}\nspec: {}",
            env!("CARGO_PKG_VERSION"),
            trames_oci::OCI_VERSION
        ),
        "spec" => cli.write_spec()?,
        "features" => println!(
            "{}",
            serde_json::to_string_pretty(&features::document(cli.launch.backend))?
        ),
        #[cfg(target_os = "linux")]
        _ => return linux::dispatch(cli),
        #[cfg(not(target_os = "linux"))]
        _ => return Err("container execution requires Linux KVM (amd64 or aarch64)".into()),
    }
    Ok(0)
}
