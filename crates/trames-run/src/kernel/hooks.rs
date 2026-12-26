// SPDX-License-Identifier: GPL-3.0-or-later
//! Container-namespace hooks run a guest ELF with a private fd table and the
//! original mount tree. Hook stdin cannot consume the application's input.
use super::{format, Arc, Errno, Result, Vec, Vfs, AT_FDCWD};
use core::time::Duration;
#[cfg(target_arch = "aarch64")]
use trames_engine::Aarch64Cpu as Cpu;
#[cfg(target_arch = "x86_64")]
use trames_engine::X86_64Cpu as Cpu;
use trames_linux::{io, GuestOutput, HostState, HostWait, OutputFd};
use trames_oci::{Hook, Hooks, State, Status};
use trames_session::{Runtime, RuntimeOptions};
use trames_shared::time::Instant;
use trames_vfs::{CapturedBytes, ConsoleIo, ConsoleStream};

struct Input(CapturedBytes);
impl ConsoleIo for Input {
    fn read(&self, n: usize) -> core::result::Result<Vec<u8>, Errno> {
        Ok(self.0.read(n))
    }
    fn write(&self, _: ConsoleStream, data: &[u8]) -> core::result::Result<usize, Errno> {
        Ok(data.len())
    }
    fn poll(&self, stream: ConsoleStream, events: u16) -> (u16, [u64; 2]) {
        (
            events & if stream == ConsoleStream::Input { 1 } else { 4 },
            [0; 2],
        )
    }
}
type Memory = Option<Arc<dyn Fn() -> trames_linux::HostMemoryInfo + Send + Sync>>;
struct Io {
    memory: Memory,
    input: Arc<Input>,
    deadline: Option<Instant>,
}
impl GuestOutput for Io {
    #[cfg(target_os = "none")]
    fn bind_resident(
        &mut self,
        control: alloc::sync::Weak<dyn trames_linux::ResidentControl>,
        _: &Vfs,
        _: Arc<trames_kernel::signal::IoTask>,
        _: Arc<trames_kernel::signal::IoDirectory>,
    ) -> io::Result<()> {
        if let (Some(at), Some(epoch)) = (self.deadline, control.upgrade()) {
            let timer = Arc::new(Expiry {
                at,
                control,
                changed: Arc::default(),
            });
            epoch.register_protocol(timer)?;
        }
        Ok(())
    }
    fn source_console(&mut self) -> Arc<dyn ConsoleIo> {
        self.input.clone()
    }
    fn write(&mut self, _: OutputFd, data: &[u8]) -> io::Result<usize> {
        Ok(data.len())
    }
    fn read_stdin(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let input = self.input.0.read(out.len());
        out[..input.len()].copy_from_slice(&input);
        Ok(input.len())
    }
    fn host_memory_source(&self) -> Memory {
        self.memory.clone()
    }
    fn waits_for_host(&self) -> bool {
        self.deadline.is_some()
    }
    fn host_interest(&mut self, wait: &mut HostWait) -> io::Result<()> {
        if let Some(t) = self.deadline {
            wait.until(t);
        }
        Ok(())
    }
    fn cancellation_requested(&self) -> bool {
        self.deadline.is_some_and(|t| Instant::now() >= t)
    }
    fn poll_host(&mut self, _: &Vfs) -> io::Result<HostState> {
        Ok(HostState::from_cancelled(self.cancellation_requested()))
    }
}

// A resident wait can run the original worker in the same physical slot
// until its whole epoch ends. Register the one-shot with that executor so
// the expiry can cancel a sleeping or computing hook inside the nested turn.
#[cfg(target_os = "none")]
struct Expiry {
    at: Instant,
    control: alloc::sync::Weak<dyn trames_linux::ResidentControl>,
    changed: Arc<trames_shared::Readiness>,
}

#[cfg(target_os = "none")]
impl trames_shared::Protocol for Expiry {
    fn identity(&self) -> usize {
        self as *const Self as usize
    }
    fn alive(&self) -> bool {
        self.control.strong_count() != 0
    }
    fn changed(&self) -> Arc<trames_shared::Readiness> {
        self.changed.clone()
    }
    fn progress(
        &self,
        _: &Arc<trames_shared::IoSignal>,
    ) -> io::Result<trames_shared::ProtocolTurn> {
        let deadline = if Instant::now() >= self.at {
            if let Some(control) = self.control.upgrade() {
                control.stop();
            }
            None
        } else {
            Some(self.at)
        };
        Ok(trames_shared::ProtocolTurn::Observed((
            Vec::new(),
            deadline,
        )))
    }
}

fn location(n: usize) -> super::String {
    format!("/.trames-hooks/{n}")
}

pub(super) fn prepare(vfs: &mut Vfs, grants: &mut impl super::Grants, hooks: &[Hook]) -> Result {
    // No host library or directory grants. A dynamically linked tool must
    // find its loader and runtime in the explicitly supplied Linux image.
    for dir in ["bin", "sbin", "lib", "lib64", "usr"] {
        vfs.symlink_at(
            format!("/rootfs/{dir}").as_bytes(),
            AT_FDCWD,
            format!("/{dir}").as_bytes(),
        )?;
    }
    vfs.mkdir_at(AT_FDCWD, b"/.trames-hooks", 0o700)?;
    for (n, hook) in hooks.iter().enumerate() {
        if grants.is_directory()? {
            return Err(format!("createContainer[{n}] {} is not a regular file", hook.path).into());
        }
        let path = location(n);
        vfs.import_file(path.as_bytes(), Vec::new())?;
        grants.mount(vfs, path.as_bytes(), true)?;
    }
    Ok(())
}

pub fn run<C: Cpu>(
    vfs: &Vfs,
    state: &State,
    hooks: &Hooks,
    options: RuntimeOptions,
    memory: Memory,
    cpus: usize,
) -> Result {
    let (event, hooks) = match state.status {
        Status::Creating => ("createContainer", &hooks.create_container),
        Status::Created => ("startContainer", &hooks.start_container),
        _ => return Err("invalid hook state".into()),
    };
    if hooks.is_empty() {
        return Ok(());
    }
    let mut input = serde_json::to_vec(state)?;
    input.push(b'\n');
    for (n, hook) in hooks.iter().enumerate() {
        let invoke = || -> Result {
            let deadline = hook
                .timeout
                .map(|s| {
                    Instant::now()
                        .checked_add(Duration::from_secs(s))
                        .ok_or("hook timeout exceeds clock range")
                })
                .transpose()?;
            let mut io = Io {
                memory: memory.clone(),
                input: Arc::new(Input(input.clone().into())),
                deadline,
            };
            // Each hook runs a separate Session that retires its PID 1.
            // Re-admit the next leader in the original cgroup on success.
            let placement = vfs.init_cgroup()?;
            let mut files = vfs.with_fresh_stdio();
            files.chdir(b"/")?;
            files.set_umask(0o022);
            let path = if state.status == Status::Creating {
                location(n)
            } else {
                hook.path.clone()
            };
            let file = files.executable_file_at(AT_FDCWD, path.as_bytes(), 0)?;
            let argv = if hook.args.is_empty() {
                core::slice::from_ref(&hook.path)
            } else {
                &hook.args
            };
            let argv = super::script_argv(&file, argv, &path)?;
            let env = hook.env.as_deref().unwrap_or_default();
            let mut runtime =
                Runtime::<C>::load_file_with_options(file, &argv, env, files, options)?;
            runtime.cpu_count = cpus;
            let result = runtime.run(&mut io, u64::MAX);
            drop(runtime);
            if io.cancellation_requested() {
                return Err("timeout".into());
            }
            let code = result?.code;
            if code != 0 {
                return Err(format!("exit {code}").into());
            }
            placement.admit()?;
            Ok(())
        };
        invoke().map_err(|e| format!("{event}[{n}] {}: {e}", hook.path))?;
    }
    Ok(())
}
