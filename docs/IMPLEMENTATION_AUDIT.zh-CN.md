# SpaceOS-9 实现审计

基线为 develop 的 7b06a6d。通过 Git 文件清单和源码搜索覆盖 src、arch、modules、user、packages、tools、构建配置和文档，重点逐段复核 Linux ABI、统计来源、设备回调以及桌面消费路径。未逐行审查所有驱动、第三方依赖和包内容。以下是静态结论，复测列是建议的验收条件，未启动虚拟机。行号均对应基线。优先级按应用能否察觉失败和结果影响排列。

## 优先修复的行为

|优先级与接口|代码证据及实际影响|复测|
|---|---|---|
|P0 同步写回|src/syscall/mod.rs:614 → src/syscall/memory.rs:281。msync 校验地址、标志、映射后返回 0。注释提到 fsync，函数没有调用它，也没有等待写回或返回写回错误。不能据此断言数据一定丢失，但 MS_SYNC 成功无法证明落盘。另一路 syncfs 在 src/syscall/linux.rs:958 确实调用文件系统 sync。|文件共享映射写入后执行 MS_SYNC，在测试后端观察写回完成并注入 I/O 错误。仅从页缓存重读不算通过。|
|P0 多核屏障|src/syscall/linux.rs:1477 对 QUERY 宣告支持 GLOBAL、PRIVATE_EXPEDITED 及注册。三者都只做本地 SeqCst fence 和 yield_now。src/sched/mod.rs:690 在当前 CPU 队列上调度，未见逐 CPU 执行和确认，也未记录注册。依赖该契约的并发库可能误判。|检查注册前后行为，跟踪每个目标 CPU 在系统调用返回前的屏障确认。实现前缩减 QUERY 掩码。|
|P1 内存锁定|src/syscall/mod.rs:616 与 src/syscall/memory.rs:330。mlock 和 munlock 走同一段范围检查，mlock2 未传 flags，mlockall 和 munlockall 直接返回 0。未维护锁定、预取和未来映射状态。注释假设无 swap，默认配置 .config-default:62 已启用 ZRAM，是否实际换出还取决于运行配置。|无效 flags 应报错。验证延迟分配页、未来映射和解锁前后的驻留及记账。|
|P1 映射语义|src/syscall/memory.rs:244。madvise 对 0–3、9–21 在检查后返回 0。随机或顺序访问提示可忽略，但 REMOVE、DONTFORK、WIPEONFORK 等有可观察结果。本分支未更新继承策略或移除文件内容。DONTNEED 和 FREE 确实调用 discard_private。|分别检查 fork 后子进程映射是否存在、内容是否清零，以及共享文件指定区间是否被移除。|
|P1 调度策略|src/syscall/linux.rs:484。合法 PID 和零优先级下，设置 BATCH、IDLE 返回成功，未更新任务。读取统一为 OTHER，getparam 返回 0，RR 间隔固定 4 ms（541）。|设置 BATCH 后读回策略，另测任务实际运行权重。|
|P1 可写配置|src/vfs/procfs.rs:1358。file-max、inotify 三个上限、vm/overcommit_memory、进程 oom_score_adj 和 loginuid 的写分支直接返回字节数。读端 988、999、1020、517 分别给出常量，未保存输入。相邻的 nr_open 有解析和 setter。|在一次性环境逐项写合法非默认值、重新打开读取并验证实际效果。非法值应被拒绝。|
|P1 网络选项|src/net/tcp/mod.rs:2103。TCP_USER_TIMEOUT、TCP_QUICKACK 和编号 7（TCP_SYNCNT）只返回 Ok，未应用传入值。src/net/netlink/mod.rs:758、814 对 SO_TIMESTAMP、SO_TIMESTAMPNS 设置返回成功、读取恒为 0。|对 Netlink 验证读回和接收时间戳，对 TCP 验证超时行为。不能只检查 setsockopt 返回码。|
|P1 重启和关机|src/syscall/linux.rs:1904。CAD 开关直接成功。重启、停机和关机经过文件系统同步后进入架构层。src/arch/aarch64/cpu.rs:55、src/arch/riscv64/cpu.rs:59 忽略 restart，关中断并循环 halt。该结论不适用于 x86_64。|各平台分别观测虚拟机 reset、shutdown 事件，串口停止输出不足以证明关机。|
|P2 图形模块注册|modules/xjgpu/module.cpp:88 转交宿主服务。modules/xjgpu/spk_xjgpu.cpp:1199、1204 的图像捕获和渲染注册忽略全部参数，返回 G2D_OK。1209 起的性能计时和帧节奏记录也是占位。1175 附近的驱动注册确实保存了操作表。未确认哪些设备依赖上述回调。|测试注册后回调是否被调用，未接入时应明确返回不支持。|

## 固定值和简化数据

|接口与位置|数据来源和局限|
|---|---|
|sysinfo，src/syscall/linux.rs:283|运行时间、物理内存和任务数有来源。三项负载、共享内存、缓冲区和两项 swap 数据全部填零。src/vfs/procfs.rs:942、814 已分别读取调度器负载和 zram 统计。可在有负载或已启用交换区时交叉核对，注意负载定点数单位。|
|getrusage 和 times，src/syscall/linux.rs:237、257|子进程时间为零，RUSAGE_CHILDREN 整块为零。SELF 和 THREAD 都读当前任务。ru_maxrss 用当前驻留页替代历史峰值。18 个 64 位槽中自愿和非自愿切换写入 14、15，按 Linux 64 位布局应在 16、17，当前会被解释为接收消息数和信号数。已用宿主 Linux x86_64 的 sys/resource.h 和 offsetof 核对四个槽位。可用先分配再释放、等待子进程、主动让出 CPU 三组负载分别核对。|
|进程内存，src/vfs/procfs.rs:336、403、416、425|status 的 VmSize 与 VmRSS、statm 的前两项、stat 的 vsize 与 rss 都来自 resident_pages，单位各异。statm 剩余五项为零。预留大块地址空间但只触碰一页即可区分两个概念。|
|映射列表，src/vfs/procfs.rs:475、489|两种 maps 输出格式都将文件偏移写成 00000000。用同一文件不同偏移的两段映射核对。|
|内存与 CPU，src/vfs/procfs.rs:819、847、902、919|MemAvailable 用空闲页加干净缓存估算，Buffers 固定零。cpuinfo 对每个逻辑 CPU 重用一份型号和厂商。stat 有用户、系统、空闲计时，但 nice、iowait、irq 等单独字段补零。|
|磁盘统计，src/vfs/procfs.rs:874|读写次数、扇区、时间取自块层，读写合并次数固定零。不能仅凭该字段判断是否发生合并。|
|显示模式，src/drm/nouveau/mod.rs:597|注册时构造一个已连接的 DisplayPort，刷新率 60 Hz，时序由宽高加固定偏移生成，毫米数按像素除四，EDID 为空。不能作为显示器实测参数。|
|系统监视器，user/apps/monitor/src/main.rs:120、168、220|CPU 曲线用 /proc/stat 差分，内存读取 meminfo。进程占用按每秒 100 tick 换算并截到 400%。内核在 src/vfs/procfs.rs:432 按 10 ms 换算，频率匹配。400% 是 UI 上限。|
|用户态 sleep，user/splibc/src/time.c:18|调用 nanosleep 时没有请求剩余时间，失败就返回最初请求的全部秒数。部分睡眠后被中断会高估剩余时间。|

## 容易误判的项目

- .config-default:73 启用显式命名的 Dummy 声卡，src/sound/dummy.rs:277、342 创建虚拟 PCM 和 MIDI 回环。枚举成功不代表物理声卡有输出。
- src/arch/riscv64/scheduler.rs:12 的 current_task_raw 返回零，但 src/sched/mod.rs:578 只在 x86_64 使用该快速路径，其他架构读取 CURRENT 数组。不能据此判断没有任务调度。
- user/store/src/backend.rs:1099 后的固定下载进度是测试输入。packages/store.in.json 是手工编写的商店目录。user/editor/src/app.rs:1216 明示示例文档。tools/build_desktop_rootfs.py:984 下载失败会记录警告并生成替代壁纸。这些均不计作运行统计造假。

## 后续 FUSE 实测线索

先区分挂载握手和大块读写。src/vfs/fuse.rs:2725 的内核自测直接调用 mount_from_options，不能证明 Linux 用户态守护进程的系统调用链可用。设备实现位于 1545，未覆盖向量写接口，默认实现见 src/vfs/inode.rs:349。src/syscall/mod.rs:1350 对字符设备只在总长度不超过 8192 字节时合并向量，超限后逐段写。src/vfs/fuse.rs:1412 要求当前缓冲区至少包含头声明的整帧。若守护进程分头和载荷两个向量发送 16 + 8192 字节，首段预计会得到 EINVAL。应在 Linux rootfs 中对比同样总长的单次 write 和 writev，并测试 8176 与 8177 字节载荷的边界。此推断不能证明挂载失败。另需区分通知类型，当前正 error 值会先被拒绝，能通过校验的 unique=0 消息直接返回长度。
