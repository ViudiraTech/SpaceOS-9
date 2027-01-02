# SMP 与调度器

调度器负责决定每个 CPU 核心接下来运行哪个任务。SpaceKernel 采用 EEVDF，在任务之间分配 CPU 时间，并在多个核心之间分配工作。

## CPU 上线

`src/smp.rs` 统一管理 x86_64、AArch64、RISC-V 的上线流程，逻辑 CPU 编号是 Limine MP 列表中的索引，硬件 ID 单独保存。BSP 可以位于列表中的任意位置，不把 APIC ID、MPIDR 或 hart ID 当作数组下标。

BSP 先准备共享内核页表、各核异常设施、FPU 初始模板和运行队列。`MpInfo::bootstrap` 先写 `extra_argument`，再用 release 原子写发布 AP 入口。保留 Limine 的 `reserved` 字段及启动栈。

AP 在中断关闭时安装内核页表和本核异常设施，探测本核 CPU 能力，检查与 BSP 的能力、地址宽度和 FPU 保存区 ABI 是否兼容，再初始化本地中断控制器和定时器。全部成功后才以 release 发布 online。失败会报告阶段并停留在离线状态，BSP 的上线等待有超时。各核通过 BSP 的最后一道屏障后开始调度。

| 架构 | CPU 本地状态 | 异常设施 | 抢占定时器 | 重调度通知 |
| --- | --- | --- | --- | --- |
| x86_64 | GS 指向永久 CPU 索引 | 每核 GDT、TSS、IDT、IST 栈 | TSC deadline；否则按参考计数器校准 LAPIC one-shot | LAPIC IPI |
| AArch64 | TPIDR_EL1 指向 CPU 状态 | 每核异常栈、VBAR_EL1、EL1h 栈 | CNTV timer、PPI 27 | GICv2/v3 SGI |
| RISC-V | sscratch 指向 hart 状态 | 每核异常栈、stvec | SBI TIME timer | SBI IPI，支持 mask base |

AP 不重复初始化共享 I/O APIC、GIC distributor 或 PLIC 路由。启动栈和异常设施永久保留；普通任务栈在退出切换后回收。

## EEVDF

每核使用独立运行队列。虚拟时间是就绪实体、运行实体和延迟离队实体的加权平均 `V = sum(weight * vruntime) / sum(weight)`，包含当前任务。只有 `vruntime <= V` 的任务 eligible，从中选择最早虚拟 deadline。负数使用向下取整，避免 eligibility 在整数边界处失真。

默认时间片按 Linux 的对数规则计算，长度为 `700 µs × (1 + floor(log2(min(CPU 数, 8))))`。虚拟请求长度是 `slice_ns * 1024 / weight`，nice 权重采用完整 40 项表。实际执行时间按权重转换成虚拟执行时间，并保留除法余数。抢占和主动 yield 保留尚未完成的请求及 deadline；请求耗尽时续期。运行队列最小 vruntime 根据当前任务和就绪树共同推进。普通任务独占本核且没有待处理的唤醒、迁移或抢占时，`sched_yield` 在记账后可直接返回。若记账触发配额限流，仍会重新调度。

睡眠和迁移保存有界的 `V - vruntime`，新队列放置时按 `(W+w)/W` 补偿加入实体导致的虚拟时间偏移，同时保留剩余请求。短暂睡眠不会直接把负 lag 清零。负 lag 任务睡眠时，在源队列保留一个预分配的记账节点。该节点参与虚拟时间计算，不能执行或迁移。它在 EEVDF 选中时离队，提前唤醒会结算剩余负 lag。等待离队期间不会积累正 lag。定时器和等待队列仍持有实际任务节点。

当前任务在请求期内享有保护。唤醒的普通任务若时间片更短、具备资格，且虚拟截止时间更早或当前任务已失去资格，就能取消保护。随后按 EEVDF 选择任务。参见 Linux 6.15 的 [pick_eevdf、do_preempt_short 和 dequeue_entity](https://github.com/torvalds/linux/blob/v6.15/kernel/sched/fair.c)。

用户程序可通过 [sched_setattr 和 sched_getattr](https://github.com/torvalds/linux/blob/v6.15/kernel/sched/syscalls.c) 设置和读取公平调度的 `sched_runtime`。单位为纳秒，0 恢复默认值，非零请求限制在 100 µs 到 100 ms。兼容 48 和 56 字节结构。支持 OTHER、BATCH、IDLE。启用 `sched.rt=1` 后可使用 FIFO 和 RR。DEADLINE 和利用率钳制尚未开放。

就绪队列采用 2-3 左倾红黑树，完整实现旋转、颜色翻转、top-down 删除和黑高修复。每个子树维护最小 vruntime、加权和、总权重及节点数，eligible 选择、插入和删除均为 O(log n)。节点在创建任务时预先分配，调度、等待、睡眠及迁移复用同一节点，不在 IRQ 中分配树节点。

## 调度类

实时队列优先于公平队列。位图指向最高非空优先级，同级任务以 FIFO 顺序链接。任务被更高优先级抢占后保留在同级队首。RR 用尽时间片或主动让出时移至队尾。跨核唤醒会参考各核实时优先级、预算、亲和性及等待入队的唤醒数量。

启用 `sched.groups=1` 时，每个 CPU 上的每个组有自己的任务 EEVDF 队列和子树 EEVDF 队列。直接任务作为一个实体与子组竞争，选取沿获选子树逐级下降。只有可运行叶队列参与迁移候选搜索。限流叶队列按补充时刻单独排序。权重服务量在各 CPU 本地累计，配额由同一组各 CPU 共享。实现见 [classes.rs](../src/sched/classes.rs)，开关及限制见[调度对照与验收](SCHEDULER_EXPERIMENTS.zh-CN.md)。

## 调度定时器

同一 CPU 上有任务竞争时，调度器按当前任务剩余的实际时间片设置下一次检查，间隔限制在 50 微秒到 1 毫秒之间。切换任务时只允许提前已有的定时器，避免空闲时设置的长间隔延迟抢占，也不会推迟已登记的睡眠唤醒。无竞争时通常每 4 毫秒记账。低延迟模式下次核可将间隔放宽到 16 毫秒。实时预算、RR 量子和组配额均可要求提早检查。CPU 0 继续更新时间页和处理延后通知。其他 CPU 在空闲且没有本地定时任务或预算补充事件时关闭本地调度定时器。新工作通过 IPI 或空闲轮询唤醒 CPU，任务切入时重新编程定时器。CPU 0 也定期检查过载队列并通知停止计时的空闲 CPU。

x86_64 缺少 TSC deadline 时，内核根据每核校准的 LAPIC 频率，把距离目标时刻的微秒数向上换算成一次性倒计时。相关实现可对照 Linux 6.12 的 [hrtick_start_fair](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/fair.c) 和 [lapic_next_event](https://github.com/torvalds/linux/blob/v6.12/arch/x86/kernel/apic/apic.c)。

## 切换、等待与生命周期

锁顺序是 CPU 编号递增的运行队列锁 → 等待/定时队列锁 → 任务元数据锁。唤醒者先取出等待节点并释放等待锁，再与源运行队列同步，之后根据亲和性和负载选择目标 CPU。

上下文切换把源运行队列锁交给同一 CPU 上的新栈，在 `finish_switch` 中释放。其他核不能在旧栈指针、callee-saved 寄存器及 FPU 状态保存前迁移或唤醒该任务。切换中不保留普通的 IRQ 恢复 guard。任务的 context/FPU 存储是私有 `UnsafeCell`，访问受运行队列所有权约束；公开句柄只提供元数据快照。

抢占只在架构 IRQ 出口执行，控制器先完成 EOI/complete。AArch64 将 ELR_EL1、SPSR_EL1 保存在任务栈上的 IRQ frame 中；RISC-V 同样保留 sepc、sstatus。暂停在 IRQ 出口的任务恢复时使用自己的返回状态。

`WaitQueue::wait_until` 在等待锁保护下检查条件并登记任务；条件先发布，再调用 wake。FIFO 队列避免先入后出；wake-all 只唤醒调用时已存在的批次。`sleep_micros` 将任务放入按到期时间排序的树，CPU 可以执行其他任务。退出任务在另一栈上的切换收尾中释放资源，不留下永久持有任务的全局列表。

远端运行队列发生锁竞争时，唤醒方把任务放入目标 CPU 的待处理链表。首个任务触发 IPI，目标核按入队顺序处理整批任务。普通 futex 唤醒沿用 Linux 的异步语义。仅在调用方显式提供同步提示时才考虑直接交给唤醒方所在 CPU。

## 负载均衡与 API

PELT 的运行时间和可运行时间参与 UTIL_EST。一次执行结束进入睡眠时，利用率上升直接采纳新样本，下降按 1/4 权重平滑。受竞争限制的样本不下调估计。抢占和迁移不结束一次活动周期。各调度域在构建时分配统计缓冲区，周期均衡复用该缓冲区。

在所有 CPU 均提供有效性能等级的原生 Intel 混合架构机器上，按已启用的 HWP 最高性能等级归一化容量，最大值为 1024。其他机器按等容量处理。x86 通过确定性缓存枚举的共享范围划分末级缓存域。参见 [Intel P-state 的容量计算](https://github.com/torvalds/linux/blob/v6.15/drivers/cpufreq/intel_pstate.c) 和 [容量感知调度](https://docs.kernel.org/scheduler/sched-capacity.html)。

创建和唤醒优先选择亲和性允许的空闲 CPU，并在负载相近时考虑 SMT 核共享和包内缓存亲近性。实际探测到的拓扑生成 SMT/core、末级缓存和 system 调度域；未知拓扑仅使用 system 域。重复的域会合并。

空闲核最多尝试四个供给 CPU，跳过锁忙或仅有不可迁移任务的队列。周期拉取按核错开，默认 20 ms。迁移只处理就绪任务，检查亲和性，按 CPU 编号顺序 try-lock 两个队列，每次最多迁移 4 个任务、每次候选扫描最多 32 个节点。普通均衡避免迁移最近 2 ms 内执行过的任务；空闲核可忽略缓存热度。权重检查避免一次迁移把负载差反向放大。

```rust
let tid = sched::spawn(|| {
    // 拥有 Send + 'static 闭包，也支持普通 fn()。
    sched::sleep_micros(10_000);
}, 0)?;

let affinity = sched::CpuMask::empty().with_cpu(0).with_cpu(2);
sched::spawn_with_affinity(work, -5, affinity)?;
let snapshot = sched::current().unwrap().stats();
```

调度器运行内核线程和用户任务，并支持更新任务的 CPU 亲和性。CPU 在启动阶段上线。有关用户进程复制和信号的资料，见[进程与信号设计](PROCESS_SIGNAL_ABI.md)。

## 实测与排查

- `/proc/<pid>/schedstat` 依次给出实际运行时间、就绪等待时间（均为纳秒）和调入次数。线程数据通过 `/proc/<pid>/task/<tid>/schedstat` 查看。
- `/proc/<pid>/sched` 还列出迁移、唤醒次数及唤醒到运行的累计和最大延迟。底层时钟精度为微秒。
- 启动参数加入 `sched_trace` 后，具有初始用户命名空间 CAP_SYS_ADMIN 的进程可读取 `/proc/sched_trace`。每核保留最近 512 条记录，按核输出。列为启动后微秒、CPU、事件、内核任务号和参数。切换事件记录前一任务号，迁移和唤醒记录原 CPU，唤醒延迟和调度决策耗时使用纳秒。调度决策耗时不包含后续寄存器切换。文件头记录自旋锁等待和普通锁守卫关闭中断区间的峰值（纳秒），以及每 CPU 硬中断处理时间峰值（微秒）。不包含跨栈交接守卫的完整持锁时长。该文件是 SpaceOS 诊断接口。
- `/proc/pressure` 与 cgroup 压力文件的时间统计见 [pressure.rs](../src/sched/pressure.rs)。
- 在 Linux 或 SpaceOS rootfs 中编译并运行 `cc -O2 -static tools/sched_latency.c -o sched_latency && ./sched_latency`。程序也可放在临时 ext4 镜像中作为 `/init`，此时完成后关闭虚拟机。检查调度属性的版本兼容性，分别统计进程间 futex 往返、250 µs 睡眠耗时和相对 60 Hz 绝对截止时间的唤醒延迟，每组 240 次。60 Hz 测试分别在无额外负载和两个持续占用 CPU 的子进程下运行。比较时固定 CPU、虚拟机配置和编译选项，关闭跟踪并避免同时构建。视频流畅度须另测解码、合成和显示的实际丢帧。

## 统一验证

```sh
make test-sched-model  # 同一份算法代码的宿主机测试
make check            # 格式与三个目标的 all-features 检查
python3 tools/test_schedulers.py  # 三架构启动矩阵及 GICv3、Sv48 变体
```

`make test` 要求 CPU/FPU、内存/硬件、scheduler 和 `BOOT_OK` 标记，并要求在线 CPU 数等于 QEMU 配置。每个 ELF 都做普通内核代码 FP/SIMD 指令审计。统一测试日志和 JSON 汇总在 `build/sched-tests/`。

相同的内核测试包含随机红黑树操作及颜色/黑高/增广字段校验、加权 EEVDF 模型、真实 CPU 时间份额、本核真实定时器、无 yield 的硬件抢占、FIFO 和跨核唤醒竞态、定时阻塞、FP/SIMD/FPU 图像隔离、实际迁移、携带已保存 FPU 状态的跨核恢复，以及 64 任务/8192 次 yield 和退出回收。单核配置运行相同入口，跳过需要另一核的迁移部分。

## 算法与协议资料

- [Limine MP 协议](https://github.com/Limine-Bootloader/limine-protocol/blob/trunk/PROTOCOL.md#mp-multiprocessor-feature)：AP 发布、入口状态、保留字段。
- [Linux EEVDF 文档](https://docs.kernel.org/scheduler/sched-eevdf.html) 与 [fair.c](https://github.com/torvalds/linux/blob/master/kernel/sched/fair.c)：eligibility、加权虚拟时间、lag 放置推导。
- [Princeton / Sedgewick & Wayne 红黑树算法](https://algs4.cs.princeton.edu/33balanced/RedBlackBST.java.html)：LLRB 不变量及完整删除算法。
- [Linux 调度域文档](https://docs.kernel.org/scheduler/sched-domains.html)：拓扑域、负载拉取及运行队列锁顺序。
