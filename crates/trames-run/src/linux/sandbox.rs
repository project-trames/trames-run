// SPDX-License-Identifier: GPL-3.0-or-later
mod guest;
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
use trames_session::{MemoryLimits, ProcessPolicy, Runtime, RuntimeOptions};

use trames_vfs::{ConsoleIo, ConsoleStream, NativeConsole, Vfs};

enum Engine {
    Hosted(Box<Vfs>),
    Guest(guest::Prepared),
}
pub struct Sandbox {
    pub dir: Directory,
    pub record: Record,
    init: Init,
    engine: Option<Engine>,
    policy: ProcessPolicy,
    cpus: usize,
    control: Control,
    create: Option<UnixStream>,
    start: Option<UnixStream>,
    exec: Option<Server>,
    console: Arc<dyn ConsoleIo>,
    signals: Option<Signals>,
    window: Option<(u16, u16)>,
    signal: Option<u32>,
    broadcast: Option<u32>,
    wake: Option<Arc<HostWake>>,
    cancel: bool,
    // Drop the engine and its peer sockets before freeing their address.
    _lease: Option<super::network::Lease>,
}

fn options(init: &Init) -> Result<RuntimeOptions> {
    let total = init
        .spec
        .linux
        .resources
        .memory
        .limit
        .filter(|&n| n > 0)
        .map(|n| n as usize);
    Ok(RuntimeOptions {
        memory_limits: MemoryLimits::configured(None, total)?,
        ..Default::default()
    })
}

impl Sandbox {
    pub fn prepare(mut init: Init, dir: Directory, mut record: Record) -> Result<Self> {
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
        let policy = crate::kernel::process_policy(&init.spec)?;
        let available = std::thread::available_parallelism().map_or(1, |n| n.get());
        let cap = init
            .spec
            .linux
            .resources
            .cpu
            .quota
            .filter(|&q| q > 0)
            .map(|q| {
                (q as u64).div_ceil(init.spec.linux.resources.cpu.period.unwrap_or(100000)) as usize
            });
        let cpus = init
            .launch
            .cpus
            .unwrap_or_else(|| available.min(cap.unwrap_or(available)));
        super::hooks::create(&record.state, &init.spec.hooks)?;
        init.spec.hooks.prestart.clear();
        init.spec.hooks.create_runtime.clear();
        let mut net = super::network::Setup::reserve(&init)?;
        let engine = match init.launch.backend {
            Backend::Hosted => {
                let mounts = rootfs::prepare(&init, &mut net)?;
                if let Some(setup) = mounts.staging {
                    crate::kernel::hooks::run::<trames_kvm::Cpu>(
                        &setup,
                        &record.state,
                        &init.spec.hooks,
                        options(&init)?,
                        trames_linux::native_memory_source(),
                    )?;
                }
                Engine::Hosted(Box::new(mounts.root))
            }
            Backend::Guest => {
                Engine::Guest(guest::Prepared::open(&init, &record.state, cpus, &mut net)?)
            }
        };
        record.network = net.address;
        record.ports = net.ports;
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
            engine: Some(engine),
            cpus,
            policy,
            control,
            exec: None,
            console,
            create: None,
            start: None,
            signals: None,
            window: None,
            signal: None,
            broadcast: None,
            wake: None,
            cancel: false,
            _lease: net.lease,
        })
    }

    fn transition(&mut self, op: Operation) -> Result {
        let mut next = self.record.clone();
        next.state.status = next.state.status.transition(op)?;
        self.dir.save(&next)?;
        self.record = next;
        Ok(())
    }

    pub fn run(&mut self, pipe: UnixStream) -> Result<u8> {
        self.create = Some(pipe);
        let engine = self.engine.take().ok_or("already started")?;
        // Only createContainer needs a running VM at create. Other guests
        // defer all RAM setup and vCPU creation until the START request.
        if !matches!(engine, Engine::Guest(_)) || self.init.spec.hooks.create_container.is_empty() {
            if let Some(code) = self.ready()? {
                return Ok(code);
            }
        }
        self.execute(engine)
    }

    fn ready(&mut self) -> Result<Option<u8>> {
        self.transition(Operation::Ready)?;
        let pipe = self
            .create
            .take()
            .ok_or("duplicate create acknowledgment")?;
        control::reply(&pipe, Ok(()))?;
        drop(pipe);
        loop {
            let (peer, op) = self.control.blocking()?;
            let (op, _) = control::target(op);
            match op {
                control::START => {
                    self.start = Some(peer);
                    self.signals = Some(Signals::install()?);
                    return Ok(None);
                }
                0 => {
                    let _ = control::reply(&peer, Ok(()));
                }
                9 | control::KILL_ALL => {
                    let _ = control::reply(&peer, Ok(()));
                    return Ok(Some(137));
                }
                1..=control::MAX_SIGNAL => {
                    let _ = control::reply(&peer, Ok(()));
                    if !matches!(op, 17 | 18 | 19 | 20 | 21 | 22 | 23 | 28) {
                        return Ok(Some(128 + op));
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
        if let Some(peer) = self.start.take().or_else(|| self.create.take()) {
            let message = result
                .as_ref()
                .err()
                .map_or_else(|| "execution did not start".into(), |e| e.to_string());
            let _ = control::reply(&peer, Err(message));
        }
        Ok(())
    }

    fn started(&mut self) -> io::Result<()> {
        self.transition(Operation::Start)
            .map_err(|e| io::Error::other(e.to_string()))?;
        if let Some(peer) = self.start.take() {
            let _ = control::reply(&peer, Ok(()));
        }
        Ok(())
    }
    fn execute(&mut self, engine: Engine) -> Result<u8> {
        let mut vfs = match engine {
            Engine::Guest(prepared) => return guest::execute(self, prepared),
            Engine::Hosted(vfs) => *vfs,
        };
        let p = self
            .init
            .spec
            .process
            .as_ref()
            .ok_or("no process specified in config.json")?;

        let options = options(&self.init)?;
        crate::kernel::hooks::run::<trames_kvm::Cpu>(
            &vfs,
            &self.record.state,
            &self.init.spec.hooks,
            options,
            self.host_memory_source(),
        )?;
        let (file, argv) = crate::kernel::process(&mut vfs, p)?;
        let mut runtime =
            Runtime::<trames_kvm::Cpu>::load_file_with_options(file, &argv, &p.env, vfs, options)?;
        runtime.cpu_count = self.cpus;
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
                .with_admission(crate::kernel::configure)
                .with_inspection(crate::kernel::inspect::read),
        );
        let policy = std::mem::take(&mut self.policy);
        match runtime.run_with_policy(self, u64::MAX, policy) {
            Ok(exit) => Ok(exit.code),
            Err(trames_session::RuntimeError::Cancelled) if self.cancel => Ok(137),
            Err(e) => Err(e.into()),
        }
    }

    fn handle(&mut self, op: u8) -> Result {
        let (op, all) = control::target(op);
        match op {
            control::PAUSE => self.transition(Operation::Pause),
            control::RESUME => self.transition(Operation::Resume),
            0..=control::MAX_SIGNAL | control::KILL_ALL => {
                self.record.state.status.transition(Operation::Kill)?;
                match op {
                    0 => (),
                    control::KILL_ALL | 9 => self.cancel = true,
                    _ if all => self.broadcast = Some(u32::from(op)),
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
        self.started()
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
    fn all_signal(&mut self) -> Option<u32> {
        self.broadcast.take()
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
