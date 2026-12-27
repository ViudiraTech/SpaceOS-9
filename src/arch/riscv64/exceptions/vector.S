/*
 *
 *       src/arch/riscv64/exceptions/vector.S
 *       RISC-V integer-register exception and interrupt vectors
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

    .section .text.spacekernel_traps, "ax"
    .balign 4
    .global __spacekernel_riscv64_trap
__spacekernel_riscv64_trap:
    // 1. Swap sp and sscratch: sp = HartState*, sscratch = incoming sp
    csrrw sp, sscratch, sp

    // 2. Save scratch registers into HartState
    sd t0, 24(sp)
    sd t1, 32(sp)

    // 3. Check sstatus.SPP (bit 8): 0 if from U-mode, 1 if from S-mode
    csrr t0, sstatus
    andi t0, t0, 0x100
    bnez t0, .Ltrap_from_kernel

    // === Trap from User Mode ===
    // Retrieve incoming user sp from sscratch
    csrr t0, sscratch
    sd t0, 8(sp)        // HartState.user_sp = user_sp

    // Load task's kernel stack top from HartState.kernel_stack (offset 0)
    ld t1, 0(sp)

    // Restore sscratch to point to HartState
    csrw sscratch, sp

    // Switch to task kernel stack
    mv sp, t1
    // Allocate 272-byte trap frame (16-byte aligned)
    addi sp, sp, -272

    // Save user sp at offset 256
    sd t0, 256(sp)
    j .Lsave_trap_context

.Ltrap_from_kernel:
    // Retrieve incoming kernel sp from sscratch
    csrr t0, sscratch
    // Restore sscratch to point to HartState
    csrw sscratch, sp

    // A store that faulted close to sp hit the guard page below the stack.
    // Saving the frame there would fault again, forever.
    csrr t1, scause
    addi t1, t1, -15
    bnez t1, .Lstack_ok
    csrr t1, stval
    sub t1, t1, t0
    addi t1, t1, 2047
    addi t1, t1, 1
    srli t1, t1, 12
    beqz t1, .Lstack_overflow
.Lstack_ok:
    // sp is back to incoming kernel sp
    mv sp, t0
    // Allocate 272-byte trap frame
    addi sp, sp, -272
    // Mark user sp as 0
    sd zero, 256(sp)
    j .Lsave_trap_context

.Lstack_overflow:
    ld sp, 40(sp)
    addi sp, sp, -272
    // Tells the exception branch that this is the emergency stack.
    sd t0, 256(sp)

.Lsave_trap_context:
    sd ra, 0(sp)
    // Restore original t0 and t1 from HartState and store into trap frame
    csrr t0, sscratch
    ld t1, 24(t0)
    sd t1, 8(sp)
    ld t1, 32(t0)
    sd t1, 16(sp)

    sd t2, 24(sp)
    sd a0, 32(sp)
    sd a1, 40(sp)
    sd a2, 48(sp)
    sd a3, 56(sp)
    sd a4, 64(sp)
    sd a5, 72(sp)
    sd a6, 80(sp)
    sd a7, 88(sp)
    sd t3, 96(sp)
    sd t4, 104(sp)
    sd t5, 112(sp)
    sd t6, 120(sp)
    sd s0, 128(sp)
    sd s1, 136(sp)
    sd s2, 144(sp)
    sd s3, 152(sp)
    sd s4, 160(sp)
    sd s5, 168(sp)
    sd s6, 176(sp)
    sd s7, 184(sp)
    sd s8, 192(sp)
    sd s9, 200(sp)
    sd s10, 208(sp)
    sd s11, 216(sp)
    sd gp, 224(sp)
    sd tp, 232(sp)
    csrr t0, sepc
    sd t0, 240(sp)
    csrr t1, sstatus
    sd t1, 248(sp)

    csrr a0, scause
    bltz a0, 1f

    // Check for scause == 8 (Environment call from U-mode)
    li t0, 8
    bne a0, t0, 3f

    // 1. Advance sepc past the 4-byte ecall
    ld t0, 240(sp)
    addi t0, t0, 4
    sd t0, 240(sp)

    // 2. Invoke syscall dispatcher with live &mut TrapFrame in a0
    mv a0, sp
    call spacekernel_syscall_c
    j 4f

3:
    // Check if the exception came from U-mode (sstatus.SPP == 0).
    // User faults stay on this task's kernel stack so resolved page faults
    // and delivered signals can return via `4:` / sret.
    ld t0, 248(sp)
    andi t0, t0, 0x100
    bnez t0, .Lkernel_exception
    mv a0, sp
    call spacekernel_riscv64_user_exception
    j 4f

.Lkernel_exception:
    // No way back from here: report on the emergency stack of this hart, so
    // that the one with the error stays as it is.
    csrr t0, sscratch
    beqz t0, 2f
    mv a0, sp
    ld t1, 256(sp)
    bnez t1, 5f
    addi t1, sp, 272
    sd t1, 256(sp)
    ld sp, 40(t0)
5:
    call spacekernel_riscv64_exception
2:
    wfi
    j 2b

1:
    // Interrupt branch: a0 = scause, a1 = &mut TrapFrame
    mv a1, sp
    call spacekernel_riscv64_irq

4:
    ld t0, 240(sp)
    csrw sepc, t0
    ld t1, 248(sp)
    li t2, 0x6000
    and t0, t1, t2
    xor t1, t1, t0
    csrr t0, sstatus
    and t0, t0, t2
    or t1, t1, t0
    csrw sstatus, t1

    // Check if returning to user mode (sstatus.SPP == 0) or kernel mode
    andi t1, t1, 0x100
    bnez t1, .Lret_to_kernel

    // === Return to User Mode ===
    // 1. Get user_sp from trap frame offset 256
    ld t0, 256(sp)
    // 2. Store user_sp into HartState.user_sp (offset 8)
    csrr t1, sscratch
    sd t0, 8(t1)

    // 3. Stash original t0 and t1 from trap frame into HartState scratch slots
    ld t0, 8(sp)
    sd t0, 24(t1)
    ld t0, 16(sp)
    sd t0, 32(t1)

    // 4. Restore general registers
    ld ra, 0(sp)
    ld t2, 24(sp)
    ld a0, 32(sp)
    ld a1, 40(sp)
    ld a2, 48(sp)
    ld a3, 56(sp)
    ld a4, 64(sp)
    ld a5, 72(sp)
    ld a6, 80(sp)
    ld a7, 88(sp)
    ld t3, 96(sp)
    ld t4, 104(sp)
    ld t5, 112(sp)
    ld t6, 120(sp)
    ld s0, 128(sp)
    ld s1, 136(sp)
    ld s2, 144(sp)
    ld s3, 152(sp)
    ld s4, 160(sp)
    ld s5, 168(sp)
    ld s6, 176(sp)
    ld s7, 184(sp)
    ld s8, 192(sp)
    ld s9, 200(sp)
    ld s10, 208(sp)
    ld s11, 216(sp)
    ld gp, 224(sp)
    ld tp, 232(sp)

    // 5. Point sp to HartState
    csrr sp, sscratch
    // 6. Restore t0 and t1 from HartState scratch
    ld t0, 24(sp)
    ld t1, 32(sp)
    // 7. Load user_sp from HartState.user_sp (offset 8)
    ld sp, 8(sp)
    // 8. Return to user mode!
    sret

.Lret_to_kernel:
    // === Return to Kernel Mode ===
    ld ra, 0(sp)
    ld t0, 8(sp)
    ld t1, 16(sp)
    ld t2, 24(sp)
    ld a0, 32(sp)
    ld a1, 40(sp)
    ld a2, 48(sp)
    ld a3, 56(sp)
    ld a4, 64(sp)
    ld a5, 72(sp)
    ld a6, 80(sp)
    ld a7, 88(sp)
    ld t3, 96(sp)
    ld t4, 104(sp)
    ld t5, 112(sp)
    ld t6, 120(sp)
    ld s0, 128(sp)
    ld s1, 136(sp)
    ld s2, 144(sp)
    ld s3, 152(sp)
    ld s4, 160(sp)
    ld s5, 168(sp)
    ld s6, 176(sp)
    ld s7, 184(sp)
    ld s8, 192(sp)
    ld s9, 200(sp)
    ld s10, 208(sp)
    ld s11, 216(sp)
    ld gp, 224(sp)
    ld tp, 232(sp)
    addi sp, sp, 272
    sret
