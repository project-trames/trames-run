// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    control::{self, Control},
    rootfs,
    state::{Directory, Record},
    Init,
};
use crate::{cli::Backend, Result};
use std::{
    io::{self, Write},
    os::unix::net::UnixStream,
    sync::Arc,
};
use trames_cli_common::{signals::Signals, terminal::window_size};
use trames_host::exec::Server;
use trames_linux::{GuestOutput, HostSpawn, HostState, HostWait, HostWake, OutputFd};
use trames_oci::{Operation, Status};
use trames_session::{seccomp, MemoryLimits, ProcessPolicy, Runtime, RuntimeOptions};

fn process_policy(spec: &trames_oci::Spec) -> Result<ProcessPolicy> {
    let mut policy = ProcessPolicy::default();
    if let Some(p) = &spec.process {
        policy.oom_score_adj = p.oom_score_adj;
        for r in &p.rlimits {
            policy.limits.push((r.resource()?, (r.soft, r.hard)));
        }
    }
    if let Some(profile) = &spec.linux.seccomp {
        #[cfg(target_arch = "aarch64")]
        let abi = trames_oci::seccomp::Abi::Aarch64;
        #[cfg(target_arch = "x86_64")]
        let abi = trames_oci::seccomp::Abi::Amd64;
        if abi.audit() != seccomp::ARCH {
            return Err("guest audit architecture mismatch".into());
        }
        let code = profile
            .compile(abi)?
            .into_iter()
            .map(|i| seccomp::Instruction {
                code: i.code,
                yes: i.yes,
                no: i.no,
                value: i.value,
            })
            .collect();
        let filter = Arc::new(seccomp::Filter::validate(code)?);
        let published = seccomp::Published::new(Default::default());
        published.install(&filter)?;
        policy.seccomp = published.current().clone();
    }
    Ok(policy)
}
use trames_vfs::{ConsoleIo, ConsoleStream, NativeConsole, Vfs};

pub struct Sandbox {
    pub dir: Directory,
    pub record: Record,
    init: Init,
    vfs: Option<Vfs>,
    policy: ProcessPolicy,
    control: Control,
    start: Option<UnixStream>,
    exec: Option<Server>,
    console: Arc<dyn ConsoleIo>,
    signals: Option<Signals>,
    window: Option<(u16, u16)>,
    signal: Option<u32>,
    wake: Option<Arc<HostWake>>,
    cancel: bool,
}

impl Sandbox {
    pub fn prepare(init: Init, dir: Directory, record: Record) -> Result<Self> {
        if init.launch.backend != Backend::Hosted {
            return Err("Guest KVM backend is not available in this build".into());
        }
        let hooks = &init.spec.hooks;
        if [
            &hooks.create_runtime,
            &hooks.create_container,
            &hooks.prestart,
            &hooks.start_container,
            &hooks.poststart,
            &hooks.poststop,
        ]
        .iter()
        .any(|list| !list.is_empty())
        {
            return Err("unsupported OCI hook".into());
        }
        let doctor = trames_kvm::Doctor::inspect();
        doctor.require_probe()?;
        if init
            .launch
            .cpus
            .zip(doctor.max_vcpus)
            .is_some_and(|(n, max)| n > max)
        {
            return Err("requested CPUs exceed KVM capability".into());
        }
        let policy = process_policy(&init.spec)?;
        let vfs = rootfs::prepare(&init)?;
        let control = Control::bind(&dir)?;
        if let Some(path) = &init.launch.console_socket {
            super::console::attach(
                path,
                init.spec.process.as_ref().and_then(|p| p.console_size),
            )?;
        }
        let console = Arc::new(NativeConsole::stdio());
        Ok(Self {
            init,
            dir,
            record,
            vfs: Some(vfs),
            policy,
            control,
            exec: None,
            console,
            start: None,
            signals: None,
            window: None,
            signal: None,
            wake: None,
            cancel: false,
        })
    }

    fn transition(&mut self, op: Operation) -> Result {
        let mut next = self.record.clone();
        next.state.status = next.state.status.transition(op)?;
        self.dir.save(&next)?;
        self.record = next;
        Ok(())
    }

    pub fn run(&mut self) -> Result<u8> {
        loop {
            let (peer, op) = self.control.blocking()?;
            match op {
                control::START => {
                    self.start = Some(peer);
                    return self.execute();
                }
                0 => {
                    let _ = control::reply(&peer, Ok(()));
                }
                9 | control::KILL_ALL => {
                    let _ = control::reply(&peer, Ok(()));
                    return Ok(137);
                }
                1..=control::MAX_SIGNAL => {
                    let _ = control::reply(&peer, Ok(()));
                    if !matches!(op, 17 | 18 | 19 | 20 | 21 | 22 | 23 | 28) {
                        return Ok(128 + op);
                    }
                }
                _ => {
                    let _ = control::reply(&peer, Err("container has not started".into()));
                }
            }
        }
    }

    pub fn finish(&mut self, result: &Result<u8>) -> Result {
        // A failed start wakes a caller that may immediately reap us. Publish
        // the final state before replying, including on image lookup failure.
        self.record.stop(Some(*result.as_ref().unwrap_or(&1)));
        self.dir.save(&self.record)?;
        if let Some(peer) = self.start.take() {
            let message = result
                .as_ref()
                .err()
                .map_or_else(|| "execution did not start".into(), |e| e.to_string());
            let _ = control::reply(&peer, Err(message));
        }
        Ok(())
    }

    fn execute(&mut self) -> Result<u8> {
        let p = self
            .init
            .spec
            .process
            .as_ref()
            .ok_or("no process specified in config.json")?;
        let mut vfs = self.vfs.take().ok_or("already started")?;
        self.signals = Some(Signals::install()?);
        let (file, argv) = rootfs::process(&mut vfs, p)?;
        let limits = &self.init.spec.linux.resources;
        let total = limits.memory.limit.filter(|&n| n > 0).map(|n| n as usize);
        let options = RuntimeOptions {
            memory_limits: MemoryLimits::configured(None, total)?,
            ..Default::default()
        };
        let mut runtime =
            Runtime::<trames_kvm::Cpu>::load_file_with_options(file, &argv, &p.env, vfs, options)?;
        let available = std::thread::available_parallelism().map_or(1, |n| n.get());
        let cap = limits
            .cpu
            .quota
            .filter(|&q| q > 0)
            .map(|q| (q as u64).div_ceil(limits.cpu.period.unwrap_or(100000)) as usize);
        runtime.cpu_count = self
            .init
            .launch
            .cpus
            .unwrap_or_else(|| available.min(cap.unwrap_or(available)));
        if p.terminal {
            let mut terminal = trames_session::Terminal::default();
            if let Some(s) = p.console_size {
                terminal.window[..2].copy_from_slice(&s.height.to_le_bytes());
                terminal.window[2..4].copy_from_slice(&s.width.to_le_bytes());
            }
            runtime.enable_terminal(terminal)?;
        }
        self.exec = Some(
            Server::bind(&self.dir.entry("control.sock"), p.env.clone())?
                .with_admission(super::exec::configure),
        );
        let policy = std::mem::take(&mut self.policy);
        match runtime.run_with_policy(self, u64::MAX, policy) {
            Ok(exit) => Ok(exit.code),
            Err(trames_session::RuntimeError::Cancelled) if self.cancel => Ok(137),
            Err(e) => Err(e.into()),
        }
    }

    fn handle(&mut self, op: u8) -> Result {
        match op {
            control::PAUSE => self.transition(Operation::Pause),
            control::RESUME => self.transition(Operation::Resume),
            0..=control::MAX_SIGNAL | control::KILL_ALL => {
                self.record.state.status.transition(Operation::Kill)?;
                match op {
                    0 => (),
                    control::KILL_ALL | 9 => self.cancel = true,
                    _ => self.signal = Some(u32::from(op)),
                }
                Ok(())
            }
            control::START => Err("container already started".into()),
            _ => Err("unknown control operation".into()),
        }
    }
}

impl GuestOutput for Sandbox {
    fn initialize(&mut self, _: &mut Vfs) -> io::Result<()> {
        self.transition(Operation::Start)
            .map_err(|e| io::Error::other(e.to_string()))?;
        if let Some(peer) = self.start.take() {
            let _ = control::reply(&peer, Ok(()));
        }
        Ok(())
    }
    fn host_memory_source(
        &self,
    ) -> Option<Arc<dyn Fn() -> trames_linux::HostMemoryInfo + Send + Sync>> {
        trames_linux::native_memory_source()
    }
    fn bind_host_wake(&mut self, wake: Arc<HostWake>) {
        if let Some(exec) = &mut self.exec {
            exec.bind_wake(wake.clone());
        }
        self.wake = Some(wake);
    }
    fn host_interest(&mut self, wait: &mut HostWait) -> io::Result<()> {
        if let Some(signals) = &self.signals {
            wait.watch(signals, false)?;
        }
        self.control.interest(wait)?;
        if let Some(exec) = &self.exec {
            exec.interest(wait)?;
        }
        Ok(())
    }
    fn waits_for_host(&self) -> bool {
        true
    }
    fn poll_host(&mut self, vfs: &Vfs) -> io::Result<HostState> {
        if let Some(signals) = &self.signals {
            signals.drain();
        }
        let before = self.control.generation();
        if let Some((peer, op)) = self.control.next()? {
            let result = self.handle(op).map_err(|e| e.to_string());
            let _ = control::reply(&peer, result);
            if let Some(wake) = &self.wake {
                wake.notify();
            }
        }
        if before != self.control.generation() {
            if let Some(wake) = &self.wake {
                wake.notify();
            }
        }
        if let Some(exec) = &mut self.exec {
            exec.poll()?;
            exec.control(vfs);
        }
        Ok(HostState::from_cancelled(self.cancel))
    }
    fn cancellation_requested(&self) -> bool {
        self.cancel
    }
    fn paused(&self) -> bool {
        self.record.state.status == Status::Paused
    }
    fn root_signal(&mut self) -> Option<u32> {
        self.signal
            .take()
            .or_else(|| self.signals.as_ref()?.take_signal().map(|s| s as u32))
    }
    fn host_spawn(&mut self) -> Option<HostSpawn> {
        self.exec.as_mut()?.spawn()
    }
    fn source_console(&mut self) -> Arc<dyn ConsoleIo> {
        self.console.clone()
    }
    fn terminal_event(&mut self) -> Option<trames_linux::TerminalEvent> {
        let size = window_size()?;
        if self.window == Some(size) {
            return None;
        }
        self.window = Some(size);
        Some(trames_linux::TerminalEvent::Resize {
            rows: size.0,
            columns: size.1,
        })
    }
    fn write(&mut self, fd: OutputFd, bytes: &[u8]) -> io::Result<usize> {
        match fd {
            OutputFd::Stdout => io::stdout().write(bytes),
            OutputFd::Stderr => io::stderr().write(bytes),
        }
    }
    fn stdin_ready(&mut self) -> io::Result<bool> {
        Ok(self.console.poll(ConsoleStream::Input, 1).0 != 0)
    }
    fn poll_stdin(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if !self.stdin_ready()? {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let input = self
            .console
            .read(bytes.len())
            .map_err(|e| io::Error::from_raw_os_error(e.0 as i32))?;
        bytes[..input.len()].copy_from_slice(&input);
        Ok(input.len())
    }
}
