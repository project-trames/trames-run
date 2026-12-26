// SPDX-License-Identifier: GPL-3.0-or-later
use crate::Result;
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::PathBuf};
use trames_oci::{validate_id, Spec, OCI_VERSION};

pub const HELP: &str = "\
Usage: trames-run [--root DIR] [--log FILE] [--log-format text|json] [--backend NAME] COMMAND
  A global --backend sets the default for create and run. Existing containers keep their backend.

  doctor [-f json]                    Check Linux prerequisites and KVM access
  features                            Print OCI runtime features as JSON
  spec [--rootless] [-b BUNDLE]       Write a new config.json for rootfs/
  create [-b BUNDLE] [OPTIONS] ID      Prepare a container without running argv
  start ID                             Start the configured guest process
  run [-b BUNDLE] [-d] [OPTIONS] ID    Create, start and wait (or detach)
  state ID | list [-f json]            Show OCI state
  ps [-f json] ID                      List guest processes or their PIDs
  stats [-f json] ID                   Sample guest usage and task counts
  network [-f json] ID                 Show the current virtual network attachment
  ports [-f json] ID                   List host addresses granted to a container
  exec [-d] [-t] [--cwd DIR] [-u UID:GID] [-e K=V] ID COMMAND [ARG ...]
  exec [--detach] --process FILE [--pid-file PATH] ID
  kill [-a|--all] ID [SIGNAL]          Signal guest PID 1 or all processes
  pause ID | resume ID                 Suspend or resume guest execution
  wait ID                              Wait for exit and print the exit code
  delete [-f] ID                       Delete stopped state, optionally force
  --version | --help

Launch options:
  --backend hosted|guest               Kernel placement (default hosted)
  --network none|direct|virtual|host   Network policy (default none)
  --segment NAME [--alias NAME]        Join a private segment with --network virtual
  -p, --publish [IP:]HOST:PORT[/PROTO] Virtual TCP or UDP (default 127.0.0.1, tcp)
  --cpus N                             Limit virtual CPU slots
  --pid-file PATH                      Atomically publish sandbox PID
  --console-socket PATH                Send a PTY master to a Unix socket
";

#[derive(Debug, Default)]
pub struct Log {
    pub path: Option<PathBuf>,
    pub json: bool,
}
impl Log {
    pub fn error(&self, msg: &str) -> Result {
        if let Some(path) = &self.path {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            if self.json {
                writeln!(file, "{}", serde_json::json!({"level":"error","msg":msg}))?;
            } else {
                writeln!(file, "trames-run: {msg}")?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    #[default]
    Hosted,
    Guest,
}
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    #[default]
    None,
    Direct,
    Virtual,
    Host,
    Sandbox,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Publish {
    pub host: std::net::SocketAddr,
    pub port: u16,
    pub protocol: Protocol,
}
impl Publish {
    fn parse(input: &str) -> Result<Self> {
        let (pair, protocol) = input.split_once('/').unwrap_or((input, "tcp"));
        let protocol = match protocol {
            "tcp" => Protocol::Tcp,
            "udp" => Protocol::Udp,
            _ => return Err("expected /tcp or /udp".into()),
        };
        let (host, port) = pair
            .rsplit_once(':')
            .ok_or("expected [IP:]HOST_PORT:CONTAINER_PORT")?;
        let host = if host.contains(':') {
            host.parse()?
        } else {
            (std::net::Ipv4Addr::LOCALHOST, host.parse::<u16>()?).into()
        };
        let port = port.parse()?;
        if port == 0 {
            return Err("the container port must be nonzero".into());
        }
        Ok(Self {
            host,
            port,
            protocol,
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Launch {
    pub backend: Backend,
    pub network: Network,
    pub segment: Option<String>,
    pub alias: Option<String>,
    pub publish: Vec<Publish>,
    pub cpus: Option<usize>,
    pub console_socket: Option<PathBuf>,
}
#[derive(Debug, Default)]
pub struct Cli {
    pub root: Option<PathBuf>,
    pub command: String,
    pub bundle: PathBuf,
    pub rootless_spec: bool,
    pub launch: Launch,
    pub id: String,
    pub pid_file: Option<PathBuf>,
    pub detach: bool,
    pub force: bool,
    pub json: bool,
    pub tty: bool,
    pub cwd: Option<String>,
    pub env: Vec<String>,
    pub user: Option<String>,
    pub process: Option<PathBuf>,
    pub args: Vec<String>,
    pub all: bool,
}

impl Cli {
    pub fn parse(args: Vec<String>, log: &mut Log) -> Result<Self> {
        let mut out = Self {
            bundle: PathBuf::from("."),
            ..Self::default()
        };
        let mut inputs = args.into_iter().peekable();
        let mut literal = false;
        let mut launch_opt = false;
        let mut bundle_opt = false;
        let mut exec_opt = false;
        while let Some(arg) = inputs.next() {
            if !literal && arg == "--" {
                literal = true;
                continue;
            }
            if !literal && arg.starts_with('-') && arg != "-" {
                let (key, inline) = arg
                    .split_once('=')
                    .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
                let mut val = || -> Result<String> {
                    inline
                        .map(str::to_owned)
                        .or_else(|| inputs.next())
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| format!("expected value for {key}").into())
                };
                let flag = || -> Result<bool> {
                    match inline {
                        None | Some("true") => Ok(true),
                        Some("false") => Ok(false),
                        _ => Err(format!("invalid boolean for {key}").into()),
                    }
                };
                match key {
                    "-h" | "--help" => {
                        out.command = "help".into();
                        return Ok(out);
                    }
                    "-v" | "--version" => {
                        out.command = "version".into();
                        return Ok(out);
                    }
                    "--root" => out.root = Some(val()?.into()),
                    "--log" => log.path = Some(val()?.into()),
                    "--log-format" => {
                        log.json = match val()?.as_str() {
                            "json" => true,
                            "text" => false,
                            _ => return Err("invalid log format".into()),
                        }
                    }
                    "--debug" => {
                        flag()?;
                    }
                    "-b" | "--bundle" => {
                        bundle_opt = true;
                        out.bundle = val()?.into()
                    }
                    "--backend" => {
                        // An engine can prepend a backend on every invocation.
                        // Existing sandboxes are selected by root and ID.
                        launch_opt |= !out.command.is_empty();
                        out.launch.backend = match val()?.as_str() {
                            "hosted" => Backend::Hosted,
                            "guest" => Backend::Guest,
                            _ => return Err("expected --backend hosted|guest".into()),
                        }
                    }
                    "--network" => {
                        launch_opt = true;
                        out.launch.network = match val()?.as_str() {
                            "none" => Network::None,
                            "direct" => Network::Direct,
                            "virtual" => Network::Virtual,
                            "host" => Network::Host,
                            "sandbox" => Network::Sandbox,
                            _ => return Err("unknown network mode".into()),
                        }
                    }
                    "--segment" => {
                        launch_opt = true;
                        let name = val()?;
                        validate_id(&name)?;
                        if out.launch.segment.replace(name).is_some() {
                            return Err("duplicate segment".into());
                        }
                    }
                    "--alias" => {
                        launch_opt = true;
                        let name = val()?.to_ascii_lowercase();
                        if name.is_empty()
                            || name.len() > 40
                            || !name
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                            || matches!(name.as_str(), "host" | "localhost" | "gateway")
                            || name
                                .strip_prefix("env")
                                .is_some_and(|n| n.parse::<u8>().is_ok())
                        {
                            return Err("invalid or reserved segment DNS name".into());
                        }
                        if out.launch.alias.replace(name).is_some() {
                            return Err("duplicate alias".into());
                        }
                    }
                    "-p" | "--publish" if out.command != "exec" => {
                        launch_opt = true;
                        out.launch.publish.push(Publish::parse(&val()?)?);
                    }
                    "--cpus" => {
                        launch_opt = true;
                        let n = val()?.parse()?;
                        if n == 0 {
                            return Err("expected --cpus > 0".into());
                        }
                        out.launch.cpus = Some(n)
                    }
                    "--pid-file" => out.pid_file = Some(val()?.into()),
                    "--console-socket" => out.launch.console_socket = Some(val()?.into()),
                    "-d" | "--detach" if matches!(out.command.as_str(), "run" | "exec") => {
                        out.detach = flag()?
                    }
                    "-f" | "--force" if out.command == "delete" => out.force = flag()?,
                    "-f" | "--format"
                        if matches!(
                            out.command.as_str(),
                            "list" | "ports" | "network" | "ps" | "stats" | "doctor"
                        ) =>
                    {
                        out.json = match val()?.as_str() {
                            "json" => true,
                            "table" => false,
                            _ => return Err("expected table or json".into()),
                        }
                    }
                    "--all" | "-a" if out.command == "kill" => out.all = flag()?,
                    "-t" | "--tty" if out.command == "exec" => out.tty = flag()?,
                    "-e" | "--env" if out.command == "exec" => out.env.push(val()?),
                    "-u" | "--user" if out.command == "exec" => out.user = Some(val()?),
                    "--cwd" if out.command == "exec" => out.cwd = Some(val()?),
                    "-p" | "--process" if out.command == "exec" => {
                        exec_opt = true;
                        out.process = Some(val()?.into())
                    }
                    "--rootless" if out.command == "spec" => out.rootless_spec = flag()?,
                    "--rootless" if out.command.is_empty() => {
                        if !matches!(val()?.as_str(), "true" | "auto") {
                            return Err("expected --rootless auto|true".into());
                        }
                    }
                    _ => return Err(format!("unknown or misplaced option {key}").into()),
                }
            } else if out.command.is_empty() {
                out.command = arg;
            } else if out.id.is_empty() {
                out.id = arg;
                if out.command == "exec" {
                    if inputs.peek().is_some_and(|s| s == "--") {
                        inputs.next();
                    }
                    out.args.extend(inputs);
                    break;
                }
            } else {
                out.args.push(arg);
            }
        }
        let cmd = out.command.as_str();
        if matches!(cmd, "help" | "version") {
            return Ok(out);
        }
        if !matches!(
            cmd,
            "spec"
                | "features"
                | "doctor"
                | "run"
                | "create"
                | "start"
                | "state"
                | "list"
                | "ports"
                | "network"
                | "ps"
                | "stats"
                | "kill"
                | "delete"
                | "pause"
                | "resume"
                | "wait"
                | "exec"
        ) {
            return Err(format!("unknown or missing command {cmd:?}. See --help").into());
        }
        if matches!(cmd, "spec" | "list" | "features" | "doctor") {
            if !out.id.is_empty() {
                return Err(format!("{cmd} takes no ID").into());
            }
        } else {
            validate_id(&out.id)?;
        }
        if !matches!(cmd, "create" | "run") && (launch_opt || bundle_opt && cmd != "spec") {
            return Err(format!("launch options not valid for {cmd}").into());
        }
        if out.launch.segment.is_some() && out.launch.network != Network::Virtual {
            return Err("--segment requires --network virtual".into());
        }
        if out.launch.alias.is_some() && out.launch.segment.is_none() {
            return Err("--alias requires --segment".into());
        }
        if !out.launch.publish.is_empty() && out.launch.network != Network::Virtual {
            return Err("--publish requires --network virtual".into());
        }
        if !matches!(cmd, "create" | "run" | "exec")
            && (out.pid_file.is_some() || out.launch.console_socket.is_some())
        {
            return Err(format!("unexpected process options for {cmd}").into());
        }
        if cmd == "exec"
            && (out.args.is_empty() != exec_opt
                || exec_opt && (out.user.is_some() || out.cwd.is_some() || !out.env.is_empty()))
        {
            return Err("exec requires a command or a standalone --process FILE".into());
        }
        if cmd != "exec" && out.args.len() > usize::from(cmd == "kill") {
            return Err(format!("extra arguments to {cmd}").into());
        }
        Ok(out)
    }

    pub fn write_spec(&self) -> Result {
        let body = serde_json::json!({
            "ociVersion":OCI_VERSION,
            "root":{"path":"rootfs","readonly":false},
            "process":{"terminal":false,"user":{"uid":0,"gid":0},
                       "args":["/bin/sh"],"env":["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin","HOME=/root"],
                       "cwd":"/","noNewPrivileges":true,"capabilities":{}},
            "hostname":"trames",
            "mounts":[
                {"destination":"/proc","source":"proc","type":"proc","options":["nosuid","noexec","nodev"]},
                {"destination":"/dev","source":"tmpfs","type":"tmpfs","options":["nosuid","mode=755"]},
                {"destination":"/dev/pts","source":"devpts","type":"devpts","options":["nosuid","noexec","newinstance","ptmxmode=0666","mode=0620"]},
                {"destination":"/dev/shm","source":"shm","type":"tmpfs","options":["nosuid","noexec","nodev","mode=1777"]},
                {"destination":"/sys","source":"sysfs","type":"sysfs","options":["nosuid","noexec","nodev","ro"]}
            ],
            "linux":{"namespaces":(["pid","network","ipc","uts","mount","cgroup"]).map(|s|serde_json::json!({"type":s}))}
        });
        #[cfg(target_os = "linux")]
        let body = if self.rootless_spec {
            let mut doc = body;
            // SAFETY: identity queries take no pointers and do not change credentials.
            let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
            let linux = &mut doc["linux"];
            linux["namespaces"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({"type":"user"}));
            linux["uidMappings"] = serde_json::json!([{"containerID":0,"hostID":uid,"size":1}]);
            linux["gidMappings"] = serde_json::json!([{"containerID":0,"hostID":gid,"size":1}]);
            doc
        } else {
            body
        };
        #[cfg(not(target_os = "linux"))]
        if self.rootless_spec {
            return Err("spec --rootless requires the Linux caller's UID and GID".into());
        }
        let bytes = serde_json::to_vec_pretty(&body)?;
        Spec::parse(&bytes)?;
        let mut f = fs::File::create_new(self.bundle.join("config.json"))?;
        f.write_all(&bytes)?;
        f.write_all(b"\n")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn published_ports_are_explicit_and_default_to_ipv4_loopback() {
        let p = Publish::parse("0:8000").unwrap();
        assert_eq!(p.host, "127.0.0.1:0".parse().unwrap());
        assert_eq!(p.port, 8000);
        assert_eq!(p.protocol, Protocol::Tcp);
        let p = Publish::parse("[::1]:5050:53/udp").unwrap();
        assert_eq!(p.host, "[::1]:5050".parse().unwrap());
        assert_eq!(p.protocol, Protocol::Udp);
        for spec in [
            "80",
            "foo:81:80",
            "0:0",
            "90000:3",
            "0:1/sctp",
            "::1:8080:80",
            "3:4/tcp/udp",
        ] {
            assert!(Publish::parse(spec).is_err(), "{spec}");
        }
    }

    use super::*;
    fn parse(args: &[&str]) -> Result<Cli> {
        Cli::parse(
            args.iter().map(|s| s.to_string()).collect(),
            &mut Log::default(),
        )
    }
    #[test]
    fn segments_are_explicit_and_names_cannot_shadow_router_records() {
        let common = ["run", "--network", "virtual", "--segment", "one", "--alias"];
        let launch = parse(&[&common[..], &["Db", "id"]].concat())
            .unwrap()
            .launch;
        assert_eq!(launch.segment.as_deref(), Some("one"));
        assert_eq!(launch.alias.as_deref(), Some("db"));
        for name in [
            "",
            "host",
            "gateway",
            "EnV2",
            "localhost",
            "x.x",
            "../a",
            "@db",
            &"a".repeat(41),
        ] {
            assert!(parse(&[&common[..], &[name, "id"]].concat()).is_err());
        }
        assert!(parse(&["create", "--segment", "one", "id"]).is_err());
        assert!(parse(&["run", "--network", "virtual", "--alias", "a", "id"]).is_err());
        assert!(parse(&["run", "--network", "virtual", "--segment", "..", "id"]).is_err());
        assert!(parse(&["network", "-f", "json", "id"]).unwrap().json);
    }
    #[test]
    fn global_backend_selects_new_sandboxes_without_parsing_exec_payloads() {
        for args in [
            &["features"][..],
            &["spec"],
            &["create", "job"],
            &["run", "job"],
            &["state", "job"],
            &["start", "job"],
            &["delete", "-f", "job"],
        ] {
            let args = [&["--backend=guest"][..], args].concat();
            assert_eq!(parse(&args).unwrap().launch.backend, Backend::Guest);
        }
        let cli = parse(&[
            "--backend=guest",
            "exec",
            "job",
            "/bin/echo",
            "create",
            "--backend",
            "hosted",
        ])
        .unwrap();
        assert_eq!(cli.args, ["/bin/echo", "create", "--backend", "hosted"]);
        let cli = parse(&["--backend=guest", "run", "--backend", "hosted", "job"]).unwrap();
        assert_eq!(cli.launch.backend, Backend::Hosted);
        assert!(parse(&["--backend=unknown", "state", "job"]).is_err());
        assert!(parse(&["state", "--backend=guest", "job"]).is_err());
        assert!(parse(&["--cpus=2", "--backend=guest", "state", "job"]).is_err());
    }
    #[test]
    fn doctor_takes_no_container_or_launch_options() {
        assert!(parse(&["doctor", "-f", "json"]).unwrap().json);
        assert!(parse(&["doctor", "id"]).is_err());
        assert!(parse(&["doctor", "--cpus", "1"]).is_err());
    }
    #[test]
    fn literal_exec_args() {
        let c = parse(&[
            "--root=/run/test",
            "exec",
            "-e",
            "X=a=b",
            "job",
            "/bin/sh",
            "-c",
            "echo $X",
            "",
            "--debug",
        ])
        .unwrap();
        assert_eq!(c.env, ["X=a=b"]);
        assert_eq!(c.args, ["/bin/sh", "-c", "echo $X", "", "--debug"]);
    }
    #[test]
    fn default_and_rejected_flags() {
        let c = parse(&["run", "--bundle", "b", "job"]).unwrap();
        assert_eq!(c.launch.backend, Backend::Hosted);
        assert_eq!(c.launch.network, Network::None);
        for a in [
            &["start", "--cpus=4", "job"],
            &["run", "--pid-file", ""],
            &["run", "--bad", "job"],
            &["exec", "-t", "job"],
        ] {
            assert!(parse(a).is_err(), "{a:?}");
        }
    }
}
