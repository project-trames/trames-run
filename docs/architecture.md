# `trames-run` 完整架构设计稿（对标 gVisor `runsc` 的 OCI Runtime）

> **定位**：`trames-run` 是独立仓库（`project-trames/trames-run`）、基于 **`trames-runtime`（纯 Rust 用户态 Linux 内核）+ `trames-kvm`（KVM `amd64` + `aarch64`）** 构建的标准 **OCI Runtime Spec v1.2** 容器运行时，**直接平替 gVisor `runsc` / `runc`**。  
> **不造外壳**：不重写镜像拉取、Layer 合并、Dockerfile 构建、Docker CLI 或 Compose——直接原生接入 **Docker (`--runtime=trames-run`)、Podman (`--runtime trames-run`)、containerd 与 Kubernetes (`RuntimeClass`)**。

---

## 1. 产品定位与核心差异化（为什么做 `trames-run`？）

| 维度 | `runc`（原生容器） | gVisor `runsc` | Kata Containers | **`trames-run`** |
|---|---|---|---|---|
| 隔离模型 | 共享宿主内核（攻击面大） | Go 用户态内核（Sentry + Gofer） | 完整 Guest Linux 内核 VM | **纯 Rust 用户态内核 + KVM 硬件隔离（零 Guest 内核）** |
| 语言与运行开销 | Go CLI，无常驻层 | Go（带 GC STW 与较高内存底噪） | QEMU/Cloud-Hypervisor + vmlinux | **纯 Rust 无 GC**，可控 `unsafe`，按 4 KiB 按需借还宿主内存 |
| 启动速度 | ~30–80 ms | ~100–250 ms | ~300–800 ms | **~30–100 ms**（无 Guest 内核启动、无 initrd） |
| 硬件加速与多核 | 原生 | KVM / systrap | KVM | **KVM `amd64` + `aarch64`**（吃满 v6 共享并发硬件页表） |
| **GPU 透传（AI/计算）** | 原生 | 极受限（仅特定 Linux nvproxy） | VFIO 整卡独占（贵且难共享） | **原生共享 Vulkan / CUDA / 视频编解码透传**（多容器共享独显！） |
| 文件系统路径 | 原生 | 9P / LISAFS 跨进程 Gofer RPC | VirtioFS | **默认 `openat2(RESOLVE_IN_ROOT)` 零 RPC 直通** + 可选独立 Gofer 进程 |

**核心应用场景**：
1. **AI Agent / 代码执行强沙盒**（多租户不信任代码安全运行，无需嵌套虚拟化或重型微虚拟机）；
2. **多租户 GPU 推理/图形容器**（同时兼得 `runsc` 级内核隔离与共享 Vulkan/CUDA 独显能力）；
3. **高密度微服务与 CI 沙盒**（Docker / Podman / K8s `RuntimeClass` 一行切换）。

---

## 2. 总体架构与进程拓扑

```text
Docker / Podman / containerd (or containerd-shim-trames-v1)
        │  invokes OCI CLI: create / start / state / exec / kill / delete
        ▼
┌──────────────────────────────────────────────────────────────────────┐
│  trames-run (short-lived OCI CLI, parses flags + bundle/config.json) │
└───────────────────────────────┬──────────────────────────────────────┘
                                │ Unix domain socket (<root>/<id>/control.sock)
                                │ + SCM_RIGHTS (stdin/stdout/stderr, PTY, netns fd)
                                ▼
┌──────────────────────────────────────────────────────────────────────┐
│  trames-run boot (1 Sandbox Process per Container or K8s Pod)        │
│  ┌────────────────────────────────────────────────────────────────┐  │
│  │ Host Sandbox Jail: no_new_privs · cap=0 · pivot_root(empty)    │  │
│  │                    strict host seccomp-bpf · optional userns   │  │
│  └────────────────────────────────────────────────────────────────┘  │
│  ┌──────────────────────┐  ┌──────────────────┐  ┌────────────────┐  │
│  │ trames-runtime       │  │ trames-vfs       │  │ trames-net     │  │
│  │ Session / Tasks /    │  │ hostfs dirfds    │  │ smoltcp L2     │  │
│  │ Signals / Futex /    │  │ (openat2         │  │ (AF_PACKET on  │  │
│  │ Seccomp / Cgroupv2   │  │ RESOLVE_IN_ROOT) │  │ CNI netns) OR  │  │
│  └──────────┬───────────┘  └──────────────────┘  │ native netns   │  │
│             │                                    └────────────────┘  │
│  ┌──────────▼─────────────────────────────────────────────────────┐  │
│  │ trames-kvm (amd64 / aarch64 KVM vCPUs + v6 Shared Page Tables) │  │
│  └────────────────────────────────────────────────────────────────┘  │
└──────────────────────────────────────────────────────────────────────┘
```

### 2.1 状态目录布局（严格对齐 OCI Runtime Spec）
默认根目录 `--root /run/trames-run`（支持 rootless `$XDG_RUNTIME_DIR/trames-run`），每个容器 `<id>` 占用独立目录 `<root>/<id>/`：

| 文件 | 作用与并发协议 |
|---|---|
| `lock` | `flock(LOCK_EX)` 互斥锁，保护同一 `<id>` 的 `create`/`start`/`kill`/`delete` 状态机原子转换 |
| `state.json` | 原子写（tmp + `rename`）的 OCI `State` JSON：`ociVersion`、`id`、`status`（`creating`/`created`/`running`/`stopped`）、`pid`（sandbox 宿主 PID）、`bundle`、`annotations` |
| `control.sock` | 宿主侧 Unix `SEQPACKET`/`STREAM` 控制套接字，接收 `Start` / `Exec` / `Kill` / `State` / `Pause` / `Resume` / `Wait` / `Delete` 与 `SCM_RIGHTS` fd 传递 |
| `sandbox.pid` | 若使用 `--pid-file`，按 OCI 规范在 `create` 返回前将 sandbox 宿主 PID 写入调用方指定路径 |
| `log.jsonl` | 可选（`--log` / `--log-format json`），满足 Docker/containerd 结构化错误采集 |

### 2.2 OCI 完整生命周期状态机

1. **`trames-run create --bundle <dir> [--pid-file <f>] [--console-socket <s>] <id>`**
   - 校验 `<id>` 合法性与唯一性，获取 `<root>/<id>/lock`，写入 `status = "creating"`。
   - 读取 `<bundle>/config.json` 并完整校验（ABI 架构匹配、必需字段、mounts、namespaces、resources）。
   - 执行 OCI `createRuntime` 宿主 hooks（如有）。
   - 若调用方传入 `--console-socket` 且 `process.terminal == true`：创建宿主 PTY 对（或 guest PTY 桥接对），通过 `SCM_RIGHTS` 将 PTY master fd 发送到 `--console-socket`。
   - 启动分离的子进程 `trames-run boot`（传入初始化同步 pipe、rootfs/mount dirfds、netns fd、stdio/PTY fds、`control.sock` 监听 fd）：
     - `boot` 进程内初始化 KVM、挂载 rootfs 与 mounts、挂载网络、安装 seccomp/caps/rlimits、**加载 PID 1 ELF 镜像但暂停在“起跑线栅栏（pre-start barrier）”之前**（此时绝不执行用户代码！）。
     - 完成沙盒加固（`pivot_root` + 降权 + 宿主 `seccomp-bpf`）。
     - 通过同步 pipe 返回“ready”信号；CLI 写入 `status = "created"` 与 `--pid-file`，立即退出返回 `0`。
2. **`trames-run start <id>`**
   - 校验 `status == "created"`；执行 `startContainer` hooks（如有）；
   - 通过 `control.sock` 发送 `Start` 命令解除起跑线栅栏，PID 1 开始在 KVM 上运行；
   - 更新 `status = "running"`；执行 `poststart` hooks；退出返回 `0`。
3. **`trames-run state <id>`**
   - 查询 `control.sock`（若存活）确认实时状态，输出标准 OCI `State` JSON 到 stdout。
4. **`trames-run exec [flags] <id> [cmd...]`**
   - 支持 `--process <process.json>`、`--cwd`、`--env`、`--user`、`--tty/-t`、`--detach/-d`、`--pid-file`、`--console-socket`、`--cap`、`--no-new-privs`。
   - 复用并扩展 `trames-host::exec::Server`（已有 `HostSpawn` 通道！），通过 `control.sock` 传入 stdio/PTY fds 与 OCI `Process` 结构体，在正在运行的 `trames-runtime` Session 内直接 spawn 新 guest 进程并等待其退出码（非 `--detach` 模式返回 guest 进程真实退出码）。
5. **`trames-run kill <id> [SIGNAL] [--all]`**
   - 解析信号名或编号（`SIGTERM` / `TERM` / `15` / `SIGKILL` / `9` 等）；
   - 通过 `control.sock` 转发给 guest PID 1（`--all` 则发给容器内全部 guest 进程组），**不直接 `kill -9` 宿主 `boot` 进程**（除非 `boot` 失联且信号为 `SIGKILL`），保证 guest 正常收尾与退出码回传。
6. **`trames-run delete [--force] <id>`**
   - 非 `--force` 时要求状态为 `stopped`（或 `created`）；`--force` 先发 `SIGKILL` 并等待退出；
   - 等待 `boot` 进程彻底退出回收 KVM 资源；执行 `poststop` hooks；清理 `<root>/<id>/`。
7. **`trames-run run` / `list` / `ps` / `pause` / `resume` / `events` / `update` / `spec`**
   - `run` = `create` + `start` + 阻塞等待退出 + `delete`；
   - `pause` / `resume` 直接调用 `trames-session` 已有的 `Epoch::pause_host(true/false)`（**零额外开发，现成接口！**）；
   - `ps` 读取 guest `/proc` 输出进程列表；
   - `events --stats` 输出 `trames-memory` + `trames-vfs` cgroupv2 实时内存/CPU/PID 统计；
   - `update` 动态更新 `memory.limit` / `cpu.quota`。

### 2.3 Kubernetes 多容器 Pod 共享沙盒（Phase 3）
与 `runsc` 保持完全一致的 CRI Annotation 协议：
- 识别 `io.kubernetes.cri.container-type`（`"sandbox"` vs `"container"`）与 `io.kubernetes.cri.sandbox-id`：
  - `sandbox` 容器（即 `pause` 容器）创建唯一的 `trames-run boot` 沙盒进程，建立共享的 **网络栈、IPC 命名空间、UTS 命名空间、`/dev/shm`**；
  - 同 `sandbox-id` 下的业务 `container` 在 `create` 时**不再起新的 KVM 进程**，而是通过 `sandbox` 的 `control.sock` 在同一 `trames-runtime` Session 中创建一个子容器（独立 rootfs/mount namespace + 独立 PID 子树 + 独立 cgroup 子节点 + 共享 Pod 网络和 IPC）！
  - 结果：1 个 5 容器 K8s Pod 只占 **1 个 KVM VM 实例**，容器间 `localhost` 通信直接走内存环回，内存与冷启动开销极低。

---

## 3. OCI `config.json` → `trames-runtime` 逐项映射表

| OCI `config.json` 字段 | `trames-runtime` 对应机制 | 实现现状与需补齐项 |
|---|---|---|
| `root.path`, `root.readonly` | `trames-vfs` `hostfs` 根目录挂载 | 已有 `--rootfs`；需补齐 `openat2(RESOLVE_IN_ROOT)` 安全目录锚定与只读强制标志 |
| `mounts[]` (`bind`/`rbind`/`tmpfs`/`proc`/`sysfs`/`devpts`/`shm`/`cgroup`) | `trames-vfs` 挂载点树 | 已有 `hostfs`、`tmpfs`、`proc`、`sysfs`、`devpts`；需支持任意 guest 路径上的**文件级 bind mount**（如 Docker 注入的 `/etc/hosts`、`/etc/resolv.conf`、`/etc/hostname`、单个 socket 文件！）与挂载标志（`ro`/`noexec`/`nosuid`/`nodev`/`size=`） |
| `process.args`, `env`, `cwd` | `trames-session` 初始任务与 `HostSpawn` | 已有；需确保支持空 `env`、相对路径 `PATH` 查找与精确 `argv[0]` 保留 |
| `process.user` (`uid`/`gid`/`additionalGids`/`umask`) | `trames-kernel` credentials + `trames-vfs` umask | 已有；接通配置入口即可 |
| `process.terminal`, `consoleSize` | `trames-vfs` PTY + `trames-host::console` | 已有；需补齐 OCI `--console-socket` 的 `SCM_RIGHTS` fd 传递协议与 `SIGWINCH` 同步 |
| `process.rlimits[]` | `trames-kernel::limits` | 已有完整 RLIMIT 表；从 JSON 映射即可 |
| `process.capabilities` (5 组) | `trames-vfs::capabilities` | 已有 5 组 capability 掩码；从字符串名（`CAP_NET_BIND_SERVICE` 等）映射即可 |
| `process.noNewPrivileges` | `trames-session` / `trames-kernel` | 已有 `PR_SET_NO_NEW_PRIVS` 状态；初始化时置位 |
| `hostname`, `domainname` | `trames-linux-abi` UTS | 已有；初始化时设置 |
| `linux.resources.memory.limit` | `trames-memory` logical/resident limit | 已有；按字节写入 `RuntimeOptions` |
| `linux.resources.cpu` (`quota`/`period`/`shares`/`cpus`) | `trames-vfs` cgroupv2 `CpuShare` + `cpus` 数量 | 已有 `CpuShare` 限额；将 `quota/period` 换算并绑定到根 cgroup，未指定 `cpus` 时按配额或宿主核数上限选取 |
| `linux.resources.pids.limit` | `trames-vfs` cgroupv2 pids | 检查是否已有 `pids.max`，若无则补充任务计数限制 |
| `linux.seccomp`（OCI JSON 规则） | `trames-session` guest seccomp | 已有完整 cBPF seccomp 引擎；在 `trames-oci` 写一个小型编译器将 OCI JSON seccomp profile 编译成标准 Linux `sock_filter` cBPF 数组直接注入！ |
| `linux.namespaces` | 虚拟 PID/Mount/IPC/UTS + 宿主 `netns` | 见第 5 节网络设计 |
| `linux.maskedPaths` & `readonlyPaths` | `trames-vfs` 路径遮蔽/只读覆盖挂载 | 新增：把 `/proc/kcore`、`/sys/firmware` 等绑定到 `/dev/null` 或空只读目录，对标 `runc`/`runsc` 默认安全策略 |
| `annotations["trames.dev/*"]` & GPU 设备 | `trames-vulkan` / `trames-gpu` | Opt-in 支持 `trames.dev/vulkan=true`、`trames.dev/cuda=true`、`trames.dev/network=sandbox\|host\|none`、`trames.dev/cpus=N` |

> **关键细节提醒（新手极易踩坑！）**：Docker 启动任何容器时，都会把 `/etc/resolv.conf`、`/etc/hostname`、`/etc/hosts` 以 **单个普通文件 bind mount** 的形式挂进容器！必须确认 `trames-vfs` 的 `hostfs` 支持 **单文件挂载（file-on-file bind mount）**，而不仅仅支持目录挂载！

---

## 4. 文件系统隔离模型：`openat2` 零 Gofer 架构 + 可选独立 Gofer

gVisor `runsc` 为了防止被攻破的 Sentry 直接访问宿主机文件系统，强制把所有文件 I/O 通过 9P/LISAFS 发给独立进程 `gofer`，代价是**元数据与小文件 I/O 慢 3×–10×**。

`trames-run` 采用 **两档可选模型（默认极速且安全，高敏场景可切 Gofer）**：

### 模式 A（默认）：`openat2(RESOLVE_IN_ROOT)` 锚定直通
1. `trames-run boot` 在进入宿主沙盒监狱**之前**，为 `root.path` 和每个 `mounts[]` 宿主源路径打开只读/读写 `O_PATH | O_CLOEXEC` 目录句柄（或单文件句柄）。
2. 进入沙盒后立刻 `pivot_root` 到一个空的只读 `tmpfs` 目录并卸载旧根，再激活宿主 `seccomp-bpf`（**完全禁止宿主 `open` / `openat`，只放行 `openat2` 且内核强检 `flags` 必须包含 `RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS`**！）。
3. **安全性**：即便 guest 逃逸并攻破 `trames-run` 宿主进程，内核 `openat2(RESOLVE_IN_ROOT)` 保证它绝对无法通过 `../`、符号链接或 `/proc/self/fd` 魔法链接跳出已授权的 `root.path` 与 bind mount 目录！
4. **性能**：**0 次跨进程 RPC、0 次数据拷贝**，文件元数据、mmap 与 `read`/`write` 速度远超 `runsc` 的 Gofer！

### 模式 B（Phase 3 可选 `--file-access=gofer`）：独立 Gofer 代理进程
- 为多租户云安全最高隔离等级提供：由独立 `trames-run gofer` 进程持有宿主机目录句柄，通过 `socketpair` + 共享内存环形队列向 `boot` 进程提供受检文件操作；`boot` 进程的宿主 `seccomp-bpf` 彻底移除 `openat2` / `stat` / `unlink` 等所有文件系统调用。

---

## 5. 网络架构：无缝接入 Docker Bridge、`-p` 端口映射与 Kubernetes CNI

这是替代 `runsc` 最核心的一关。Docker / Podman / containerd 在调用 `trames-run create` 之前，已经用 CNI 或 Docker 网络驱动做好了：
- 创建一个 Linux `netns`（路径写在 `config.json` 的 `linux.namespaces[type=="network"].path`）；
- 在该 `netns` 里插好了一端 `veth`（通常叫 `eth0`），配好了 MAC、IPv4/IPv6 地址、子网掩码、默认路由、MTU 与 Docker NAT/端口转发规则。

`trames-run` 提供与 `runsc` 对齐的 **3 种网络模式**：

### 模式 1（默认）：`--network=sandbox`（完全隔离用户态协议栈，100% 兼容 Docker/CNI）
1. **采集与接管（进入沙盒监狱前完成）**：
   - 临时 `setns(netns_fd, CLONE_NEWNET)` 进入目标容器 `netns`；
   - 通过 `NETLINK_ROUTE` 读取所有非 `lo` 网卡（`eth0` 等）的 **MAC、IPv4/IPv6 地址与前缀、默认网关、路由表、MTU**；
   - 在该 `netns` 内打开 **`AF_PACKET` (`SOCK_RAW`, `ETH_P_ALL`)** 套接字（后续可平滑升级 `TPACKET_V3` 零拷贝环形缓冲）绑定到 `eth0`；
   - **关键防坑——防止宿主内核抢答 RST**：抓完 IP 配置后，**必须从宿主 `netns` 的 `eth0` 上删除该 IP 地址（保留链路 `UP` 与 MAC，或者在 `eth0` ingress 挂一条极简 BPF/tc 丢弃给宿主栈的包）**！否则当外部 TCP SYN 进来时，宿主内核看到 `eth0` 没监听端口会抢先回 `TCP RST`，直接打断 guest 里的服务连接！
   - 切回原 `netns`（或关闭 `netns_fd`），以后沙盒进程仅持有这一个 `AF_PACKET` fd。
2. **接入 `trames-net`（复用现有 `smoltcp` L2 栈）**：
   - 在 `trames-net` 新增 `PacketLink` 驱动实现现有的 L2 设备接口（`trames-net/src/virtualnet.rs` / `ethernet.rs`），把 `AF_PACKET` fd 注册到 `HostEvents`（epoll），将收发的原始以太网帧直接喂给 `trames-net` 的 `smoltcp` 协议栈；
   - 按刚才采集到的 MAC / IP / 路由 / MTU 初始化 guest 虚拟 `eth0`；
   - **效果**：
     - Docker `-p 8080:80`、Docker 自定义网桥、Docker 内置 DNS（`127.0.0.11`）、Kubernetes CNI（Calico / Flannel / Cilium）**全部开箱即用**；
     - Guest 的所有 TCP/UDP/ICMP/raw socket 全在 Rust 用户态 `smoltcp` 里跑，**对宿主机内核网络协议栈 0 暴露**（彻底免疫宿主内核网络 0-day）！

### 模式 2：`--network=host`（高吞吐宿主 `netns` 原生 Socket 模式）
- `trames-run boot` 启动后永久 `setns(netns_fd, CLONE_NEWNET)` 进入该容器的 `netns`，底层使用 `trames-net` 现有的 `NetworkMode::Full`（直接在该 `netns` 里创建受检原生 Linux socket）。
- 依然享受容器级独立 IP / 路由 / Docker `-p` 端口隔离，同时获得接近裸机的 TCP/UDP 吞吐（适合信任网络栈、追求极限带宽的内部容器）。

### 模式 3：`--network=none`
- 仅启用 `trames-net` 的虚拟 `lo`（`NetworkMode::Loopback`），彻底断网（最适合纯离线不信任代码执行沙盒）。

---

## 6. 宿主侧纵深防御模型（对标 `runsc` 安全边界）

为了堂堂正正替代 `runsc`，`trames-run boot` 在加载完配置、打开所需 fd（`/dev/kvm`、dirfds、`AF_PACKET`、`control.sock`、GPU 设备若授权）之后、解除 PID 1 起跑栅栏**之前**，必须强制执行 4 道宿主加固：

1. **权限清零**：`prctl(PR_SET_NO_NEW_PRIVS, 1)` + `capset` 清除全部 Permitted / Effective / Inheritable / Ambient 能力；可选在独立 unprivileged userns 内运行。
2. **宿主文件系统隔离**：`pivot_root` 进空只读目录（仅留已打开的 `O_PATH` dirfds 供 `openat2(RESOLVE_IN_ROOT)` 使用）。
3. **宿主 `seccomp-bpf` 白名单**：
   - 仅放行运行 KVM 与沙盒必需的极小集合：`ioctl`（仅按 `request` 白名单放行 `/dev/kvm` 的 `KVM_RUN` / `KVM_GET_*` / `KVM_SET_*` / `KVM_CREATE_VCPU` / `KVM_SET_USER_MEMORY_REGION` 及 TTY/GPU 授权 ioctl）、`mmap`/`munmap`/`mprotect`/`madvise`、`futex`、`epoll_*`/`eventfd2`/`timerfd_*`、`read`/`write`/`pread64`/`pwrite64`/`readv`/`writev`/`fstat`/`newfstatat`/`getdents64`/`openat2`（校验 `RESOLVE_IN_ROOT`）、`clock_gettime`、`rt_sigreturn`、`exit`/`exit_group`、以及选定网络模式所需的 `recvmsg`/`sendmsg`/`sendto`/`recvfrom`。
   - **硬拦截**：`execve`/`execveat`、`fork`/`vfork`（vCPU 线程在 seccomp 生效前或严格限定 `CLONE_THREAD` 标志）、`ptrace`、`mount`/`umount2`、`bpf`、`io_uring_setup`、`userfaultfd`、`open`/`openat`、`chroot`、`setns`、`keyctl`、`perf_event_open`。
4. **资源与 DoS 隔离**：受控于上层 Docker/K8s 为宿主 `boot` 进程设置的宿主机 cgroup，防止单个恶意容器耗尽宿主 PID/FD/RAM。

---

## 7. Docker / Podman / containerd & Kubernetes 接入规范

### 7.1 Docker（`/etc/docker/daemon.json`）
```json
{
  "runtimes": {
    "trames-run": {
      "path": "/usr/local/bin/trames-run",
      "runtimeArgs": [
        "--network=sandbox"
      ]
    }
  }
}
```
运行测试：
```sh
docker run --rm --runtime=trames-run alpine uname -a
docker run --rm --runtime=trames-run -p 8080:80 nginx:alpine
docker run --rm --runtime=trames-run -e POSTGRES_PASSWORD=dev -p 5432:5432 postgres:16
```

### 7.2 Podman
```sh
podman run --rm --runtime /usr/local/bin/trames-run alpine uname -a
```

### 7.3 containerd & Kubernetes（`containerd-shim-trames-v1`，Phase 3）
- 遵循 containerd Shim v2 命名规则：二进制名为 **`containerd-shim-trames-v1`**（安装至 `/usr/local/bin/`），containerd 配置 `runtime_type = "io.containerd.trames.v1"` 即可自动发现。
- 实现 ttrpc `TaskService`（`Create`/`Start`/`Exec`/`Wait`/`Kill`/`Delete`/`ResizePty`/`Pids`/`Stats`/`Pause`/`Resume`/`Shutdown`），直接与 `trames-run boot` 的 `control.sock` 对话，消除 `runc` 式每次操作都 fork 一次 CLI 的开销。
- Kubernetes 配置：
```yaml
apiVersion: node.k8s.io/v1
kind: RuntimeClass
metadata:
  name: trames
handler: trames
```

---

## 8. 仓库与 Crate 组织设计

采用**独立仓库 `project-trames/trames-run`**（与 `trames-linux` / `trames-mac` / `trames-windows` 同级平铺，各自维护独立的发布节奏、`.deb`/`.rpm`/静态二进制打包与 CI，不和桌面/Wayland 环境混在一起）。

### 8.1 避免嵌套 Submodule：`trames-kvm` 上移至 `runtime`
`trames-kvm` 目前位于 `trames-linux/crates/trames-kvm`，但其依赖项**全部来自 `runtime` + `kvm-ioctls`/`kvm-bindings`**（零依赖 `trames-linux-app` / `cli`，且已用 `cfg(target_os = "linux")` 完整隔离）。  
为了避免 `trames-run` 嵌套引用 `trames-linux` 造成双层 `runtime` submodule 漂移，在开工 Phase 0 前先做一个小重构：
- 将 `trames-kvm` 上移为 **`runtime/crates/trames-kvm`**（Linux-gated，零影响 macOS/Windows 构建）；
- `trames-linux`（桌面/环境 CLI）与独立仓库 `trames-run`（OCI 容器运行时）都只 pin 唯一一个 `runtime/` submodule，共享同一份 `trames-kvm` 与 v6 共享并发页表成果。

### 8.2 `project-trames/trames-run` 目录布局

```text
trames-run/                           # 独立仓库：https://github.com/project-trames/trames-run
  Cargo.toml                          # workspace members: trames-oci, trames-run, (Phase 3) trames-shim
  runtime/                            # 唯一 git submodule -> project-trames/trames-runtime (含 trames-kvm)
  crates/
    trames-oci/                       # 纯平台无关 OCI 库（未来可被 macOS/Windows 无头沙盒复用）
      src/
        spec.rs                       # OCI config.json / process.json / State serde 结构与校验
        state.rs                      # <root>/<id> 目录管理、flock、原子 state.json
        seccomp.rs                    # OCI JSON seccomp profile -> Linux cBPF 编译器
        console.rs                    # Unix SCM_RIGHTS console-socket PTY 传递
        hooks.rs                      # OCI prestart/createRuntime/poststop hooks 执行器
        protocol.rs                   # control.sock RPC 消息定义（Start/Exec/Kill/State/Pause/Wait）
    trames-run/                       # 产出独立二进制 `trames-run`
      src/
        main.rs                       # OCI CLI 参数解析（兼容 runc/runsc 全部标准全局与子命令参数）
        boot.rs                       # 沙盒常驻进程：KVM + Session + pre-start barrier + control.sock
        rootfs.rs                     # openat2(RESOLVE_IN_ROOT) rootfs + 目录/单文件 bind mount 装配
        netns.rs                      # netns 探测 (rtnetlink) + AF_PACKET 接入 / host netns 切换
        jail.rs                       # 宿主侧 pivot_root + cap drop + seccomp-bpf 白名单
        gpu.rs                        # Vulkan / CUDA annotation 识别与受控设备装配
        pod.rs                        # (Phase 3) K8s CRI 多容器 Pod 共享沙盒管理
    trames-shim/                      # (Phase 3) 产出独立二进制 `containerd-shim-trames-v1`
      src/
        main.rs                       # containerd shim v2 入口与生命周期管理
        service.rs                    # ttrpc TaskService 实现，直连 boot control.sock
  docs/
    architecture.md                   # 本文档定稿版
    docker.md                         # Docker / Podman / Kubernetes RuntimeClass 接入文档
```

> **附带跨平台红利**：把 `trames-oci` 拆成平台无关 crate 后，将来若要在 macOS（HVF）或 Windows（WHPX）上做无头 OCI 沙盒（例如 AI Agent 沙盒执行器），只需把 `boot.rs` 的后端换成 `trames-hvf` / `trames-whpx` 即可 100% 复用！

---

## 9. 分阶段实施路线与硬性验收门禁

### Phase 0：`trames-kvm` 上移 + `trames-run` 独立建仓 + 单机 OCI Bundle 跑通（无 Docker 依赖）
- **交付物**：
  - 将 `trames-kvm` 从 `trames-linux` 上移至 `runtime/crates/trames-kvm`（保持 `#[cfg(target_os = "linux")]` 隔离），同步更新 `trames-linux` pin；
  - 初始化独立仓库 `project-trames/trames-run`（pin 唯一 `runtime/` submodule）并落地 `crates/trames-oci`（完整 `config.json` / `State` / `flock` / `console-socket` / `hooks` / `control.sock`）；
  - `trames-vfs` 补齐 **单文件 bind mount**、**`maskedPaths`/`readonlyPaths`** 与 **`openat2(RESOLVE_IN_ROOT)`**；
  - `trames-run` 实现 `create` / `start` / `state` / `exec` / `kill` / `delete` / `run` / `list` / `pause` / `resume`；
  - 网络先支持 `--network=none` 与 `--network=host`（`setns` 进目标 `netns` + 现有 `NetworkMode::Full`）。
- **验收门禁**：
  - 用 `oci-runtime-tools` 或自建 OCI 规范测试集验证 `create→state(created)→start→state(running)→exec→pause→resume→kill→state(stopped)→delete` 完整状态机；
  - 验证 `--console-socket` PTY 交互、退出码透传、单文件 bind mount、信号转发、symlink 越狱尝试被 `openat2(RESOLVE_IN_ROOT)` 拒绝返回 `EXDEV`/`ENOENT`；
  - `amd64` 与 `aarch64` Linux 构建与单测全绿。

### Phase 1：Docker & Podman 真机集成（单容器 MVP）
- **交付物**：
  - 兼容 Docker / Podman 传入的全部标准全局参数（`--root`、`--log`、`--log-format`、`--systemd-cgroup` 等）；
  - 补齐 `linux.seccomp` OCI JSON → cBPF 编译器、`rlimits`、`capabilities`、`user/additionalGids`、`linux.resources`（内存/CPU/PID 限额）。
- **真机验收门禁（`amd64` Linux 主机，如 `pve.lan` 或 KVM 测试机）**：
  - `docker run --rm --runtime=trames-run` 真实跑通以下官方镜像并校验功能：
    1. `alpine`（基础执行、管道、交互 `-it`、`docker exec`、`docker stop` / `kill`）
    2. `nginx:alpine`（`-p 8080:80` 宿主机 `curl` 访问返回 200）
    3. `redis:7-alpine`（`redis-benchmark` 正常通过）
    4. `postgres:16-alpine`（初始化建库 + `psql` 读写 + 正常关停数据持久化）
    5. `python:3.12-slim` & `node:22-alpine`（`-v` 挂载宿主代码目录运行并验证 `ro` 拒绝写入）
  - `podman run --rm --runtime /usr/local/bin/trames-run` 同等通过。

### Phase 2：`--network=sandbox`（`AF_PACKET` + `smoltcp`）+ 宿主安全加固 + GPU 容器 + 对标 `runsc` 基准
- **交付物**：
  - `trames-net` 接入 `PacketLink`（`AF_PACKET` raw socket → `smoltcp` L2 栈）+ `rtnetlink` 自动采集与清除宿主 `eth0` IP 防 RST；
  - `jail.rs` 启用完整宿主 `pivot_root` + 降权 + `seccomp-bpf` 白名单；
  - 支持 `trames.dev/vulkan` / CUDA GPU 容器直通；
  - 集成 v6 共享并发硬件页表后的 `trames-kvm`。
- **验收门禁**：
  - `--network=sandbox` 下 `docker run --runtime=trames-run` 的 `-p` 端口映射、容器间自定义 Docker bridge 互通、Docker DNS 解析、外网 HTTPS 全部通过，且抓包验证零宿主内核误发 TCP RST；
  - 安全逃逸红队测试：容器内测试 symlink 逃逸、`/proc` 越权、宿主 `seccomp` 拦截验证全通过；
  - **对标基准报告（同机同镜像三方对比：`runc` vs `runsc --platform=kvm` vs `trames-run`）**：
    - 冷启动延迟（`docker run alpine true` P50/P95）；
    - 多核 CPU 计算（Geekbench / sysbench）；
    - 文件系统 I/O（编译 / `tar` 解压 / `sqlite`，展示零 Gofer 优势）；
    - 网络吞吐与延迟（`iperf3` / HTTP `wrk`）；
    - 内存占用（空闲容器 RSS 对比 `runsc`）；
    - GPU Vulkan 计算容器演示（`trames-run` 独有优势）。

### Phase 3：Kubernetes 生态（`containerd-shim-trames-v1` + 多容器 Pod + 可选 Gofer）
- **交付物**：
  - `containerd-shim-trames-v1`（ttrpc `TaskService`）；
  - 多容器 Pod 共享沙盒（CRI `sandbox-id` 关联，同 Pod 容器共享网络/IPC/UTS 与单个 KVM 实例）；
  - 可选 `--file-access=gofer` 独立文件代理进程模式。
- **验收门禁**：
  - `ctr run --runtime io.containerd.trames.v1` 与 `k3s` / `kind` 中部署 `RuntimeClass: trames` 的多容器 Pod（如 `nginx` + sidecar 通过 `localhost` 互通），Pod 生命周期、日志、exec、metrics、驱逐回收全通过。

---

## 10. 工程纪律与风险备忘

1. **禁止在 `trames-run` 中破坏 `trames-runtime` 跨平台性**：所有 Linux 专有代码（`openat2`、`setns`、`AF_PACKET`、宿主 `seccomp-bpf`、`pivot_root`）严格隔离在 `crates/trames-run`（`#[cfg(target_os = "linux")]`）中，绝不污染共享 `runtime` 的 Apple/Windows 构建。
2. **禁止新建轮询线程**：`control.sock`、`AF_PACKET`、`console-socket` 全部直接挂入 `trames-runtime` 现有的 `HostWait` / `HostEvents`（epoll）事件源中，由现有 worker 统一唤醒，遵循 `AGENTS.md` 零多余服务线程原则。
3. **与 v6 协同**：Phase 0–1 随时可以并行开发验证；Phase 2 的性能对标基准建议在 **v6 共享并发硬件页表落地到 `trames-kvm`** 后跑，直接打出最具说服力的 `trames-run` vs `runsc` 成绩单。
