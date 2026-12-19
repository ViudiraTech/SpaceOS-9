/*
 *       user/test/clone_signal_aarch64.S
 *       AArch64 Linux ABI self-test:
 *         1. clone(SIGCHLD) + COW data page write fault + wait4
 *         2. rt_sigaction(SIGUSR1) without SA_RESTORER (kernel sigtramp) +
 *            kill + rt_sigreturn register preservation
 *         3. synchronous SIGSEGV fault delivery + ucontext PC skip recovery
 *         4. clone thread (CONFIG_CLONE_BACKWARDS: x3=tls, x4=child_tidptr) +
 *            CLONE_SETTLS + CLONE_CHILD_SETTID + CLONE_CHILD_CLEARTID
 *
 *       2026/12/13 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

.global _start
.text

_start:
    /* ---- Test 1: clone(SIGCHLD) + COW write fault + wait4 ---- */
    adrp x9, cow_var
    add x9, x9, :lo12:cow_var
    mov w10, #0x50
    strb w10, [x9]

    mov x0, #17             /* SIGCHLD */
    mov x1, #0              /* stack = 0 (inherit) */
    mov x2, #0              /* parent_tid */
    mov x3, #0              /* tls */
    mov x4, #0              /* child_tid */
    mov x8, #220            /* SYS_CLONE */
    svc #0
    cmp x0, #0
    b.lt fail
    b.eq .Lfork_child

    /* Parent: wait4(child, &wait_status, 0, 0) */
    adrp x1, wait_status
    add x1, x1, :lo12:wait_status
    mov x2, #0
    mov x3, #0
    mov x8, #260            /* SYS_WAIT4 */
    svc #0
    cmp x0, #0
    b.le fail

    adrp x9, wait_status
    add x9, x9, :lo12:wait_status
    ldr w10, [x9]
    cmp w10, #0x700         /* exited with 7 */
    b.ne fail

    /* Parent's copy of cow_var must still be 0x50 */
    adrp x9, cow_var
    add x9, x9, :lo12:cow_var
    ldrb w10, [x9]
    cmp w10, #0x50
    b.ne fail

    /* ---- Test 2: rt_sigaction(SIGUSR1) + kernel sigtramp + rt_sigreturn ---- */
    adrp x9, sigact_usr1
    add x9, x9, :lo12:sigact_usr1
    adrp x10, usr1_handler
    add x10, x10, :lo12:usr1_handler
    str x10, [x9, #0]       /* sa_handler */
    mov x10, #4             /* SA_SIGINFO (no SA_RESTORER -> kernel sigtramp) */
    str x10, [x9, #8]       /* sa_flags */
    str xzr, [x9, #16]      /* sa_restorer = 0 */
    str xzr, [x9, #24]      /* sa_mask = 0 */

    mov x0, #10             /* SIGUSR1 */
    mov x1, x9
    mov x2, #0
    mov x3, #8              /* sigsetsize */
    mov x8, #134            /* SYS_RT_SIGACTION */
    svc #0
    cmp x0, #0
    b.ne fail

    /* Load known values in callee-saved registers that handler will clobber */
    movz x19, #0x7788
    movk x19, #0x5566, lsl #16
    movk x19, #0x3344, lsl #32
    movk x19, #0x1122, lsl #48
    movz x20, #0x2211
    movk x20, #0x4433, lsl #16
    movk x20, #0x6655, lsl #32
    movk x20, #0x8877, lsl #48

    mov x8, #172            /* SYS_GETPID */
    svc #0
    mov x1, #10             /* SIGUSR1 */
    mov x8, #129            /* SYS_KILL */
    svc #0
    cmp x0, #0
    b.ne fail

    /* Verify handler ran AND rt_sigreturn restored x19/x20 */
    adrp x9, usr1_seen
    add x9, x9, :lo12:usr1_seen
    ldr w10, [x9]
    cmp w10, #1
    b.ne fail

    movz x11, #0x7788
    movk x11, #0x5566, lsl #16
    movk x11, #0x3344, lsl #32
    movk x11, #0x1122, lsl #48
    cmp x19, x11
    b.ne fail
    movz x11, #0x2211
    movk x11, #0x4433, lsl #16
    movk x11, #0x6655, lsl #32
    movk x11, #0x8877, lsl #48
    cmp x20, x11
    b.ne fail

    /* ---- Test 3: synchronous SIGSEGV fault delivery + ucontext PC skip ---- */
    adrp x9, sigact_segv
    add x9, x9, :lo12:sigact_segv
    adrp x10, segv_handler
    add x10, x10, :lo12:segv_handler
    str x10, [x9, #0]
    mov x10, #4             /* SA_SIGINFO */
    str x10, [x9, #8]
    str xzr, [x9, #16]
    str xzr, [x9, #24]

    mov x0, #11             /* SIGSEGV */
    mov x1, x9
    mov x2, #0
    mov x3, #8
    mov x8, #134            /* SYS_RT_SIGACTION */
    svc #0
    cmp x0, #0
    b.ne fail

    movz x9, #0x0000
    movk x9, #0x1ead, lsl #16
    ldr w10, [x9]           /* deliberate fault at 0xdead0000; handler skips +4 */

    adrp x9, segv_seen
    add x9, x9, :lo12:segv_seen
    ldr w10, [x9]
    cmp w10, #1
    b.ne fail

    /* ---- Test 4: clone thread + CONFIG_CLONE_BACKWARDS (x3=tls, x4=ctid) ---- */
    adrp x9, child_tid
    add x9, x9, :lo12:child_tid
    mov w10, #0x7fff
    str w10, [x9]

    /* flags = VM|FS|FILES|SIGHAND|THREAD|SETTLS|CHILD_CLEARTID|CHILD_SETTID = 0x01290f00 */
    movz x0, #0x0f00
    movk x0, #0x0129, lsl #16
    adrp x1, thread_stack_top
    add x1, x1, :lo12:thread_stack_top
    mov x2, #0              /* parent_tid */
    movz x3, #0xdef0        /* x3 = tls (CONFIG_CLONE_BACKWARDS) */
    movk x3, #0x9abc, lsl #16
    movk x3, #0x5678, lsl #32
    movk x3, #0x1234, lsl #48
    mov x4, x9              /* x4 = child_tidptr */
    mov x8, #220            /* SYS_CLONE */
    svc #0
    cmp x0, #0
    b.lt fail
    b.eq .Lthread_child

    /* Wait for thread_done == 1 && child_tid == 0 */
    mov x21, #0
.Lwait_thread:
    adrp x9, thread_done
    add x9, x9, :lo12:thread_done
    ldr w10, [x9]
    cbz w10, .Lwait_yield
    adrp x9, child_tid
    add x9, x9, :lo12:child_tid
    ldr w10, [x9]
    cbz w10, .Lall_ok
.Lwait_yield:
    add x21, x21, #1
    cmp x21, #5, lsl #12
    b.gt fail
    mov x8, #124            /* SYS_SCHED_YIELD */
    svc #0
    b .Lwait_thread

.Lall_ok:
    mov x0, #1
    adrp x1, ok_msg
    add x1, x1, :lo12:ok_msg
    mov x2, #29
    mov x8, #64             /* SYS_WRITE */
    svc #0

    mov x0, #42
    mov x8, #94             /* SYS_EXIT_GROUP */
    svc #0

.Lfork_child:
    adrp x9, cow_var
    add x9, x9, :lo12:cow_var
    mov w10, #0x43          /* trigger COW write fault */
    strb w10, [x9]
    ldrb w11, [x9]
    cmp w11, #0x43
    b.ne fail
    mov x0, #7
    mov x8, #94             /* SYS_EXIT_GROUP */
    svc #0

.Lthread_child:
    /* Verify CLONE_SETTLS set tpidr_el0 */
    mrs x9, tpidr_el0
    movz x10, #0xdef0
    movk x10, #0x9abc, lsl #16
    movk x10, #0x5678, lsl #32
    movk x10, #0x1234, lsl #48
    cmp x9, x10
    b.ne fail

    /* Verify CLONE_CHILD_SETTID wrote our tid */
    mov x8, #178            /* SYS_GETTID */
    svc #0
    adrp x9, child_tid
    add x9, x9, :lo12:child_tid
    ldr w10, [x9]
    cmp w0, w10
    b.ne fail

    adrp x9, thread_done
    add x9, x9, :lo12:thread_done
    mov w10, #1
    stlr w10, [x9]
    mov x0, #0
    mov x8, #93             /* SYS_EXIT (triggers CLONE_CHILD_CLEARTID) */
    svc #0

usr1_handler:
    /* x0 = sig, x1 = siginfo*, x2 = ucontext* */
    cmp x0, #10
    b.ne fail
    ldr w9, [x1, #0]        /* si_signo */
    cmp w9, #10
    b.ne fail
    adrp x9, usr1_seen
    add x9, x9, :lo12:usr1_seen
    mov w10, #1
    str w10, [x9]
    /* Deliberately clobber x19/x20 to prove rt_sigreturn restores them */
    mov x19, #0
    mov x20, #0
    ret

segv_handler:
    /* x0 = 11, x1 = siginfo*, x2 = ucontext* */
    cmp x0, #11
    b.ne fail
    movz x10, #0x0000
    movk x10, #0x1ead, lsl #16
    ldr x9, [x1, #16]       /* siginfo.si_addr */
    cmp x9, x10
    b.ne fail
    ldr x9, [x2, #176]      /* ucontext.uc_mcontext.fault_address */
    cmp x9, x10
    b.ne fail
    /* Advance ucontext.uc_mcontext.pc (offset 176 + 264 = 440) by 4 bytes */
    ldr x9, [x2, #440]
    add x9, x9, #4
    str x9, [x2, #440]
    adrp x9, segv_seen
    add x9, x9, :lo12:segv_seen
    mov w10, #1
    str w10, [x9]
    ret

fail:
    mov x0, #1
    adrp x1, fail_msg
    add x1, x1, :lo12:fail_msg
    mov x2, #13
    mov x8, #64
    svc #0
    mov x0, #1
    mov x8, #94
    svc #0

.data
.align 8
wait_status: .quad 0
sigact_usr1: .space 32
sigact_segv: .space 32
usr1_seen:   .word 0
segv_seen:   .word 0
thread_done: .word 0
child_tid:   .word 0
cow_var:     .byte 0
.align 4
ok_msg:      .ascii "aarch64 clone+cow+sig+tls ok\n"
fail_msg:    .ascii "aarch64 FAIL\n"

.bss
.align 16
thread_stack:
    .space 16384
thread_stack_top:
