/*
 *       src/arch/x86_64/copy_user_64.S
 *       Linux-style SMAP-guarded user copy, clear, strncpy, get/put and cmpxchg
 *
 *       2026/12/21 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

.section .text

.macro _ASM_EXTABLE_UA from, to
    .pushsection __ex_table, "a"
    .balign 4
    .long \from - .
    .long \to - .
    .long {ex_type_ua}
    .popsection
.endm

.macro UACCESS_BEGIN lbl
    cmp byte ptr gs:[{smap_off}], 0
    je \lbl
    stac
\lbl:
.endm

.macro UACCESS_END lbl
    cmp byte ptr gs:[{smap_off}], 0
    je \lbl
    clac
\lbl:
.endm

/*
 * size_t spacekernel_copy_user_generic(void *dst, const void *src, size_t len)
 * Returns the exact number of bytes NOT copied (0 = complete success).
 * Uses unrolled qword/dword/word/byte copies below 64 bytes and ERMS rep movsb
 * for larger transfers.
 */
.global spacekernel_copy_user_generic
spacekernel_copy_user_generic:
    test rdx, rdx
    jz .Lcu_zero
    UACCESS_BEGIN .Lcu_stac_done
    cmp rdx, 64
    jae .Lcu_rep
.Lcu_qword:
    cmp rdx, 8
    jb .Lcu_dword
.Lcu_q_load:
    mov rax, qword ptr [rsi]
.Lcu_q_store:
    mov qword ptr [rdi], rax
    add rsi, 8
    add rdi, 8
    sub rdx, 8
    jmp .Lcu_qword
.Lcu_dword:
    cmp rdx, 4
    jb .Lcu_word
.Lcu_d_load:
    mov eax, dword ptr [rsi]
.Lcu_d_store:
    mov dword ptr [rdi], eax
    add rsi, 4
    add rdi, 4
    sub rdx, 4
.Lcu_word:
    cmp rdx, 2
    jb .Lcu_byte
.Lcu_w_load:
    movzx eax, word ptr [rsi]
.Lcu_w_store:
    mov word ptr [rdi], ax
    add rsi, 2
    add rdi, 2
    sub rdx, 2
.Lcu_byte:
    test rdx, rdx
    jz .Lcu_done
.Lcu_b_load:
    mov al, byte ptr [rsi]
.Lcu_b_store:
    mov byte ptr [rdi], al
    dec rdx
.Lcu_done:
    UACCESS_END .Lcu_clac_done
    mov rax, rdx
    ret
.Lcu_rep:
    mov rcx, rdx
.Lcu_rep_insn:
    rep movsb
    mov rdx, rcx
    jmp .Lcu_done
.Lcu_rep_fault:
    mov rdx, rcx
.Lcu_fault:
    UACCESS_END .Lcu_fault_clac
    mov rax, rdx
    ret
.Lcu_zero:
    xor eax, eax
    ret
    _ASM_EXTABLE_UA .Lcu_q_load,  .Lcu_fault
    _ASM_EXTABLE_UA .Lcu_q_store, .Lcu_fault
    _ASM_EXTABLE_UA .Lcu_d_load,  .Lcu_fault
    _ASM_EXTABLE_UA .Lcu_d_store, .Lcu_fault
    _ASM_EXTABLE_UA .Lcu_w_load,  .Lcu_fault
    _ASM_EXTABLE_UA .Lcu_w_store, .Lcu_fault
    _ASM_EXTABLE_UA .Lcu_b_load,  .Lcu_fault
    _ASM_EXTABLE_UA .Lcu_b_store, .Lcu_fault
    _ASM_EXTABLE_UA .Lcu_rep_insn, .Lcu_rep_fault

/*
 * size_t spacekernel_clear_user_generic(void *dst, size_t len)
 * Returns exact number of bytes NOT cleared.
 */
.global spacekernel_clear_user_generic
spacekernel_clear_user_generic:
    test rsi, rsi
    jz .Lclr_zero
    xor eax, eax
    UACCESS_BEGIN .Lclr_stac_done
    cmp rsi, 64
    jae .Lclr_rep
.Lclr_qword:
    cmp rsi, 8
    jb .Lclr_dword
.Lclr_q_store:
    mov qword ptr [rdi], rax
    add rdi, 8
    sub rsi, 8
    jmp .Lclr_qword
.Lclr_dword:
    cmp rsi, 4
    jb .Lclr_word
.Lclr_d_store:
    mov dword ptr [rdi], eax
    add rdi, 4
    sub rsi, 4
.Lclr_word:
    cmp rsi, 2
    jb .Lclr_byte
.Lclr_w_store:
    mov word ptr [rdi], ax
    add rdi, 2
    sub rsi, 2
.Lclr_byte:
    test rsi, rsi
    jz .Lclr_done
.Lclr_b_store:
    mov byte ptr [rdi], al
    dec rsi
.Lclr_done:
    UACCESS_END .Lclr_clac_done
    mov rax, rsi
    ret
.Lclr_rep:
    mov rcx, rsi
.Lclr_rep_insn:
    rep stosb
    mov rsi, rcx
    jmp .Lclr_done
.Lclr_rep_fault:
    mov rsi, rcx
.Lclr_fault:
    UACCESS_END .Lclr_fault_clac
    mov rax, rsi
    ret
.Lclr_zero:
    xor eax, eax
    ret
    _ASM_EXTABLE_UA .Lclr_q_store, .Lclr_fault
    _ASM_EXTABLE_UA .Lclr_d_store, .Lclr_fault
    _ASM_EXTABLE_UA .Lclr_w_store, .Lclr_fault
    _ASM_EXTABLE_UA .Lclr_b_store, .Lclr_fault
    _ASM_EXTABLE_UA .Lclr_rep_insn, .Lclr_rep_fault

/*
 * isize spacekernel_strncpy_from_user_asm(u8 *dst, const u8 *src, usize limit)
 * Word-wide SWAR NUL scan bounded by both `limit` and 4096-byte page boundary.
 * Returns length excluding NUL, -1 on fault, -2 if limit reached without NUL.
 */
.global spacekernel_strncpy_from_user_asm
spacekernel_strncpy_from_user_asm:
    xor ecx, ecx
    mov r8, 0x0101010101010101
    mov r9, 0x8080808080808080
    UACCESS_BEGIN .Lstr_stac_done
.Lstr_loop:
    mov rax, rdx
    sub rax, rcx
    jbe .Lstr_toolong
    cmp rax, 8
    jb .Lstr_byte
    lea r10, [rsi + rcx]
    test r10b, 7
    jnz .Lstr_byte
    and r10d, 4095
    cmp r10d, 4088
    ja .Lstr_byte
.Lstr_q_load:
    mov rax, qword ptr [rsi + rcx]
    mov r10, rax
    sub r10, r8
    mov r11, rax
    not r11
    and r10, r11
    test r10, r9
    jnz .Lstr_byte
    mov qword ptr [rdi + rcx], rax
    add rcx, 8
    jmp .Lstr_loop
.Lstr_byte:
    cmp rcx, rdx
    jae .Lstr_toolong
.Lstr_b_load:
    mov al, byte ptr [rsi + rcx]
    mov byte ptr [rdi + rcx], al
    test al, al
    jz .Lstr_done
    inc rcx
    jmp .Lstr_loop
.Lstr_done:
    UACCESS_END .Lstr_done_clac
    mov rax, rcx
    ret
.Lstr_toolong:
    UACCESS_END .Lstr_tl_clac
    mov rax, -2
    ret
.Lstr_fault:
    UACCESS_END .Lstr_f_clac
    mov rax, -1
    ret
    _ASM_EXTABLE_UA .Lstr_q_load, .Lstr_fault
    _ASM_EXTABLE_UA .Lstr_b_load, .Lstr_fault

/* i32 spacekernel_get_user_u32(const u32 *src, u32 *out) -> 0 ok, -1 fault */
.global spacekernel_get_user_u32
spacekernel_get_user_u32:
    UACCESS_BEGIN .Lgu32_s
.Lgu32_insn:
    mov eax, dword ptr [rdi]
    UACCESS_END .Lgu32_e
    mov dword ptr [rsi], eax
    xor eax, eax
    ret
.Lgu32_fault:
    UACCESS_END .Lgu32_f
    mov eax, -1
    ret
    _ASM_EXTABLE_UA .Lgu32_insn, .Lgu32_fault

/* i32 spacekernel_put_user_u32(u32 *dst, u32 val) -> 0 ok, -1 fault */
.global spacekernel_put_user_u32
spacekernel_put_user_u32:
    UACCESS_BEGIN .Lpu32_s
.Lpu32_insn:
    mov dword ptr [rdi], esi
    UACCESS_END .Lpu32_e
    xor eax, eax
    ret
.Lpu32_fault:
    UACCESS_END .Lpu32_f
    mov eax, -1
    ret
    _ASM_EXTABLE_UA .Lpu32_insn, .Lpu32_fault

/* i32 spacekernel_get_user_u64(const u64 *src, u64 *out) -> 0 ok, -1 fault */
.global spacekernel_get_user_u64
spacekernel_get_user_u64:
    UACCESS_BEGIN .Lgu64_s
.Lgu64_insn:
    mov rax, qword ptr [rdi]
    UACCESS_END .Lgu64_e
    mov qword ptr [rsi], rax
    xor eax, eax
    ret
.Lgu64_fault:
    UACCESS_END .Lgu64_f
    mov eax, -1
    ret
    _ASM_EXTABLE_UA .Lgu64_insn, .Lgu64_fault

/* i32 spacekernel_put_user_u64(u64 *dst, u64 val) -> 0 ok, -1 fault */
.global spacekernel_put_user_u64
spacekernel_put_user_u64:
    UACCESS_BEGIN .Lpu64_s
.Lpu64_insn:
    mov qword ptr [rdi], rsi
    UACCESS_END .Lpu64_e
    xor eax, eax
    ret
.Lpu64_fault:
    UACCESS_END .Lpu64_f
    mov eax, -1
    ret
    _ASM_EXTABLE_UA .Lpu64_insn, .Lpu64_fault

/*
 * i32 spacekernel_futex_cmpxchg_u32(u32 *addr, u32 expected, u32 desired, u32 *actual_out)
 * Returns 0 on exchange, 1 on mismatch (actual_out written), -1 on fault.
 */
.global spacekernel_futex_cmpxchg_u32
spacekernel_futex_cmpxchg_u32:
    mov eax, esi
    UACCESS_BEGIN .Lfcmpx_s
.Lfcmpx_insn:
    lock cmpxchg dword ptr [rdi], edx
    setne r8b
    UACCESS_END .Lfcmpx_e
    mov dword ptr [rcx], eax
    movzx eax, r8b
    ret
.Lfcmpx_fault:
    UACCESS_END .Lfcmpx_f
    mov eax, -1
    ret
    _ASM_EXTABLE_UA .Lfcmpx_insn, .Lfcmpx_fault
