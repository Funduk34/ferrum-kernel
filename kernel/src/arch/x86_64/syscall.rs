use core::arch::global_asm;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch;
use crate::arch::x86_64::cpu;
use crate::arch::x86_64::gdt::{self, KERNEL_CODE_SELECTOR, USER_CODE_SELECTOR, USER_DATA_SELECTOR};
use crate::arch::x86_64::msr::{
    EFER_SCE, FMASK_AC, FMASK_DF, FMASK_IF, FMASK_NT, FMASK_TF, IA32_EFER, IA32_LSTAR, IA32_SFMASK,
    IA32_STAR, rdmsr, wrmsr,
};
use crate::drivers::SerialDevice;
use crate::drivers::serial::{COM1_PORT, Uart16550};
use crate::memory::vmm::OffsetPageTable;

pub const SYS_WRITE: u64 = 1;
pub const SYS_EXIT: u64 = 60;

const USER_ADDR_LIMIT: u64 = 0x0000_8000_0000_0000;
const MAX_WRITE_LEN: usize = 4096;
const SYSRET_BASE_SELECTOR: u64 = 0x10;
const USER_RFLAGS_MASK: u64 = 0x0020_0AD7;

static ACTIVE_HHDM_OFFSET: AtomicU64 = AtomicU64::new(0);

#[unsafe(no_mangle)]
static mut FERRUM_KERNEL_SYSCALL_RSP: u64 = 0;

#[unsafe(no_mangle)]
static mut FERRUM_USER_RSP_SAVE: u64 = 0;

#[unsafe(no_mangle)]
static mut FERRUM_KERNEL_RETURN_RSP: u64 = 0;

unsafe extern "C" {
    fn ferrum_syscall_entry();
    fn ferrum_enter_user(entry: u64, user_rsp: u64) -> u64;
    fn ferrum_exit_to_kernel(code: u64) -> !;
}

pub fn init(hhdm_offset: u64) {
    ACTIVE_HHDM_OFFSET.store(hhdm_offset, Ordering::Release);
    unsafe {
        FERRUM_KERNEL_SYSCALL_RSP = gdt::kernel_rsp0();

        let efer = rdmsr(IA32_EFER) | EFER_SCE;
        wrmsr(IA32_EFER, efer);

        let star = ((KERNEL_CODE_SELECTOR as u64) << 32) | (SYSRET_BASE_SELECTOR << 48);
        wrmsr(IA32_STAR, star);

        wrmsr(IA32_LSTAR, ferrum_syscall_entry as *const () as u64);
        wrmsr(
            IA32_SFMASK,
            FMASK_TF | FMASK_IF | FMASK_DF | FMASK_NT | FMASK_AC,
        );
    }
}

pub unsafe fn run_user(entry: u64, user_rsp: u64) -> u64 {
    let was_enabled = arch::interrupts_enabled();
    let code = unsafe { ferrum_enter_user(entry, user_rsp) };
    arch::restore_interrupts(was_enabled);
    code
}

pub fn abort_user(code: u64) -> ! {
    unsafe { ferrum_exit_to_kernel(code) }
}

extern "C" fn syscall_dispatch(num: u64, arg1: u64, arg2: u64) -> u64 {
    match num {
        SYS_WRITE => sys_write(arg1, arg2),
        SYS_EXIT => abort_user(arg1),
        _ => u64::MAX,
    }
}

fn sys_write(ptr: u64, len: u64) -> u64 {
    let len = len as usize;
    if len == 0 {
        return 0;
    }
    if len > MAX_WRITE_LEN {
        return u64::MAX;
    }
    let Some(end) = ptr.checked_add(len as u64) else {
        return u64::MAX;
    };
    if ptr >= USER_ADDR_LIMIT || end > USER_ADDR_LIMIT {
        return u64::MAX;
    }

    let hhdm_offset = ACTIVE_HHDM_OFFSET.load(Ordering::Acquire);
    let vmm = unsafe { OffsetPageTable::active(hhdm_offset) };
    if !vmm.is_user_range_readable(ptr, len) {
        return u64::MAX;
    }

    let mut serial = Uart16550::new(COM1_PORT);
    let mut chunk = [0u8; 128];
    let mut offset = 0usize;
    while offset < len {
        let count = (len - offset).min(chunk.len());
        unsafe {
            cpu::copy_from_user_unchecked(
                chunk.as_mut_ptr(),
                (ptr + offset as u64) as *const u8,
                count,
            );
        }
        for &byte in &chunk[..count] {
            if matches!(byte, 0x20..=0x7E | b'\n' | b'\r' | b'\t') {
                serial.write_byte(byte);
            }
        }
        offset += count;
    }
    len as u64
}

global_asm!(
    ".global ferrum_enter_user",
    "ferrum_enter_user:",
    "    push rbp",
    "    push rbx",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    mov [rip + FERRUM_KERNEL_RETURN_RSP], rsp",
    "    push {user_ds}",
    "    push rsi",
    "    push 0x202",
    "    push {user_cs}",
    "    push rdi",
    "    mov ax, {user_ds}",
    "    mov ds, ax",
    "    mov es, ax",
    "    xor rax, rax",
    "    xor rbx, rbx",
    "    xor rcx, rcx",
    "    xor rdx, rdx",
    "    xor rbp, rbp",
    "    xor rsi, rsi",
    "    xor rdi, rdi",
    "    xor r8, r8",
    "    xor r9, r9",
    "    xor r10, r10",
    "    xor r11, r11",
    "    xor r12, r12",
    "    xor r13, r13",
    "    xor r14, r14",
    "    xor r15, r15",
    "    iretq",
    ".global ferrum_exit_to_kernel",
    "ferrum_exit_to_kernel:",
    "    mov rax, rdi",
    "    mov rsp, [rip + FERRUM_KERNEL_RETURN_RSP]",
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop rbx",
    "    pop rbp",
    "    ret",
    ".global ferrum_syscall_entry",
    "ferrum_syscall_entry:",
    "    mov [rip + FERRUM_USER_RSP_SAVE], rsp",
    "    mov rsp, [rip + FERRUM_KERNEL_SYSCALL_RSP]",
    "    push qword ptr [rip + FERRUM_USER_RSP_SAVE]",
    "    push r11",
    "    push rcx",
    "    push rbp",
    "    push rbx",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    sub rsp, 8",
    "    mov rdx, rsi",
    "    mov rsi, rdi",
    "    mov rdi, rax",
    "    cld",
    "    call {dispatch}",
    "    add rsp, 8",
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop rbx",
    "    pop rbp",
    "    pop rcx",
    "    pop r11",
    "    mov r10, 0x00007fffffffffff",
    "    cmp rcx, r10",
    "    ja 2f",
    "    and r11, {rflags_mask}",
    "    or r11, 0x202",
    "    xor rdi, rdi",
    "    xor rsi, rsi",
    "    xor rdx, rdx",
    "    xor r8, r8",
    "    xor r9, r9",
    "    xor r10, r10",
    "    pop rsp",
    "    sysretq",
    "2:",
    "    mov rdi, 141",
    "    call ferrum_exit_to_kernel",
    user_ds = const USER_DATA_SELECTOR as u64,
    user_cs = const USER_CODE_SELECTOR as u64,
    rflags_mask = const USER_RFLAGS_MASK,
    dispatch = sym syscall_dispatch,
);
