# trames-run 的实现边界与验收计划

产品只面向 Linux 宿主，支持同架构 amd64 和 aarch64。容器引擎负责获取镜像、展开分层、准备 bundle 和编排。Trames Mac、Windows 与 Linux 桌面产品继续维护自己的环境管理入口。

实现以 [OCI Runtime Specification v1.2](https://github.com/opencontainers/runtime-spec/blob/v1.2.0/runtime.md) 为目标。下面区分已接通的路径和后续工作。[最初的设计稿](https://github.com/project-trames/trames-run/blob/e35cb8b04eac1f0813710b22d266ccf009c8b0ee/docs/architecture.md) 保留了项目沿革，里面的性能估算和安全假设不能作为当前验收结论。

## 引擎入口

压缩包提供 `bin/trames-run` 和 `bin/trames-run-guest`。后者是一个调用相邻二进制的 shell 脚本，统一前置 `--backend guest`。全局选项只决定新建容器的默认后端。已有容器通过状态根和 ID 找到原沙盒。`features` 报告相应入口的默认值。参数解析、控制命令和内核镜像都由同一份可执行文件提供。具体配置见[引擎接入](engines.md)。

## 执行边界

```text
引擎或用户
    └── trames-run CLI
          ├── 解析 config.json，校验配置与启动权限
          ├── 每个容器一个独立 boot 进程
          │     ├── 已授权目录、控制 socket、stdio 或 PTY
          │     ├── Hosted KVM → 共用 Session / Linux / VFS / Net
          │     └── Guest KVM → 同一 Rust 内核在 VM 内执行
          └── state / start / exec / ps / stats / kill / pause / resume / wait / delete
```

- **Hosted 是默认后端。** 用户指令在 KVM 上跑，宿主进程内的共用内核处理 Linux 调用。每个容器只启动本身的沙盒。并发资源按对象共享，沿用 Runtime 的 worker、HostWait、HostEvents 和进程控制通道。
- **Guest 通过 `--backend guest` 选择。** 同一份 OCI 进程与挂载策略静态链接到裸机 Session。宿主为每个 vCPU 提供一个 KVM 执行线程，原控制进程使用 HostWait 等待设备、控制连接和信号。Guest 内核自行调度任务、处理缺页和维护页表，按需经磁盘窗口访问已授权句柄。尚未接通的组合会拒绝启动。
- **自治优先。** 进程、任务、信号、文件权限、网络协议与内部资源计费由 Trames 管理。普通用户可使用已有的 KVM 设备授权。内部 UID 0 不给宿主进程提权。
- **宿主拥有最终资源授权。** 物理内存、执行时间、文件授予、设备和外部网络由宿主约束。不能把宿主线程数解释成容器任务数，也不能把应用内存与整个沙盒占用混为一谈。

## 生命周期和失败语义

1. `create` 由目录创建操作抢占一个 ID，并用文件锁保护建立和销毁。CLI 在私有通道中发送配置快照，沙盒检查 KVM、固定文件授权和控制端点后才报告 `created`。此时不会按 `process.args` 查找或运行用户程序。失败回收新建资源，保留调用方提供的 bundle。
2. `start` 在原沙盒解析 Guest 的 cwd、PATH 和可执行文件，保留空参数和空环境。装载成功并进入 Session 初始化后发布 `running`。状态只由沙盒写入，短命进程的退出不会被 CLI 的迟到更新覆盖。
3. 运行中通过 `control.sock` 传递信号、暂停和恢复请求。控制 socket 与 `control.exec` 注册在原 HostWait。后者复用共用 CLI 的流传输和 Runtime 的 HostSpawn。原 TRMEXEC1 仍可用。按需启用的 TRMEXEC2 携带进程配置，收到 Guest PID 之后才确认成功。额外进程有独立的输入输出、身份、环境、资源限额与退出状态。控制消息不参与普通访存和任务调度。
4. 引擎发起的分离式 exec 由一个可等待的转发进程保持原连接，pid-file 记录其宿主 PID。命令未获准时不发布 PID。终端由 Guest PTY 处理行规。带 `--console-socket` 的创建通过 SCM_RIGHTS 发出宿主 PTY 主端，宿主从端使用 raw 模式。普通前台 CLI 退出后恢复调用方终端。
5. 沙盒用原子替换发布 `state.json`。除 OCI 字段外，内部记录还有启动标识、宿主进程出生时间、后端与退出码。对外 `state` 单独序列化。pidfd 用于等待与必要的强制终止，宿主 PID 复用或沙盒崩溃后不能向其他进程发信号。非正常死亡且没有退出记录时不伪造成功。
6. 普通 `delete` 只接受 `stopped`。`delete --force` 是清理扩展。`run` 复用相同路径，前台模式等待并删除。独立的 `wait` 不保留额外服务进程。

## exec 的父进程与退出回收

OCI 调用方持有额外命令的退出状态。命令看到的 PPID 是 0，表示父进程在容器的 PID 命名空间之外。创建时仍使用 PID 1 的准入、CPU、挂载和 cgroup 上下文。线程组退出后，共用内核把状态交给外部调用方，按原有回收流程释放任务和句柄。容器的 PID 1 无需为这些命令调用 `wait`，也不会收到它们的 SIGCHLD。

命令自行创建的普通子进程保留容器内的父子关系。父进程退出时，孤儿仍会由子收割进程或 PID 1 接管。`CLONE_PARENT` 沿用调用者的父进程。额外命令与进程查询均不要求工作负载扮演 init。

## 进程查询与信号

`ps` 和 `stats` 仅在运行态可用。沙盒在原来的控制通道上按需启用 TRMINS01 查询。请求由持有 Session 的一侧处理。Hosted 在沙盒内读取，Guest 在虚机内读取。双方都用 VFS 已关联的任务来源，无需挂载 procfs、启动辅助进程或另开采样线程。每次读取来自活跃内核。任务可以在读取期间退出，两条命令之间也可能发生变化。

`ps` 按容器 PID 排序，显示线程组长的名称、有效身份、状态和线程数。身份经过用户命名空间映射，输出不含 argv 和环境变量。`ps -f json` 仅输出 PID 数组。容器 PID 与 `state` 中的宿主沙盒 PID 属于两个空间。

`stats` 额外请求内存驻留数据。共用内核按地址空间去重后返回原始总值，避免多线程重复计费。跨地址空间共享的页面仍可能重复计入。这一字段用于观察应用内存。比较 Hosted 和 Guest 的完整开销需要在宿主上测量沙盒 PSS。CPU 时间先按各个 vCPU 的 10 毫秒节拍取整再相加。

普通 `kill` 向原来的 PID 1 投递。`kill --all` 从当前 Session 的信号目录取得各个线程组的引用，再逐组向共享收件箱投递。退出、掩码、忽略信号和作业控制沿用共用内核的处理逻辑。读取目录时不持锁唤醒任务。信号 0 只检查存活状态。KILL 仍取消整个容器并返回 137。该授权不涉及宿主同号进程。

## 生命周期钩子与特性发现

`trames-run features` 输出可供引擎读取的 JSON。其版本号表示能解析的配置版本范围。具体机器的 KVM、路径与设备授权仍在创建时检查。

钩子顺序与状态按 [OCI 1.2 生命周期](https://github.com/opencontainers/runtime-spec/blob/v1.2.0/runtime.md) 和 [配置中的 Hooks](https://github.com/opencontainers/runtime-spec/blob/v1.2.0/config.md#posix-platform-hooks) 实现。每个钩子从标准输入读取一次公开的 OCI 状态，容器应用有独立的标准流。内部记录不会通过 `state` 或钩子输入公开。

| 阶段 | 路径与执行环境 | 输入状态 |
| --- | --- | --- |
| `prestart`、`createRuntime` | 宿主路径，由运行时以调用者身份执行 | creating |
| `createContainer` | 运行时固定单个只读可执行文件，Trames 在切根前的挂载树执行 | creating |
| `startContainer` | 路径查找与执行都在切根后的容器内 | created |
| `poststart` | 宿主，在应用成功启动后通知 | running |
| `poststop` | 宿主，在删除或创建失败回滚后通知 | stopped |

`createContainer` 可以在 `/rootfs` 看到最终容器挂载，包括 tmpfs。临时根的 `/bin`、`/sbin`、`/lib`、`/lib64` 和 `/usr` 指向镜像中的同名目录。选择同架构静态程序或镜像提供解释器和库的程序。钩子不会自动获得宿主的库目录。Guest 在需要此阶段时提前启动，钩子完成后让启动 CPU 在一次设备退出中等待 `start`，临时挂载保留在同一台虚机内。

同一阶段按数组顺序调用，超时以秒计。创建或启动阶段失败会阻止应用启动。`poststart`、`poststop` 失败记录警告并继续后续通知。仅对可信 bundle 启用运行时，尤其要审核所有在宿主执行的钩子及其环境。宿主钩子拥有运行时调用者本身的权限。

## 首批配置范围

- 支持解包目录、只读 rootfs、目录与普通文件 bind、按声明顺序装配的 proc、sysfs、tmpfs、devpts、mqueue 与 cgroup2。路径通过 Guest VFS 解析，宿主 bind 来源必须由调用方明确授权。打开来源时通过 openat2 禁止魔术链接，先检查类型，再向 VFS 交付独立文件句柄。单文件挂载只持有该 inode，不授予其父目录。
- 支持数字 UID、GID、附加组、umask、五组 capability 掩码、noNewPrivileges、hostname、domainname、cwd、argv、env 和终端初始尺寸。未给 capabilities 时默认空集。process.rlimits 按共用内核的 prlimit 策略整组校验，支持内核已有的可写资源。虚拟设备名单和访问规则在 VFS 内生效，Guest cgroup BPF 可以继续收紧权限。
- 在 Guest cgroup v2 子树应用 pids.limit、CPU quota/period 和 memory.limit。总内存上限也传给 Runtime 的内存预算。未指定内存时沿用 host-managed 模式。CPU 槽从宿主可用并发度及额度确定，也可传 `--cpus`。
- 缺省网络为 `none`，只允许容器自己的回环。两个后端均支持显式选择 `virtual` 获取出站授权，可叠加多个 TCP 和 UDP 端口发布。Hosted 还可选择原生出站模式 `direct` 或显式授权 `host`。
- linux.cgroupsPath 在每个沙盒内解析并逐级建立。启用 cgroup 命名空间时，进程看到自己的子树。sysctl、OOM 分值、CPU shares 和 cpuset 均交给共享内核。Guest 不提供额外的交换空间。
- OCI seccomp 按实际执行架构编译成经典 BPF，经共用内核验证后装到初始进程，随 fork 继承。支持无条件规则、64 位比较与掩码，以及 ALLOW、ERRNO、TRAP 和 KILL 类动作。重叠规则优先采用约束最严的动作。ABI 编号表由 scripts/syscalls.py 从 linux-raw-sys 0.12.1 的 Linux UAPI 常量生成。宿主进程的安全策略独立管理。
- 需要具名 AppArmor 或通知监听器的配置会被拒绝。不支持的安全配置或外部命名空间引用必须报告错误。当前仅验证受信任工作负载。目录授权与宿主 no_new_privs 不能单独作为多租户安全边界。

## 宿主预检与文件授权

`doctor` 使用与创建相同的 KVM 检查和文件授权路径。它读取当前调用者的 UID 和平台信息，检查 pidfd、procfs、带 CLOEXEC 的 close_range、openat2 及内置 Guest 镜像。检查结果单独列出，失败不会创建状态根。Guest 只解析镜像的区段表和启动页就能在创建时拒绝超出镜像容量的 CPU 数量。

授权目录内并发创建同一个文件时，争用目录写入权的调用保留原始解析结果、打开选项和预留描述符。工作项沿用内核的文件等待接口，在收到可用通知后检查是否已有其他创建者成功。普通追加使用获胜者创建的文件，排他创建返回 EEXIST。取消尚未完成的调用会释放预留的描述符。

## 授权文件的共享映射

`MAP_SHARED` 使用当前沙盒的 inode 和文件页。进程通过同一授权中的不同文件名、独立打开的描述符和 `exec` 访问同一个 inode 时，可以观察对方的写入。只读描述符不能申请共享写入。私有映射保留写时复制语义。没有使用过共享映射的文件继续使用按需读取的私有映射路径。

`fsync`、`fdatasync` 和 `msync` 会在相应范围内提交已修改的映射页。追加写的位置由宿主原子追加的实际返回值确定。关闭原始描述符、重命名或删除路径不会把仍然存活的映射转移到新文件上。

共享页和记录锁的范围是同一沙盒内的同一个 VFS inode。独立沙盒、独立授权和宿主进程可以有自己的缓存和锁。使用 SQLite WAL 等需要共享内存的数据库时，写入者和并发读者应放在同一沙盒内。跨后端接续使用数据卷前，先同步、关闭连接并结束原沙盒。避免在仍有映射时从外部修改或截断文件。

## 资源与创建时序

`linux.resources.unified` 的键表示单个控制文件，值是交给共享内核的字符串。创建时在沙盒内逐层启用需要的控制器，再向目标组写入设置。已用专用字段设置同一个文件、文件只读、控制器不可用、数值非法或路径越界都会使创建失败。成员、冻结和终止由生命周期接口管理。`cgroup.max.depth` 和 `cgroup.max.descendants` 可作为层次限制。多行 `io.max` 会按设备逐行提交，实际设备由 Trames 校验。

`memory.max` 按内核接受的页对齐值同步到 Session。内存上限同时适用于容器钩子、主程序和 `exec`。未设上限或使用 `max` 时沿用宿主可用内存信息。`pids.max` 统计内核任务。限制为 1 时可以启动一个进程，后续的额外任务会被拒绝。宿主进程的整体 PSS 还包含运行时和设备等占用。

`--cpus` 指定虚拟 CPU 数量。`cpu.max` 控制时间预算，`cpuset.cpus` 在虚拟编号中指定允许调度的集合。自动选择槽位时会兼顾配额和掩码中的最高编号。初始调度与后续运行队列都使用实际生效的掩码，不修改任务请求过的亲和性。容器钩子沿用相同拓扑。每个短钩子都有独立的任务生命周期，退出后按原组的 inode 和当时的额度重新登记下一阶段的 PID 1。不能通过迁移钩子或重建同名目录改变下一阶段的原始归属。

Guest 的普通配置保留延迟启动。若有 `createContainer`、显式 cpuset、正数内存上限或 `unified`，Guest 会在 `create` 中完成资源设置并确认成功。此时主程序仍需等待 `start`。

## 用户命名空间

默认配置可以直接由普通用户运行。需要显式用户命名空间时，在 `linux.namespaces` 中加入 `user`，同时提供 `uidMappings` 和 `gidMappings`。`spec --rootless` 用调用者的实际 UID 和 GID 生成一对单项映射。当前要求两个表都覆盖容器内的 0。每张表都必须能在共用内核的一次映射写入中提交。两侧区间重叠、空区间、越界以及未映射的初始进程身份会在创建阶段被拒绝。

映射由 Trames 内核的父命名空间建立。任务内部保留全局数值，在进程入口、exec、设备属主以及 tmpfs 和 devpts 的 UID/GID 参数处转换。启用映射后，宿主授权保留磁盘上的原始数值。不能从父空间映入的属主按内核的溢出策略呈现。宿主端读写和修改文件属主仍受调用者的真实权限约束。不会启动宿主 UID 映射助手，也不要求修改宿主的用户命名空间开关。

兼容 `runc spec --rootless` 把只读 `/sys` 递归挂到相同路径的声明。此特定声明解析成 Trames 自己的 sysfs。宿主的 sysfs 不会因此成为容器的文件授权。外部用户命名空间路径仍不受支持。

## 网络与终端

两个后端复用 trames-net。Hosted 使用独立 Fabric。Guest 的协议栈在虚机内，通过一对 virtio 收发队列接入独立 EthernetGateway。每个槽位只接受绑定的 DMA 地址，监控端检查索引、长度和方向后才复制帧。原控制进程在同一个 HostWait 上处理设备通知、原生 socket 和协议到期时间。没有为收发包新增线程。

只有创建者能用 `--network virtual -p` 授予宿主监听。未指定地址时只绑定 IPv4 回环。宿主端口可由操作系统分配，`ports` 读取创建时实际获得的地址。发布失败会让整次创建回滚。容器停止时释放全部监听，OCI 公共状态不携带转发信息。未安装宿主网桥或防火墙规则。引擎自带的端口发布需要单独适配，不能把它当成这些显式授权。

共享网段是显式授权。使用 `--network virtual --segment NAME` 时，同一用户、同一个状态根和同名网段下的实例通过本地以太网通道交换帧。网段名区分大小写。创建时按可用槽位租用节点号 2 到 254。地址为 `10.0.0.N` 和 `fd00::N`，后者的末段用十六进制表示。单独使用 `--network virtual` 时，各实例仍有独立网络。

`--alias db` 注册网段内唯一的 `db.trames`，不区分大小写。每个节点也有 `envN.trames`。应用需要通过 bundle 自己的 `/etc/resolv.conf` 使用 `10.0.0.1` 或 `fd00::1` 提供的 DNS。地址租约覆盖创建、运行和释放。DNS 只承认仍由活动节点持有且对应同一 socket 的记录。进程崩溃后文件锁自动释放，后续创建在获得独占租约后清理遗留的套接字。普通文件和软链接不会被替换。空闲记录保留在私有状态目录中。

Hosted 直接将 Fabric 连接到网段。Guest 仅获得节点号和网卡队列，监控进程负责把对端报文交给网卡，保留原有网关和端口发布。节点等待与连接背压沿用已有的 HostWait 和 WireWait。`network -f json ID` 查询生效中的虚拟网卡，OCI 公共状态保持不变。网段面向相互信任的工作负载，不提供成员间的访问控制。各网段仍有 virtual 模式原有的外部访问权限。

引擎启动带终端的额外进程时，Trames 从当前 devpts 和原有额度分配一对终端，子进程继承从端。用户进程再次打开设备仍要通过原来的设备访问规则。Guest 在任务退出后等待 stdout 和 stderr 的最后一批输出被宿主接收，复用设备的共享就绪通知。

## 后续交付

1. 完善容器资源限制、宿主授权、seccomp 和故障恢复。
2. 扩展长时间、多容器和真实服务负载下的驻留、回收与延迟测量。
3. 继续验证 Docker 和 Podman 的资源统计和引擎网络。由上层或显式授权方准备外部网络端点，按需接入 AF_PACKET。DNS、宿主限额与统计分别验收。
4. 按授权接入 GPU。专用 containerd shim 与 Kubernetes 多容器 Pod 共享沙盒后续单独验证。保留各容器独立根目录、PID 语义和子组额度。
