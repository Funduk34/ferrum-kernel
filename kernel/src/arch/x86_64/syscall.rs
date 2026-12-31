use core::arch::{asm, global_asm};
use core::mem::{MaybeUninit, size_of};
use core::sync::atomic::{AtomicU64, Ordering};

use crate::abi::{
    DamageRect, FbInfo, InputEvent, MAX_WRITE_LEN, PixelFormat, SYS_EXIT, SYS_FB_INFO,
    SYS_FB_PRESENT, SYS_POLL_EVENT, SYS_POWEROFF, SYS_TICKS, SYS_WRITE, SYS_YIELD, USER_ADDR_LIMIT,
};
use crate::arch;
use crate::arch::x86_64::cpu;
use crate::arch::x86_64::gdt::{self, KERNEL_CODE_SELECTOR, USER_CODE_SELECTOR, USER_DATA_SELECTOR};
use crate::arch::x86_64::msr::{
    EFER_SCE, FMASK_AC, FMASK_DF, FMASK_IF, FMASK_NT, FMASK_TF, IA32_EFER, IA32_LSTAR, IA32_SFMASK,
    IA32_STAR, rdmsr, wrmsr,
};
use crate::arch::x86_64::pit;
use crate::arch::x86_64::port::outw;
use crate::drivers::SerialDevice;
use crate::drivers::input;
use crate::drivers::serial::{COM1_PORT, Uart16550};
use crate::memory::vmm::OffsetPageTable;
use crate::sync::SpinLock;

const SYSRET_BASE_SELECTOR: u64 = 0x10;
const USER_RFLAGS_MASK: u64 = 0x0020_0AD7;
const PRESENT_CHUNK_PIXELS: usize = 1024;

#[derive(Clone, Copy)]
pub struct FbTarget {
    pub addr: usize,
    pub width: u32,
    pub height: u32,
    pub pitch_bytes: u32,
    pub red_shift: u8,
    pub green_shift: u8,
    pub blue_shift: u8,
    pub format: PixelFormat,
}

static ACTIVE_HHDM_OFFSET: AtomicU64 = AtomicU64::new(0);
static FB_TARGET: SpinLock<Option<FbTarget>> = SpinLock::new(None);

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

pub fn init(hhdm_offset: u64, fb_target: Option<FbTarget>) {
    ACTIVE_HHDM_OFFSET.store(hhdm_offset, Ordering::Release);
    *FB_TARGET.lock() = fb_target;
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

extern "C" fn syscall_dispatch(num: u64, arg1: u64, arg2: u64, arg3: u64, _arg4: u64) -> u64 {
    match num {
        SYS_WRITE => sys_write(arg1, arg2),
        SYS_YIELD => sys_yield(),
        SYS_EXIT => abort_user(arg1),
        SYS_TICKS => pit::ticks(),
        SYS_FB_INFO => sys_fb_info(arg1),
        SYS_FB_PRESENT => sys_fb_present(arg1, arg2, arg3),
        SYS_POLL_EVENT => sys_poll_event(arg1),
        SYS_POWEROFF => sys_poweroff(),
        _ => u64::MAX,
    }
}

fn validate_user_read(ptr: u64, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    let Some(end) = ptr.checked_add(len as u64) else {
        return false;
    };
    if ptr >= USER_ADDR_LIMIT || end > USER_ADDR_LIMIT {
        return false;
    }
    let hhdm_offset = ACTIVE_HHDM_OFFSET.load(Ordering::Acquire);
    let vmm = unsafe { OffsetPageTable::active(hhdm_offset) };
    vmm.is_user_range_readable(ptr, len)
}

fn validate_user_write(ptr: u64, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    let Some(end) = ptr.checked_add(len as u64) else {
        return false;
    };
    if ptr >= USER_ADDR_LIMIT || end > USER_ADDR_LIMIT {
        return false;
    }
    let hhdm_offset = ACTIVE_HHDM_OFFSET.load(Ordering::Acquire);
    let vmm = unsafe { OffsetPageTable::active(hhdm_offset) };
    vmm.is_user_range_writable(ptr, len)
}

fn sys_poweroff() -> ! {
    arch::disable_interrupts();
    unsafe {
        outw(0x604, 0x2000);
        outw(0xB004, 0x2000);
    }
    arch::halt_loop();
}

fn sys_yield() -> u64 {
    unsafe {
        asm!("sti", "hlt", "cli", options(nomem, nostack));
    }
    0
}

fn sys_write(ptr: u64, len: u64) -> u64 {
    let len = len as usize;
    if len == 0 {
        return 0;
    }
    if len > MAX_WRITE_LEN {
        return u64::MAX;
    }
    if !validate_user_read(ptr, len) {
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

fn sys_fb_info(info_ptr: u64) -> u64 {
    let Some(target) = *FB_TARGET.lock() else {
        return u64::MAX;
    };
    let size = size_of::<FbInfo>();
    if !validate_user_write(info_ptr, size) {
        return u64::MAX;
    }
    let info = FbInfo {
        width: target.width,
        height: target.height,
        stride_bytes: target.pitch_bytes,
        format: target.format,
    };
    let src = (&raw const info) as *const u8;
    unsafe {
        cpu::copy_to_user_unchecked(info_ptr as *mut u8, src, size);
    }
    0
}

fn sys_fb_present(src_ptr: u64, stride_pixels: u64, rect_ptr: u64) -> u64 {
    let Some(target) = *FB_TARGET.lock() else {
        return u64::MAX;
    };

    let rect_size = size_of::<DamageRect>();
    if !validate_user_read(rect_ptr, rect_size) {
        return u64::MAX;
    }

    let mut rect_buf = MaybeUninit::<DamageRect>::uninit();
    unsafe {
        cpu::copy_from_user_unchecked(
            rect_buf.as_mut_ptr() as *mut u8,
            rect_ptr as *const u8,
            rect_size,
        );
    }
    let rect = unsafe { rect_buf.assume_init() };
    if rect.width == 0 || rect.height == 0 {
        return 0;
    }

    let Some(rect_x_end) = rect.x.checked_add(rect.width) else {
        return u64::MAX;
    };
    let Some(rect_y_end) = rect.y.checked_add(rect.height) else {
        return u64::MAX;
    };
    if rect_x_end > target.width || rect_y_end > target.height {
        return u64::MAX;
    }

    let stride_px = stride_pixels as usize;
    if stride_px < rect_x_end as usize {
        return u64::MAX;
    }
    let Some(row_bytes) = (rect.width as usize).checked_mul(4) else {
        return u64::MAX;
    };

    if rect.x == 0 && rect.width as usize == stride_px {
        let Some(start_off) = (rect.y as usize)
            .checked_mul(stride_px)
            .and_then(|v| v.checked_mul(4))
        else {
            return u64::MAX;
        };
        let Some(total_bytes) = (rect.height as usize).checked_mul(row_bytes) else {
            return u64::MAX;
        };
        let Some(start_ptr) = src_ptr.checked_add(start_off as u64) else {
            return u64::MAX;
        };
        if !validate_user_read(start_ptr, total_bytes) {
            return u64::MAX;
        }
    } else {
        let mut row_src_ptrs_valid = true;
        for row in 0..rect.height {
            let Some(src_y) = rect.y.checked_add(row) else {
                row_src_ptrs_valid = false;
                break;
            };
            let Some(pixel_index) = (src_y as usize)
                .checked_mul(stride_px)
                .and_then(|base| base.checked_add(rect.x as usize))
            else {
                row_src_ptrs_valid = false;
                break;
            };
            let Some(byte_offset) = pixel_index.checked_mul(4) else {
                row_src_ptrs_valid = false;
                break;
            };
            let Some(row_ptr) = src_ptr.checked_add(byte_offset as u64) else {
                row_src_ptrs_valid = false;
                break;
            };
            if !validate_user_read(row_ptr, row_bytes) {
                row_src_ptrs_valid = false;
                break;
            }
        }
        if !row_src_ptrs_valid {
            return u64::MAX;
        }
    }

    let native_xrgb = target.red_shift == 16 && target.green_shift == 8 && target.blue_shift == 0;
    let mut chunk = [0u32; PRESENT_CHUNK_PIXELS];
    let fb_base = target.addr as *mut u8;
    let fb_pitch = target.pitch_bytes as usize;

    for row in 0..rect.height {
        let src_y = (rect.y + row) as usize;
        let dst_y = src_y;
        let mut col = 0usize;
        let width = rect.width as usize;

        while col < width {
            let count = (width - col).min(PRESENT_CHUNK_PIXELS);
            let src_off = (src_y * stride_px + rect.x as usize + col) * 4;
            let dst_off = dst_y * fb_pitch + (rect.x as usize + col) * 4;

            unsafe {
                cpu::copy_from_user_unchecked(
                    chunk.as_mut_ptr() as *mut u8,
                    (src_ptr + src_off as u64) as *const u8,
                    count * 4,
                );
                let dst_ptr = fb_base.add(dst_off) as *mut u32;
                if native_xrgb {
                    let mut i = 0usize;
                    if (dst_ptr as usize) & 7 != 0 && i < count {
                        dst_ptr.add(i).write_volatile(chunk[i]);
                        i += 1;
                    }
                    let pairs = (count - i) / 2;
                    let dst64 = dst_ptr.add(i) as *mut u64;
                    for p in 0..pairs {
                        let lo = chunk[i + p * 2] as u64;
                        let hi = chunk[i + p * 2 + 1] as u64;
                        dst64.add(p).write_volatile(lo | (hi << 32));
                    }
                    let tail = i + pairs * 2;
                    if tail < count {
                        dst_ptr.add(tail).write_volatile(chunk[tail]);
                    }
                } else {
                    for (i, &pixel) in chunk[..count].iter().enumerate() {
                        let r = (pixel >> 16) & 0xFF;
                        let g = (pixel >> 8) & 0xFF;
                        let b = pixel & 0xFF;
                        let packed = (r << target.red_shift)
                            | (g << target.green_shift)
                            | (b << target.blue_shift);
                        dst_ptr.add(i).write_volatile(packed);
                    }
                }
            }
            col += count;
        }
    }

    0
}

fn sys_poll_event(event_ptr: u64) -> u64 {
    let size = size_of::<InputEvent>();
    if !validate_user_write(event_ptr, size) {
        return u64::MAX;
    }
    let Some(event) = input::pop() else {
        return 0;
    };
    let mut raw = [0u8; size_of::<InputEvent>()];
    unsafe {
        (raw.as_mut_ptr() as *mut InputEvent).write(event);
        cpu::copy_to_user_unchecked(event_ptr as *mut u8, raw.as_ptr(), size);
    }
    1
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
    "    mov r8, r10",
    "    mov rcx, rdx",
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
