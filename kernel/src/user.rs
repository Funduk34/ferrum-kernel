use core::arch::global_asm;
use core::ptr;
use core::slice;

use crate::arch::x86_64::syscall;
use crate::memory::{FrameAllocator, PAGE_SIZE, PageFlags, PageMapper, VirtAddr};

const USER_CODE_BASE: u64 = 0x0000_0000_0040_0000;
const USER_STACK_BASE: u64 = 0x0000_0000_0080_0000;

unsafe extern "C" {
    static ferrum_user_prog_start: u8;
    static ferrum_user_prog_end: u8;
    static ferrum_user_fault_start: u8;
    static ferrum_user_fault_end: u8;
}

fn run_raw_user_program(
    start: *const u8,
    end: *const u8,
    vmm: &mut impl PageMapper,
    pmm: &mut impl FrameAllocator,
    hhdm_offset: u64,
) -> u64 {
    let prog_len = (end as usize) - (start as usize);
    assert!(prog_len > 0 && prog_len <= PAGE_SIZE as usize);

    let code_frame = pmm.alloc_frame().expect("alloc user code frame failed");
    let stack_frame = pmm.alloc_frame().expect("alloc user stack frame failed");

    unsafe {
        let code_dst = (code_frame.start_address().as_u64() + hhdm_offset) as *mut u8;
        ptr::write_bytes(code_dst, 0, PAGE_SIZE as usize);
        let prog_bytes = slice::from_raw_parts(start, prog_len);
        ptr::copy_nonoverlapping(prog_bytes.as_ptr(), code_dst, prog_len);

        let stack_dst = (stack_frame.start_address().as_u64() + hhdm_offset) as *mut u8;
        ptr::write_bytes(stack_dst, 0, PAGE_SIZE as usize);
    }

    let code_flags = PageFlags::PRESENT | PageFlags::USER;
    let stack_flags =
        PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER | PageFlags::NO_EXECUTE;

    let code_virt = VirtAddr::new(USER_CODE_BASE);
    let stack_virt = VirtAddr::new(USER_STACK_BASE);

    vmm.map_page(code_virt, code_frame, code_flags, pmm)
        .expect("map user code failed");
    vmm.map_page(stack_virt, stack_frame, stack_flags, pmm)
        .expect("map user stack failed");

    let exit_code = unsafe { syscall::run_user(USER_CODE_BASE, USER_STACK_BASE + PAGE_SIZE) };

    let unmapped_code = vmm.unmap_page(code_virt).expect("unmap user code failed");
    let unmapped_stack = vmm.unmap_page(stack_virt).expect("unmap user stack failed");
    pmm.dealloc_frame(unmapped_code);
    pmm.dealloc_frame(unmapped_stack);

    exit_code
}

pub fn run_ring3_self_test(
    vmm: &mut impl PageMapper,
    pmm: &mut impl FrameAllocator,
    hhdm_offset: u64,
) -> u64 {
    run_raw_user_program(
        &raw const ferrum_user_prog_start,
        &raw const ferrum_user_prog_end,
        vmm,
        pmm,
        hhdm_offset,
    )
}

pub fn run_ring3_fault_test(
    vmm: &mut impl PageMapper,
    pmm: &mut impl FrameAllocator,
    hhdm_offset: u64,
) -> u64 {
    run_raw_user_program(
        &raw const ferrum_user_fault_start,
        &raw const ferrum_user_fault_end,
        vmm,
        pmm,
        hhdm_offset,
    )
}

global_asm!(
    ".section .rodata",
    ".global ferrum_user_prog_start",
    "ferrum_user_prog_start:",
    "    mov eax, 1",
    "    lea rdi, [rip + ferrum_user_msg]",
    "    mov esi, 18",
    "    syscall",
    "    cmp rax, 18",
    "    jne 1f",
    "    mov eax, 1",
    "    mov rdi, 0xffffffff80000000",
    "    mov esi, 16",
    "    syscall",
    "    cmp rax, -1",
    "    jne 1f",
    "    mov eax, 1",
    "    mov rdi, 0x0000000000500000",
    "    mov esi, 16",
    "    syscall",
    "    cmp rax, -1",
    "    jne 1f",
    "    mov eax, 60",
    "    mov edi, 42",
    "    syscall",
    "1:",
    "    mov eax, 60",
    "    mov edi, 1",
    "    syscall",
    "ferrum_user_msg:",
    ".ascii \"hello from ring 3\\n\"",
    ".global ferrum_user_prog_end",
    "ferrum_user_prog_end:",
    ".global ferrum_user_fault_start",
    "ferrum_user_fault_start:",
    "    mov rax, 0xffffffff80000000",
    "    mov rax, qword ptr [rax]",
    "    mov eax, 60",
    "    mov edi, 99",
    "    syscall",
    ".global ferrum_user_fault_end",
    "ferrum_user_fault_end:",
    ".text",
);
