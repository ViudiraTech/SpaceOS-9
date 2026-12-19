/*
 *       user/test/clone_signal_riscv64.S
 *       RISC-V 64 Linux ABI self-test:
 *         1. clone(SIGCHLD) + COW store page fault + wait4
 *         2. rt_sigaction(SIGUSR1) (24-byte kernel layout without sa_restorer)
 *            + kernel sigtramp + kill + rt_sigreturn register preservation
 *         3. synchronous SIGSEGV fault delivery + ucontext PC skip recovery
 *         4. clone thread (CONFIG_CLONE_BACKWARDS: a3=tls, a4=child_tidptr) +
 *            CLONE_SETTLS (tp) + CLONE_CHILD_SETTID + CLONE_CHILD_CLEARTID
 *
 *       2026/12/13 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

.global _start
.text

_start:
    /* ---- Test 1: clone(SIGCHLD) + COW store page fault + wait4 ---- */
    lla t0, cow_var
    li t1, 0x50
    sb t1, 0(t0)

    li a0, 17               /* SIGCHLD */
    li a1, 0                /* stack = 0 */
    li a2, 0                /* parent_tid */
    li a3, 0                /* tls */
    li a4, 0                /* child_tid */
    li a7, 220              /* SYS_CLONE */
    ecall
    bltz a0, fail
    beqz a0, .Lfork_child

    /* Parent: wait4(child, &wait_status, 0, 0) */
    lla a1, wait_status
    li a2, 0
    li a3, 0
    li a7, 260              /* SYS_WAIT4 */
    ecall
    blez a0, fail

    lla t0, wait_status
    lw t1, 0(t0)
    li t2, 0x700
    bne t1, t2, fail

    /* Parent's copy of cow_var must still be 0x50 */
    lla t0, cow_var
    lbu t1, 0(t0)
    li t2, 0x50
    bne t1, t2, fail

    /* ---- Test 2: rt_sigaction(SIGUSR1) (24-byte RV64 kernel sigaction) ---- */
    lla t0, sigact_usr1
    lla t1, usr1_handler
    sd t1, 0(t0)            /* sa_handler */
    li t1, 4                /* SA_SIGINFO */
    sd t1, 8(t0)            /* sa_flags */
    sd zero, 16(t0)         /* sa_mask (offset 16 on RISC-V!) */

    li a0, 10               /* SIGUSR1 */
    mv a1, t0
    li a2, 0
    li a3, 8                /* sigsetsize */
    li a7, 134              /* SYS_RT_SIGACTION */
    ecall
    bnez a0, fail

    /* Populate s1/s2 with sentinels; handler will clobber them */
    lla t0, sentinel_a
    ld s1, 0(t0)
    lla t0, sentinel_b
    ld s2, 0(t0)

    li a7, 172              /* SYS_GETPID */
    ecall
    li a1, 10               /* SIGUSR1 */
    li a7, 129              /* SYS_KILL */
    ecall
    bnez a0, fail

    lla t0, usr1_seen
    lw t1, 0(t0)
    li t2, 1
    bne t1, t2, fail

    lla t0, sentinel_a
    ld t1, 0(t0)
    bne s1, t1, fail
    lla t0, sentinel_b
    ld t1, 0(t0)
    bne s2, t1, fail

    /* ---- Test 3: synchronous SIGSEGV fault delivery + ucontext PC skip ---- */
    lla t0, sigact_segv
    lla t1, segv_handler
    sd t1, 0(t0)
    li t1, 4                /* SA_SIGINFO */
    sd t1, 8(t0)
    sd zero, 16(t0)

    li a0, 11               /* SIGSEGV */
    mv a1, t0
    li a2, 0
    li a3, 8
    li a7, 134              /* SYS_RT_SIGACTION */
    ecall
    bnez a0, fail

    li t0, 0x1ead0000
    .option push
    .option norvc
    lw t1, 0(t0)            /* 4-byte load fault at 0x1ead0000; handler skips +4 */
    .option pop

    lla t0, segv_seen
    lw t1, 0(t0)
    li t2, 1
    bne t1, t2, fail

    /* ---- Test 4: clone thread + CONFIG_CLONE_BACKWARDS (a3=tls, a4=ctid) ---- */
    lla t0, child_tid
    li t1, 0x7fff
    sw t1, 0(t0)

    /* flags = VM|FS|FILES|SIGHAND|THREAD|SETTLS|CHILD_CLEARTID|CHILD_SETTID = 0x01290f00 */
    li a0, 0x01290f00
    lla a1, thread_stack_top
    li a2, 0                /* parent_tid */
    lla t1, tls_expected
    ld a3, 0(t1)            /* a3 = tls (CONFIG_CLONE_BACKWARDS) */
    mv a4, t0               /* a4 = child_tidptr */
    li a7, 220              /* SYS_CLONE */
    ecall
    bltz a0, fail
    beqz a0, .Lthread_child

    li s3, 0
.Lwait_thread:
    fence rw, rw
    lla t0, thread_done
    lw t1, 0(t0)
    beqz t1, .Lwait_yield
    lla t0, child_tid
    lw t1, 0(t0)
    beqz t1, .Lall_ok
.Lwait_yield:
    addi s3, s3, 1
    li t2, 20000
    bgt s3, t2, fail
    li a7, 124              /* SYS_SCHED_YIELD */
    ecall
    j .Lwait_thread

.Lall_ok:
    li a0, 1
    lla a1, ok_msg
    li a2, 29
    li a7, 64               /* SYS_WRITE */
    ecall

    li a0, 42
    li a7, 94               /* SYS_EXIT_GROUP */
    ecall

.Lfork_child:
    lla t0, cow_var
    li t1, 0x43
    sb t1, 0(t0)            /* trigger COW store page fault */
    lbu t2, 0(t0)
    bne t1, t2, fail
    li a0, 7
    li a7, 94               /* SYS_EXIT_GROUP */
    ecall

.Lthread_child:
    /* Verify CLONE_SETTLS set tp */
    lla t0, tls_expected
    ld t1, 0(t0)
    bne tp, t1, fail

    /* Verify CLONE_CHILD_SETTID wrote our tid */
    li a7, 178              /* SYS_GETTID */
    ecall
    lla t0, child_tid
    lw t1, 0(t0)
    bne a0, t1, fail

    fence rw, rw
    lla t0, thread_done
    li t1, 1
    sw t1, 0(t0)
    fence rw, rw
    li a0, 0
    li a7, 93               /* SYS_EXIT (triggers CLONE_CHILD_CLEARTID) */
    ecall

usr1_handler:
    /* a0 = sig, a1 = siginfo*, a2 = ucontext* */
    li t0, 10
    bne a0, t0, fail
    lw t1, 0(a1)            /* si_signo */
    bne t1, t0, fail
    lla t0, usr1_seen
    li t1, 1
    sw t1, 0(t0)
    /* Deliberately clobber s1/s2 to prove rt_sigreturn restores them */
    li s1, 0
    li s2, 0
    ret

segv_handler:
    /* a0 = 11, a1 = siginfo*, a2 = ucontext* */
    li t0, 11
    bne a0, t0, fail
    li t0, 0x1ead0000
    ld t1, 16(a1)           /* siginfo.si_addr */
    bne t1, t0, fail
    /* Advance ucontext.uc_mcontext.sc_regs.pc (offset 176) by 4 bytes */
    ld t1, 176(a2)
    addi t1, t1, 4
    sd t1, 176(a2)
    lla t0, segv_seen
    li t1, 1
    sw t1, 0(t0)
    ret

fail:
    li a0, 1
    lla a1, fail_msg
    li a2, 13
    li a7, 64
    ecall
    li a0, 1
    li a7, 94
    ecall

.data
.align 8
wait_status:  .quad 0
sentinel_a:   .quad 0x1122334455667788
sentinel_b:   .quad 0x8877665544332211
tls_expected: .quad 0x123456789abcdef0
sigact_usr1:  .space 24
sigact_segv:  .space 24
usr1_seen:    .word 0
segv_seen:    .word 0
thread_done:  .word 0
child_tid:    .word 0
cow_var:      .byte 0
.align 4
ok_msg:       .ascii "riscv64 clone+cow+sig+tls ok\n"
fail_msg:     .ascii "riscv64 FAIL\n"

.bss
.align 16
thread_stack:
    .space 16384
thread_stack_top:
