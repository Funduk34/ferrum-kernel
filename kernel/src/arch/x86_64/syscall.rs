use alloc::vec::Vec;
use core::arch::{asm, global_asm};
use core::mem::{MaybeUninit, size_of};
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::abi::{
    DamageRect, FbInfo, FsDirEntry, InputEvent, MAX_WRITE_LEN, PROT_EXEC, PROT_READ, PROT_WRITE,
    PixelFormat, SYS_CLOSE, SYS_EXIT, SYS_FB_INFO, SYS_FB_PRESENT, SYS_MMAP, SYS_MUNMAP, SYS_OPEN,
    SYS_POLL_EVENT, SYS_POWEROFF, SYS_READ, SYS_READDIR, SYS_TICKS, SYS_WRITE, SYS_YIELD,
    USER_ADDR_LIMIT,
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
use crate::memory::pmm::BitmapFrameAllocator;
use crate::memory::vmm::OffsetPageTable;
use crate::memory::{FrameAllocator, PAGE_SIZE, PageFlags, PageMapper, VirtAddr};
use crate::sync::SpinLock;
use crate::vfs::{self, FileEntry, FileKind};

const MAX_FDS: usize = 32;
const FD_BASE: usize = 3;
const MAX_PATH_LEN: usize = 256;
const MAX_READ_LEN: usize = 65536;

#[derive(Clone, Copy)]
struct OpenFile {
    entry: FileEntry,
    offset: usize,
}

static FD_TABLE: SpinLock<[Option<OpenFile>; MAX_FDS]> = SpinLock::new([None; MAX_FDS]);

const SYSRET_BASE_SELECTOR: u64 = 0x10;
const USER_RFLAGS_MASK: u64 = 0x0020_0AD7;
const PRESENT_CHUNK_PIXELS: usize = 1024;
const USER_MMAP_BASE: u64 = 0x0000_2000_0000_0000;
const USER_MMAP_LIMIT: u64 = 0x0000_6000_0000_0000;
const MAX_MMAP_BYTES: u64 = 64 * 1024 * 1024;
const VALID_PROT_MASK: u64 = PROT_READ | PROT_WRITE | PROT_EXEC;

struct MmapState {
    next_va: u64,
    pages: Vec<u64>,
    pmm: *mut BitmapFrameAllocator,
}

unsafe impl Send for MmapState {}

impl MmapState {
    const fn new() -> Self {
        Self {
            next_va: USER_MMAP_BASE,
            pages: Vec::new(),
            pmm: ptr::null_mut(),
        }
    }
}

static USER_MMAP: SpinLock<MmapState> = SpinLock::new(MmapState::new());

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

pub fn begin_user_mmap(pmm: &mut BitmapFrameAllocator) {
    let mut state = USER_MMAP.lock();
    state.next_va = USER_MMAP_BASE;
    state.pages.clear();
    state.pmm = pmm as *mut BitmapFrameAllocator;
}

pub fn end_user_mmap(user_vmm: &mut OffsetPageTable) {
    *FD_TABLE.lock() = [None; MAX_FDS];
    let (pages, pmm_ptr) = {
        let mut state = USER_MMAP.lock();
        let pages = core::mem::take(&mut state.pages);
        let pmm_ptr = state.pmm;
        state.pmm = ptr::null_mut();
        state.next_va = USER_MMAP_BASE;
        (pages, pmm_ptr)
    };
    if pmm_ptr.is_null() {
        return;
    }
    let pmm = unsafe { &mut *pmm_ptr };
    for addr in pages {
        if let Ok(frame) = user_vmm.unmap_page(VirtAddr::new(addr)) {
            pmm.dealloc_frame(frame);
        }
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

extern "C" fn syscall_dispatch(num: u64, arg1: u64, arg2: u64, arg3: u64, arg4: u64) -> u64 {
    match num {
        SYS_READ => sys_read(arg1, arg2, arg3),
        SYS_WRITE => sys_write(arg1, arg2),
        SYS_OPEN => sys_open(arg1, arg2),
        SYS_CLOSE => sys_close(arg1),
        SYS_MMAP => sys_mmap(arg1, arg2, arg3),
        SYS_MUNMAP => sys_munmap(arg1, arg2),
        SYS_YIELD => sys_yield(),
        SYS_EXIT => abort_user(arg1),
        SYS_TICKS => pit::ticks(),
        SYS_FB_INFO => sys_fb_info(arg1),
        SYS_FB_PRESENT => sys_fb_present(arg1, arg2, arg3),
        SYS_POLL_EVENT => sys_poll_event(arg1),
        SYS_POWEROFF => sys_poweroff(),
        SYS_READDIR => sys_readdir(arg1, arg2, arg3, arg4),
        _ => u64::MAX,
    }
}

fn read_user_path(ptr: u64, len: u64, buf: &mut [u8; MAX_PATH_LEN]) -> Option<&str> {
    let len = len as usize;
    if len > MAX_PATH_LEN || !validate_user_read(ptr, len) {
        return None;
    }
    if len > 0 {
        unsafe {
            cpu::copy_from_user_unchecked(buf.as_mut_ptr(), ptr as *const u8, len);
        }
    }
    core::str::from_utf8(&buf[..len]).ok()
}

fn sys_open(path_ptr: u64, path_len: u64) -> u64 {
    let mut path_buf = [0u8; MAX_PATH_LEN];
    let Some(path) = read_user_path(path_ptr, path_len, &mut path_buf) else {
        return u64::MAX;
    };
    let Some(entry) = vfs::lookup(path) else {
        return u64::MAX;
    };
    if entry.kind != FileKind::File {
        return u64::MAX;
    }
    let mut fds = FD_TABLE.lock();
    for (slot, item) in fds.iter_mut().enumerate() {
        if item.is_none() {
            *item = Some(OpenFile { entry, offset: 0 });
            return (FD_BASE + slot) as u64;
        }
    }
    u64::MAX
}

fn sys_read(fd: u64, buf_ptr: u64, len: u64) -> u64 {
    let len = len as usize;
    if len == 0 {
        return 0;
    }
    if len > MAX_READ_LEN || !validate_user_write(buf_ptr, len) {
        return u64::MAX;
    }
    let fd_usize = fd as usize;
    if fd_usize < FD_BASE {
        return u64::MAX;
    }
    let slot = fd_usize - FD_BASE;
    if slot >= MAX_FDS {
        return u64::MAX;
    }

    let (entry, start_offset) = {
        let fds = FD_TABLE.lock();
        let Some(file) = fds[slot] else {
            return u64::MAX;
        };
        (file.entry, file.offset)
    };

    let mut chunk = [0u8; 512];
    let mut copied = 0usize;
    while copied < len {
        let want = (len - copied).min(chunk.len());
        let got = vfs::read_at(&entry, start_offset + copied, &mut chunk[..want]);
        if got == 0 {
            break;
        }
        unsafe {
            cpu::copy_to_user_unchecked(
                (buf_ptr + copied as u64) as *mut u8,
                chunk.as_ptr(),
                got,
            );
        }
        copied += got;
        if got < want {
            break;
        }
    }

    if let Some(file) = FD_TABLE.lock()[slot].as_mut() {
        file.offset = file.offset.saturating_add(copied);
    }
    copied as u64
}

fn sys_close(fd: u64) -> u64 {
    let fd_usize = fd as usize;
    if fd_usize < FD_BASE {
        return u64::MAX;
    }
    let slot = fd_usize - FD_BASE;
    if slot >= MAX_FDS {
        return u64::MAX;
    }
    let mut fds = FD_TABLE.lock();
    if fds[slot].is_none() {
        return u64::MAX;
    }
    fds[slot] = None;
    0
}

fn sys_readdir(path_ptr: u64, path_len: u64, index: u64, entry_ptr: u64) -> u64 {
    let size = size_of::<FsDirEntry>();
    if !validate_user_write(entry_ptr, size) {
        return u64::MAX;
    }
    let mut path_buf = [0u8; MAX_PATH_LEN];
    let Some(path) = read_user_path(path_ptr, path_len, &mut path_buf) else {
        return u64::MAX;
    };
    let mut entries = Vec::new();
    vfs::list_dir(path, &mut entries);
    let Some(item) = entries.get(index as usize) else {
        return 0;
    };
    let name_bytes = item.name.as_bytes();
    let name_len = name_bytes.len().min(64);
    let mut out = FsDirEntry {
        size: item.size as u64,
        kind: item.kind as u32,
        name_len: name_len as u32,
        name: [0u8; 64],
    };
    out.name[..name_len].copy_from_slice(&name_bytes[..name_len]);
    let mut raw = [0u8; size_of::<FsDirEntry>()];
    unsafe {
        (raw.as_mut_ptr() as *mut FsDirEntry).write(out);
        cpu::copy_to_user_unchecked(entry_ptr as *mut u8, raw.as_ptr(), size);
    }
    1
}

fn sys_mmap(addr_hint: u64, len: u64, prot: u64) -> u64 {
    if len == 0 || len > MAX_MMAP_BYTES {
        return u64::MAX;
    }
    if (prot & !VALID_PROT_MASK) != 0 {
        return u64::MAX;
    }
    if (prot & PROT_WRITE) != 0 && (prot & PROT_EXEC) != 0 {
        return u64::MAX;
    }
    if addr_hint != 0 {
        return u64::MAX;
    }

    let Some(aligned_len) = len.checked_add(PAGE_SIZE - 1).map(|v| v & !(PAGE_SIZE - 1)) else {
        return u64::MAX;
    };
    let page_count = aligned_len / PAGE_SIZE;

    let mut flags = PageFlags::PRESENT | PageFlags::USER;
    if (prot & PROT_WRITE) != 0 {
        flags = flags | PageFlags::WRITABLE;
    }
    if (prot & PROT_EXEC) == 0 {
        flags = flags | PageFlags::NO_EXECUTE;
    }

    let hhdm_offset = ACTIVE_HHDM_OFFSET.load(Ordering::Acquire);
    let mut vmm = unsafe { OffsetPageTable::active(hhdm_offset) };

    let mut state = USER_MMAP.lock();
    if state.pmm.is_null() {
        return u64::MAX;
    }
    let start_va = state.next_va;
    let Some(end_va) = start_va.checked_add(aligned_len) else {
        return u64::MAX;
    };
    if end_va > USER_MMAP_LIMIT {
        return u64::MAX;
    }

    let pmm = unsafe { &mut *state.pmm };
    let mut mapped_count = 0u64;

    for i in 0..page_count {
        let va = start_va + i * PAGE_SIZE;
        let Some(frame) = pmm.alloc_frame() else {
            for j in 0..mapped_count {
                let rollback_va = start_va + j * PAGE_SIZE;
                if let Ok(f) = vmm.unmap_page(VirtAddr::new(rollback_va)) {
                    pmm.dealloc_frame(f);
                }
                let _ = state.pages.pop();
            }
            return u64::MAX;
        };
        unsafe {
            let dst = (frame.start_address().as_u64() + hhdm_offset) as *mut u8;
            ptr::write_bytes(dst, 0, PAGE_SIZE as usize);
        }
        if vmm.map_page(VirtAddr::new(va), frame, flags, pmm).is_err() {
            pmm.dealloc_frame(frame);
            for j in 0..mapped_count {
                let rollback_va = start_va + j * PAGE_SIZE;
                if let Ok(f) = vmm.unmap_page(VirtAddr::new(rollback_va)) {
                    pmm.dealloc_frame(f);
                }
                let _ = state.pages.pop();
            }
            return u64::MAX;
        }
        state.pages.push(va);
        mapped_count += 1;
    }

    state.next_va = end_va;
    start_va
}

fn sys_munmap(addr: u64, len: u64) -> u64 {
    if len == 0 || (addr & (PAGE_SIZE - 1)) != 0 {
        return u64::MAX;
    }
    let Some(aligned_len) = len.checked_add(PAGE_SIZE - 1).map(|v| v & !(PAGE_SIZE - 1)) else {
        return u64::MAX;
    };
    let Some(end) = addr.checked_add(aligned_len) else {
        return u64::MAX;
    };
    if addr < USER_MMAP_BASE || end > USER_MMAP_LIMIT {
        return u64::MAX;
    }

    let hhdm_offset = ACTIVE_HHDM_OFFSET.load(Ordering::Acquire);
    let mut vmm = unsafe { OffsetPageTable::active(hhdm_offset) };
    let mut state = USER_MMAP.lock();
    if state.pmm.is_null() {
        return u64::MAX;
    }
    let pmm = unsafe { &mut *state.pmm };

    let mut idx = 0usize;
    while idx < state.pages.len() {
        let va = state.pages[idx];
        if va >= addr && va < end {
            if let Ok(frame) = vmm.unmap_page(VirtAddr::new(va)) {
                pmm.dealloc_frame(frame);
            }
            state.pages.swap_remove(idx);
        } else {
            idx += 1;
        }
    }

    0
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
