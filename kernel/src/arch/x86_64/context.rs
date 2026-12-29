use core::arch::global_asm;

unsafe extern "C" {
    fn ferrum_switch_context(old_rsp: *mut u64, new_rsp: u64);
}

#[inline]
pub unsafe fn switch_context(old_rsp: *mut u64, new_rsp: u64) {
    unsafe {
        ferrum_switch_context(old_rsp, new_rsp);
    }
}

global_asm!(
    ".global ferrum_switch_context",
    "ferrum_switch_context:",
    "    push rbp",
    "    push rbx",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    mov [rdi], rsp",
    "    mov rsp, rsi",
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop rbx",
    "    pop rbp",
    "    ret",
);

