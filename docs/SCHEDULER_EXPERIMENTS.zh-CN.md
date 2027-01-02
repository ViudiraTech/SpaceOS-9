# 调度对照与验收

通过启动命令行独立开启三条实验路径。未指定时沿用正常调度行为。单调时钟和 BOOTTIME 绝对睡眠直接使用请求时间，所有配置都包含这项正确性修复。

| 命令行 | 缺省值 | 行为 |
| --- | --- | --- |
| sched.early_timers | 1 | 在时间维护和轮询通知前分发已到期的睡眠任务 |
| sched.wake_request | 0 | 对符合条件的唤醒应用短 EEVDF 请求 |
| sched.low_latency | 0 | 重新读取到期时间，将调度层最短定时器间隔降至 1 µs，次核仅有一个任务时将无竞争记账间隔放宽至 16 ms。硬件驱动仍可限制最小间隔 |
| sched.groups | 0 | 每 CPU 逐级按 EEVDF 选择子树和组内任务，跨祖先检查 cpu.max。cpu.stat 增加 wait_usec |
| sched.rt | 0 | 允许 FIFO/RR 优先级 1–99。RR 量子 100 ms，每 CPU 每 1 s 最多给实时类 950 ms，按调度记账点执行 |

组权重决定兄弟子树竞争份额，直接任务集合按权重 100 参与竞争。CPU 时间、组内运行队列等待时间均向祖先累计。wait_usec 是各任务出队时的等待时长之和，可超过墙钟时间，不能当成 Linux PSI。实时任务计入 CPU 用量，独立于普通任务配额。应用需自行请求实时调度，权限取决于 CAP_SYS_NICE、目标所有者和 RLIMIT_RTPRIO。SCHED_DEADLINE 未开放。

启用 sched.rt 后，/proc/sys/kernel/sched_rt_period_us 和 sched_rt_runtime_us 控制每 CPU 的预算。周期须为正，运行时间须为正且不超过周期，或设为 -1 取消限流。设置在下一记账点生效。测试先确认默认值，然后将每 100 ms 的预算设为 50 ms，检查非法写入、普通任务进展和线程 CPU 时间，再恢复原值。另加 test.rt_default=1 可仅测默认预算。普通任务排队期间，SpaceOS 还累计实时类占用 CPU 的墙钟时间，包含期间的中断。两种计时任一达到预算即限流。这项本地策略为普通任务保留运行机会，线程 CPU 统计仍扣除硬中断时间。时钟中断延迟、跨 CPU 并发扣费和不可抢占区都可能导致预算超额。

## 调度路径与观测

- 实时类每 CPU 使用 99 个优先级对应的 FIFO 链和一个位图。选取最高优先级与队首出队为常数时间。抢占保留队首，主动让出和 RR 量子耗尽排到队尾。修改已排队实时任务的优先级可能需要沿原优先级链查找。
- 每个 cgroup 预先为每个 CPU 分配组调度记录，组调度关闭时不分配该组队列。内部节点按子树权重竞争，叶队列按任务 nice 和请求时间调度。组的配额耗尽后，受限叶队列进入按补充时刻排序的树。每次选取只访问候选路径和需要处理的限流、补充事件。
- CPU 0 承担时间与轮询维护。空闲次核等待第一个本地定时事件，无事件时关闭调度时钟。调度器将睡眠截止时间、实时预算、轮转和组配额纳入下一次定时。IRQ 出口若已需要抢占，负载均衡最多延后一次。迁移时遵守亲和性，空闲拉取可跳过锁竞争或任务固定的供给 CPU。未实现 Linux 全套 RT push/pull 机制。
- 通过 `/proc/pressure/{cpu,io,memory}` 及 cgroup v2 的 `cpu.pressure`、`io.pressure`、`memory.pressure` 读取 some、full、avg10、avg60、avg300、total。调度状态变更和读取时按 CPU 非空闲时长加权汇总，total 单位为微秒。系统级 CPU full 按 Linux 约定为零。I/O 覆盖标记为 I/O 等待的阻塞，内存覆盖可识别当前任务的页缓存回收。当前接口提供统计读取，尚不支持 Linux PSI 写触发器与 poll 通知。
- 启动参数 `sched_trace` 开启有界调度事件记录。具备 CAP_SYS_ADMIN 的进程可读 `/proc/sched_trace`。定时器迟到、运行队列等待、跨核唤醒与调度耗时分别记录。跟踪本身会改变延迟，跑基准时应关闭。

**TODO P2** 进一步验证并优化 SMT、共享缓存和 NUMA 拓扑决策。大规模多核、真实音频 xrun 和裸机最坏延迟仍需实测。

## 复现

使用相同内核，仅替换 ISO 的命令行。每个镜像保留以下引导参数。

```
console=ttyS0 root=/dev/nvme0n1 rootfstype=ext4 init=/init
```

在仓库根目录构建一次内核后，用 make iso ISO_NO_KERNEL=1 WITH_ROOTFS=0 和相应 CMDLINE 重打包。将每次生成的 ISO 分开保存。测试根盘由 tools/vfs_latency_qemu.sh 临时创建，宿主需能读取本 cgroup 的 /sys/fs/cgroup/cpu.stat。

四组均加 test.latency=1。baseline、timer-only、wake-only、both 对应 early_timers 和 wake_request 取值 00、10、01、11。

```sh
python3 tools/sched_matrix.py --rounds 4 --cpus 2 --images \
    baseline=00.iso timer-only=10.iso wake-only=01.iso both=11.iso > matrix.csv
```

功能镜像用 test.groups=1 sched.groups=1 或 test.rt=1 sched.rt=1。联合测试同时使用这两对参数并加 sched.low_latency=1。

```sh
CLASS_TESTS=GROUP_PASS bash tools/vfs_latency_qemu.sh groups.iso
CLASS_TESTS=RT_PASS bash tools/vfs_latency_qemu.sh rt.iso
CLASS_TESTS="GROUP_PASS RT_PASS" bash tools/vfs_latency_qemu.sh all.iso
```

独立性能镜像均加 test.latency=1。low 开启 sched.low_latency=1。bg 加 sched.groups=1 test.bg=1，把后台子进程放入权重 25、cpu.max 为 150000 100000 的组，在双核中最多使用 1.5 核。fifo 加 sched.rt=1 test.fifo=1，仅测量线程申请 FIFO 20。combined 合并三组。基准镜像不加这些参数。两套矩阵分别比较，避免混淆内核版本和工作进程启动同步的差异。

每种负载连续测 400 个 5 ms 绝对周期。mode 0–4 分别为空闲、三个计算进程、4 MiB 映射触页后解除映射、64 KiB 同步写和两计算加一内存一同步。missed 表示迟到至少一个周期。p50/p95/p99/max 单位为 µs。若目标已过期，睡眠会直接返回，activations 可小于 400。late_us、dispatch_us、schedule_us 是实际定时唤醒中从截止到 tick 采样、采样到开始唤醒、开始唤醒到调度选择的累计时间，末段不含上下文恢复与用户态返回。宿主 cpu.stat 增量取自收到 BEGIN 到 LAT 的窗口，涵盖同一 cgroup 的其他任务。批次数按负载类型累加。保持各镜像串行运行，轮换顺序，保留原始记录。

## 实现参考

- [Linux timerlat](https://docs.kernel.org/trace/timerlat-tracer.html) 和 [高分辨率定时器](https://docs.kernel.org/timers/highres.html)
- [Linux EEVDF](https://docs.kernel.org/scheduler/sched-eevdf.html) 与 [cgroup v2 CPU 控制器](https://docs.kernel.org/admin-guide/cgroup-v2.html#cpu)
- [Linux RT 调度类](https://github.com/torvalds/linux/blob/master/kernel/sched/rt.c) 与 [PipeWire RT 模块](https://docs.pipewire.org/page_module_rt.html)
- [Linux 分组调度](https://github.com/torvalds/linux/blob/v6.18/kernel/sched/fair.c)、[PSI](https://github.com/torvalds/linux/blob/v6.18/kernel/sched/psi.c) 和 [NO_HZ](https://docs.kernel.org/timers/no_hz.html)
