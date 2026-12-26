# Hosted KVM 首轮验收 · 2026-12-26

共享 Runtime 锁定 `4ed1f08e69ecb757e05ab06aeca11f1a7d1a7b7a`。用 macOS 上的仓库指定 Rust nightly 交叉构建静态 musl 二进制，dev profile、opt-level 1。以下是本次测试样本，不能据此推断生产性能或多租户隔离强度。

| Linux 宿主 | 沙盒调用者 | 测试配置 | 结果 |
|---|---|---|---|
| aarch64，7.0.0-44-generic，Lima 内嵌套 KVM | UID 502，kvm 组，CapEff 0 | 1、2、6 个 CPU | 每组 11/11 |
| amd64，6.14.8-2-pve，KVM | UID 65534，kvm 组，CapEff 0，no_new_privs | 2 个 CPU | 11/11 |

使用同架构 Alpine 3.22.6 minirootfs。测试在临时目录复制根目录，每项独立，不需要安装系统服务。

```sh
cargo test --workspace --locked
python3 scripts/check-pin.py
python3 tests/bundle.py --binary target/debug/trames-run --rootfs /path/to/alpine --cpus 2
```

覆盖创建时的快照和启动屏障、短任务退出、错误配置和找不到程序、PATH 脚本、并发创建和崩溃回收、前台信号转发、阻塞期间的控制和 exec、UID/GID 与能力集、Guest 资源控制、只读与临时挂载、SCM_RIGHTS 终端交接和窗口变化。运行对象包含真实 Linux ELF 和 shell，退出码分别验证到原始进程和额外进程。

## 本轮样本 SHA-256

| 架构 | minirootfs.tar.gz | trames-run |
|---|---|---|
| aarch64 | `821565fa8f3953eefd12497b166b4b50add2f7c57fb312e75862f5867e06fefe` | `d4b0b4d5257811ba7e3127e64524f324d475d2c14dfdc041a9100df318c4992c` |
| amd64 | `27694aaa55fd7a9e3ef596e0ad4eb66802308bb20172b17030cd5f4d8ae9bac2` | `2cbdd4feba13c830acfc1b5ad94daf4d9b72237b9c27fddae39f4a15cbc7e06c` |

边界为直接操作 OCI bundle、默认 Hosted、普通用户有权打开 /dev/kvm 和 bundle。此轮没有验证完整 Runtime Spec、引擎接入、Guest 后端和不受信任工作负载。

## 第二轮 · 文件与进程授权

共享 Runtime `8c50d46d655270298a75a26a7126dc1eeaa907c1`。相同 Alpine、构建方式与两台主机。aarch64 的 1、2、6 CPU 和 amd64 的 2 CPU 各通过 14/14。新增验证包括单文件只读和可写别名、创建后宿主更名、原路径替换、进程软硬上限、按序更新的设备访问掩码和中断恢复。Linux 的 HostFS 与 BPF 验证共 65 项，Apple 共 55 项。两端的进程资源限制各通过 8 项。

aarch64 使用 runc 1.3.4 的 `runc spec` 生成原始配置，在现成 Alpine 根目录上运行 `trames-run run --cpus 2 orig`。交互 shell 报 PID 1，`ulimit -Sn` 和 `ulimit -Hn` 都返回 1024，`exit 37` 回传 37。未修改生成的 config.json。另连续执行不存在的入口 75 次，同一 ID 均可立即重用。

此前的一次失败启动中，CLI 在沙盒原子替换停止状态前收到错误并回收进程，目录内遗留临时文件。现在错误回复在落盘之后，强制清理也可处理状态尚未发布的目录。

## 第三轮 · 进程策略和引擎

共享 Runtime `349d486bf82cded9b07fb00bd5e509765aea2f56`。相同四组 Hosted 验收各 15/15，覆盖按参数区分的 Guest seccomp 限制、子进程继承、系统参数、OOM 调整、私有 cgroup 路径和高于全局任务容量的用户额度。20 项进程资源测试在 Apple 通过。顶层 9 项单元测试覆盖两套 ABI、未知调用拒绝和 64 位参数比较。

另在 aarch64 Lima 内开启一次性的私有 mount、PID、UTS、IPC、cgroup 和网络命名空间。/run 使用独立 tmpfs，宿主 cgroup 挂载在测试命名空间中只读。使用 Ubuntu 解包到临时目录的 Docker 29.1.3、containerd 2.2.1 及 Podman 4.9.3、conmon，存储驱动 vfs，导入本地 Alpine。没有安装系统服务。两种引擎均由测试机的 sudo 启动，单独的 bundle 测试继续以普通用户执行。

- Docker 通过 containerd 的 runc v2 shim 调用 trames-run，Podman 通过 conmon，使用 cgroupfs 和 `--cgroups=no-conmon`。
- `tests/engine.py` 两端通过。前台 `run --rm` 验证 Guest PID 1、/etc/hostname、Seccomp 2 和退出 37。后台容器输出就绪日志，经引擎 TERM 后 wait 返回 42，随后删除。
- 两端使用 `--network=none`，保留引擎生成的 seccomp 配置。测试明确选择 `apparmor=unconfined`，初始的具名 AppArmor 配置按预期被拒绝。未证明具名策略、普通用户引擎、外部网络或不受信任负载的兼容性。

## 第四轮 · 执行附加命令

共享 Runtime `3f71af4c6f457ad81c9a72d0f5a9a805a48e03f0`，共用 CLI `c457af64a1dc38c74a6b378f7e9e37256ddd9c3b`。两台宿主的四组 Hosted 验收各通过 17/17。Apple 与 Linux 原生的命令通道测试各 7/7。

- 交互终端在同一容器中分离启动，验证主端交接、宿主 PID 和退出。OCI process 对象的环境整体替换、附加组、umask、OOM 分值、软硬限额均不影响下一次 exec。非 root 进入权限为 0700 的 /root 返回 126，缺失入口返回 127，失败不生成 pid-file。
- 沿用第三轮隔离条件，Docker 和 Podman 的 exec 都验证 UID 3211、GID 1123、工作目录 /tmp 和带等号的环境变量，逐字节比对 128 KiB 二进制流并返回 17。原容器继续运行，TERM 后 wait 仍返回 42。
