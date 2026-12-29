use core::arch::{asm, global_asm};
use core::fmt::Write;

use crate::arch::x86_64::halt_loop;
use crate::drivers::serial::{COM1_PORT, Uart16550};

const EXCEPTION_COUNT: usize = 32;
const BREAKPOINT_VECTOR: u64 = 3;
const PAGE_FAULT_VECTOR: u64 = 14;

#[repr(C)]
pub struct InterruptFrame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,
    pub vector: u64,
    pub error_code: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

unsafe extern "C" {
    static ferrum_isr_stub_table: [u64; EXCEPTION_COUNT];
}

pub fn exception_stub_table() -> &'static [u64; EXCEPTION_COUNT] {
    unsafe { &ferrum_isr_stub_table }
}

fn read_cr2() -> u64 {
    let value: u64;
    unsafe {
        asm!(
            "mov {out}, cr2",
            out = out(reg) value,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

fn exception_name(vector: u64) -> &'static str {
    match vector {
        0 => "Divide Error",
        1 => "Debug",
        2 => "Non-Maskable Interrupt",
        3 => "Breakpoint",
        4 => "Overflow",
        5 => "Bound Range Exceeded",
        6 => "Invalid Opcode",
        7 => "Device Not Available",
        8 => "Double Fault",
        9 => "Coprocessor Segment Overrun",
        10 => "Invalid TSS",
        11 => "Segment Not Present",
        12 => "Stack-Segment Fault",
        13 => "General Protection Fault",
        14 => "Page Fault",
        16 => "x87 Floating-Point Exception",
        17 => "Alignment Check",
        18 => "Machine Check",
        19 => "SIMD Floating-Point Exception",
        20 => "Virtualization Exception",
        21 => "Control Protection Exception",
        28 => "Hypervisor Injection Exception",
        29 => "VMM Communication Exception",
        30 => "Security Exception",
        _ => "Reserved Exception",
    }
}

extern "C" fn exception_handler(frame: &InterruptFrame) {
    let mut serial = Uart16550::new(COM1_PORT);
    let _ = writeln!(
        serial,
        "exception: {} (vector={}, error={:#x}, rip={:#x}, cs={:#x}, rflags={:#x}, rsp={:#x})",
        exception_name(frame.vector),
        frame.vector,
        frame.error_code,
        frame.rip,
        frame.cs,
        frame.rflags,
        frame.rsp,
    );

    if frame.vector == PAGE_FAULT_VECTOR {
        let _ = writeln!(serial, "cr2={:#x}", read_cr2());
    }

    if frame.vector == BREAKPOINT_VECTOR {
        return;
    }

    halt_loop();
}

global_asm!(
    ".macro FERRUM_ISR_NOERR num",
    ".global ferrum_isr_stub_\\num",
    "ferrum_isr_stub_\\num:",
    "    push 0",
    "    push \\num",
    "    jmp ferrum_isr_common",
    ".endm",
    ".macro FERRUM_ISR_ERR num",
    ".global ferrum_isr_stub_\\num",
    "ferrum_isr_stub_\\num:",
    "    push \\num",
    "    jmp ferrum_isr_common",
    ".endm",
    "FERRUM_ISR_NOERR 0",
    "FERRUM_ISR_NOERR 1",
    "FERRUM_ISR_NOERR 2",
    "FERRUM_ISR_NOERR 3",
    "FERRUM_ISR_NOERR 4",
    "FERRUM_ISR_NOERR 5",
    "FERRUM_ISR_NOERR 6",
    "FERRUM_ISR_NOERR 7",
    "FERRUM_ISR_ERR 8",
    "FERRUM_ISR_NOERR 9",
    "FERRUM_ISR_ERR 10",
    "FERRUM_ISR_ERR 11",
    "FERRUM_ISR_ERR 12",
    "FERRUM_ISR_ERR 13",
    "FERRUM_ISR_ERR 14",
    "FERRUM_ISR_NOERR 15",
    "FERRUM_ISR_NOERR 16",
    "FERRUM_ISR_ERR 17",
    "FERRUM_ISR_NOERR 18",
    "FERRUM_ISR_NOERR 19",
    "FERRUM_ISR_NOERR 20",
    "FERRUM_ISR_ERR 21",
    "FERRUM_ISR_NOERR 22",
    "FERRUM_ISR_NOERR 23",
    "FERRUM_ISR_NOERR 24",
    "FERRUM_ISR_NOERR 25",
    "FERRUM_ISR_NOERR 26",
    "FERRUM_ISR_NOERR 27",
    "FERRUM_ISR_NOERR 28",
    "FERRUM_ISR_ERR 29",
    "FERRUM_ISR_ERR 30",
    "FERRUM_ISR_NOERR 31",
    "ferrum_isr_common:",
    "    push rax",
    "    push rbx",
    "    push rcx",
    "    push rdx",
    "    push rsi",
    "    push rdi",
    "    push rbp",
    "    push r8",
    "    push r9",
    "    push r10",
    "    push r11",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    cld",
    "    mov rdi, rsp",
    "    call {handler}",
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop r11",
    "    pop r10",
    "    pop r9",
    "    pop r8",
    "    pop rbp",
    "    pop rdi",
    "    pop rsi",
    "    pop rdx",
    "    pop rcx",
    "    pop rbx",
    "    pop rax",
    "    add rsp, 16",
    "    iretq",
    ".section .rodata",
    ".align 8",
    ".global ferrum_isr_stub_table",
    "ferrum_isr_stub_table:",
    ".quad ferrum_isr_stub_0",
    ".quad ferrum_isr_stub_1",
    ".quad ferrum_isr_stub_2",
    ".quad ferrum_isr_stub_3",
    ".quad ferrum_isr_stub_4",
    ".quad ferrum_isr_stub_5",
    ".quad ferrum_isr_stub_6",
    ".quad ferrum_isr_stub_7",
    ".quad ferrum_isr_stub_8",
    ".quad ferrum_isr_stub_9",
    ".quad ferrum_isr_stub_10",
    ".quad ferrum_isr_stub_11",
    ".quad ferrum_isr_stub_12",
    ".quad ferrum_isr_stub_13",
    ".quad ferrum_isr_stub_14",
    ".quad ferrum_isr_stub_15",
    ".quad ferrum_isr_stub_16",
    ".quad ferrum_isr_stub_17",
    ".quad ferrum_isr_stub_18",
    ".quad ferrum_isr_stub_19",
    ".quad ferrum_isr_stub_20",
    ".quad ferrum_isr_stub_21",
    ".quad ferrum_isr_stub_22",
    ".quad ferrum_isr_stub_23",
    ".quad ferrum_isr_stub_24",
    ".quad ferrum_isr_stub_25",
    ".quad ferrum_isr_stub_26",
    ".quad ferrum_isr_stub_27",
    ".quad ferrum_isr_stub_28",
    ".quad ferrum_isr_stub_29",
    ".quad ferrum_isr_stub_30",
    ".quad ferrum_isr_stub_31",
    ".text",
    handler = sym exception_handler,
);

