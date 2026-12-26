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
