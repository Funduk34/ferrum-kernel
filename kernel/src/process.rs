use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::fmt::Write;
use core::ptr;

use crate::abi::{IpcMsg, PROT_WRITE, ProcInfo, ProcState};
use crate::arch;
use crate::arch::x86_64::context;
use crate::arch::x86_64::gdt;
use crate::arch::x86_64::msr::{IA32_GS_BASE, IA32_KERNEL_GS_BASE, rdmsr, wrmsr};
use crate::arch::x86_64::paging;
use crate::arch::x86_64::syscall;
use crate::drivers::serial::{COM1_PORT, Uart16550};
use crate::elf::{self, ElfError};
use crate::memory::pmm::BitmapFrameAllocator;
use crate::memory::vmm::OffsetPageTable;
use crate::memory::{FrameAllocator, PAGE_SIZE, PageFlags, PageMapper, PhysFrame, VirtAddr};
use crate::scheduler::TaskStack;
use crate::sync::SpinLock;
use crate::vfs::FileHandle;

pub const MAX_FDS: usize = 32;
pub const FD_BASE: usize = 3;
pub const MAX_PROCS: usize = 32;
pub const USER_MMAP_BASE: u64 = 0x0000_2000_0000_0000;
pub const USER_MMAP_LIMIT: u64 = 0x0000_6000_0000_0000;
pub const MAX_MMAP_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_SHM_OBJECTS: usize = 64;
pub const MAX_SHM_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_IPC_QUEUE: usize = 32;

pub const PROC_FLAG_KILLED: u64 = 1 << 0;
pub const EXIT_CODE_KILLED: u64 = 137;

const PROC_STACK_REGION_BASE: u64 = 0xffff_c000_0000_0000;
const PROC_STACK_PAGES: u64 = 4;
const PROC_STACK_SLOT_PAGES: u64 = PROC_STACK_PAGES + 1;
const PROC_TRAMPOLINE_RESERVE: u64 = 512;
const QUANTUM_TICKS: u8 = 2;

#[repr(C)]
pub struct ProcessCpuState {
    pub kernel_syscall_rsp: u64,
    pub user_rsp_save: u64,
    pub kernel_return_rsp: u64,
    pub user_gs_base: u64,
    pub flags: u64,
}

impl ProcessCpuState {
    const fn new(kernel_syscall_rsp: u64) -> Self {
        Self {
            kernel_syscall_rsp,
            user_rsp_save: 0,
            kernel_return_rsp: 0,
            user_gs_base: 0,
            flags: 0,
        }
    }
}

#[derive(Clone, Copy)]
pub struct OpenFile {
    pub handle: FileHandle,
    pub offset: usize,
}

#[derive(Clone, Copy)]
struct ShmMapping {
    shm_id: u64,
    va: u64,
    page_count: u64,
}

struct ShmObject {
    id: u64,
    owner_pid: u64,
    owner_alive: bool,
    unlinked: bool,
    ref_count: usize,
    frames: Vec<PhysFrame>,
}

pub struct MmapState {
    pub next_va: u64,
    pub pages: Vec<u64>,
}

impl MmapState {
    const fn new() -> Self {
        Self {
            next_va: USER_MMAP_BASE,
            pages: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InternalState {
    Ready,
    Running,
    Blocked,
    Zombie,
}

impl InternalState {
    fn to_abi(self) -> ProcState {
        match self {
            Self::Ready => ProcState::Ready,
            Self::Running => ProcState::Running,
            Self::Blocked => ProcState::Ready,
            Self::Zombie => ProcState::Zombie,
        }
    }
}

pub struct Process {
    pub cpu: ProcessCpuState,
    pub pid: u64,
    pub parent_pid: u64,
    pub name: [u8; 32],
    pub name_len: u8,
    state: InternalState,
    waiting_for: Option<u64>,
    pub exit_code: u64,
    pub entry: u64,
    pub user_stack_top: u64,
    pub cr3: u64,
    saved_rsp: u64,
    pub user_vmm: Option<OffsetPageTable>,
    pub mapped_pages: Vec<VirtAddr>,
    pub fd_table: [Option<OpenFile>; MAX_FDS],
    pub mmap: MmapState,
    shm_maps: Vec<ShmMapping>,
    ipc_queue: VecDeque<IpcMsg>,
    kernel_stack: Option<TaskStack>,
    quantum_left: u8,
}

struct KernelMemory {
    kernel_vmm: OffsetPageTable,
    pmm: BitmapFrameAllocator,
    hhdm_offset: u64,
}

struct ProcessTable {
    procs: Vec<Box<Process>>,
    shm_objects: Vec<ShmObject>,
    current: usize,
    next_pid: u64,
    next_shm_id: u64,
    next_stack_slot: u64,
    free_stacks: Vec<TaskStack>,
    mem: Option<KernelMemory>,
    standalone_pmm: *mut BitmapFrameAllocator,
    hhdm_offset: u64,
    kernel_cr3: u64,
}

unsafe impl Send for ProcessTable {}

impl ProcessTable {
    const fn new() -> Self {
        Self {
            procs: Vec::new(),
            shm_objects: Vec::new(),
            current: 0,
            next_pid: 1,
            next_shm_id: 1,
            next_stack_slot: 0,
            free_stacks: Vec::new(),
            mem: None,
            standalone_pmm: ptr::null_mut(),
            hhdm_offset: 0,
            kernel_cr3: 0,
        }
    }

    fn current_proc(&self) -> Option<&Process> {
        self.procs.get(self.current).map(|b| &**b)
    }

    fn current_proc_mut(&mut self) -> Option<&mut Process> {
        self.procs.get_mut(self.current).map(|b| &mut **b)
    }

    fn active_pmm_ptr(&mut self) -> *mut BitmapFrameAllocator {
        if let Some(mem) = self.mem.as_mut() {
            &mut mem.pmm as *mut BitmapFrameAllocator
        } else {
            self.standalone_pmm
        }
    }

    fn alloc_kernel_stack(&mut self) -> Option<TaskStack> {
        if let Some(stack) = self.free_stacks.pop() {
            return Some(stack);
        }
        let mem = self.mem.as_mut()?;
        let slot = self.next_stack_slot;
        let guard_addr = PROC_STACK_REGION_BASE + slot * PROC_STACK_SLOT_PAGES * PAGE_SIZE;
        let stack_base = guard_addr + PAGE_SIZE;
        let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::NO_EXECUTE;
        let mut mapped = 0u64;

        for i in 0..PROC_STACK_PAGES {
            let Some(frame) = mem.pmm.alloc_frame() else {
                for j in 0..mapped {
                    let virt = VirtAddr::new(stack_base + j * PAGE_SIZE);
                    if let Ok(f) = mem.kernel_vmm.unmap_page(virt) {
                        mem.pmm.dealloc_frame(f);
                    }
                }
                return None;
            };
            unsafe {
                let dst = (frame.start_address().as_u64() + mem.hhdm_offset) as *mut u8;
                ptr::write_bytes(dst, 0, PAGE_SIZE as usize);
            }
            let virt = VirtAddr::new(stack_base + i * PAGE_SIZE);
            if mem.kernel_vmm.map_page(virt, frame, flags, &mut mem.pmm).is_err() {
                mem.pmm.dealloc_frame(frame);
                for j in 0..mapped {
                    let rollback = VirtAddr::new(stack_base + j * PAGE_SIZE);
                    if let Ok(f) = mem.kernel_vmm.unmap_page(rollback) {
                        mem.pmm.dealloc_frame(f);
                    }
                }
                return None;
            }
            mapped += 1;
        }

        self.next_stack_slot += 1;
        Some(TaskStack {
            guard_addr,
            top: stack_base + PROC_STACK_PAGES * PAGE_SIZE,
        })
    }

    fn init_process_stack(stack_top: u64) -> u64 {
        let top = stack_top & !0xFu64;
        let entry_addr = process_trampoline as *const () as u64;
        unsafe {
            let mut sp = top as *mut u64;
            sp = sp.sub(1);
            sp.write(0);
            sp = sp.sub(1);
            sp.write(entry_addr);
            for _ in 0..6 {
                sp = sp.sub(1);
                sp.write(0);
            }
            sp as u64
        }
    }

    fn pick_next_transition(&mut self, allow_same_if_only: bool) -> Option<(*mut Process, *mut Process)> {
        let len = self.procs.len();
        if len <= 1 {
            return None;
        }
        let prev_idx = self.current;
        let mut next_idx = None;

        for offset in 1..len {
            let idx = (prev_idx + offset) % len;
            if self.procs[idx].state == InternalState::Ready {
                next_idx = Some(idx);
                break;
            }
        }

        let target_idx = match next_idx {
            Some(idx) => idx,
            None if allow_same_if_only && self.procs[prev_idx].state == InternalState::Ready => {
                prev_idx
            }
            None => return None,
        };

        if target_idx == prev_idx {
            self.procs[prev_idx].state = InternalState::Running;
            self.procs[prev_idx].quantum_left = QUANTUM_TICKS;
            return None;
        }

        if self.procs[prev_idx].state == InternalState::Running {
            self.procs[prev_idx].state = InternalState::Ready;
        }
        self.procs[target_idx].state = InternalState::Running;
        self.procs[target_idx].quantum_left = QUANTUM_TICKS;
        self.current = target_idx;

        let prev_ptr = (&raw mut *self.procs[prev_idx]);
        let next_ptr = (&raw mut *self.procs[target_idx]);
        Some((prev_ptr, next_ptr))
    }

    fn wake_waiters(&mut self, dead_pid: u64) {
        for proc in &mut self.procs {
            if proc.state == InternalState::Blocked && proc.waiting_for == Some(dead_pid) {
                proc.state = InternalState::Ready;
                proc.waiting_for = None;
            }
        }
    }
}

static PROCESS_TABLE: SpinLock<ProcessTable> = SpinLock::new(ProcessTable::new());

fn basename(path: &str) -> &[u8] {
    let trimmed = path.trim_end_matches('/');
    let base = match trimmed.rsplit('/').next() {
        Some(name) if !name.is_empty() => name,
        _ => trimmed,
    };
    base.as_bytes()
}

pub fn init_bootstrap(hhdm_offset: u64, kernel_cr3: u64) {
    let mut table = PROCESS_TABLE.lock();
    if !table.procs.is_empty() {
        return;
    }
    table.hhdm_offset = hhdm_offset;
    table.kernel_cr3 = kernel_cr3;

    let mut proc = Box::new(Process {
        cpu: ProcessCpuState::new(gdt::kernel_rsp0()),
        pid: 0,
        parent_pid: 0,
        name: [0u8; 32],
        name_len: 6,
        state: InternalState::Running,
        waiting_for: None,
        exit_code: 0,
        entry: 0,
        user_stack_top: 0,
        cr3: kernel_cr3,
        saved_rsp: 0,
        user_vmm: None,
        mapped_pages: Vec::new(),
        fd_table: [None; MAX_FDS],
        mmap: MmapState::new(),
        shm_maps: Vec::new(),
        ipc_queue: VecDeque::new(),
        kernel_stack: None,
        quantum_left: QUANTUM_TICKS,
    });
    proc.name[..6].copy_from_slice(b"kernel");
    let cpu_ptr = (&raw mut proc.cpu) as u64;
    table.procs.push(proc);
    table.current = 0;
    drop(table);

    unsafe {
        wrmsr(IA32_GS_BASE, cpu_ptr);
        wrmsr(IA32_KERNEL_GS_BASE, 0);
    }
}

pub fn attach_kernel_memory(
    kernel_vmm: OffsetPageTable,
    pmm: BitmapFrameAllocator,
    hhdm_offset: u64,
) {
    let mut table = PROCESS_TABLE.lock();
    table.hhdm_offset = hhdm_offset;
    table.kernel_cr3 = kernel_vmm.pml4_address().as_u64();
    table.standalone_pmm = ptr::null_mut();
    table.mem = Some(KernelMemory {
        kernel_vmm,
        pmm,
        hhdm_offset,
    });
}

pub fn free_frames() -> usize {
    let table = PROCESS_TABLE.lock();
    table.mem.as_ref().map(|m| m.pmm.free_frames()).unwrap_or(0)
}

pub fn begin_standalone_user(pmm: &mut BitmapFrameAllocator) {
    let mut table = PROCESS_TABLE.lock();
    table.standalone_pmm = pmm as *mut BitmapFrameAllocator;
    if let Some(proc) = table.current_proc_mut() {
        proc.mmap.next_va = USER_MMAP_BASE;
        proc.mmap.pages.clear();
        proc.fd_table = [None; MAX_FDS];
        proc.cpu.flags = 0;
        proc.cpu.kernel_syscall_rsp = gdt::kernel_rsp0();
        let cpu_ptr = (&raw mut proc.cpu) as u64;
        unsafe {
            wrmsr(IA32_GS_BASE, cpu_ptr);
            wrmsr(IA32_KERNEL_GS_BASE, 0);
        }
    }
}

pub fn end_standalone_user(user_vmm: &mut OffsetPageTable) {
    let (pages, shm_maps, pmm_ptr) = {
        let mut table = PROCESS_TABLE.lock();
        let pmm_ptr = table.standalone_pmm;
        table.standalone_pmm = ptr::null_mut();
        let (pages, shm_maps) = if let Some(proc) = table.current_proc_mut() {
            proc.fd_table = [None; MAX_FDS];
            proc.ipc_queue.clear();
            proc.mmap.next_va = USER_MMAP_BASE;
            (
                core::mem::take(&mut proc.mmap.pages),
                core::mem::take(&mut proc.shm_maps),
            )
        } else {
            (Vec::new(), Vec::new())
        };
        (pages, shm_maps, pmm_ptr)
    };
    if pmm_ptr.is_null() {
        return;
    }
    let pmm = unsafe { &mut *pmm_ptr };
    for mapping in &shm_maps {
        for i in 0..mapping.page_count {
            let _ = user_vmm.unmap_page(VirtAddr::new(mapping.va + i * PAGE_SIZE));
        }
    }
    for addr in pages {
        if let Ok(frame) = user_vmm.unmap_page(VirtAddr::new(addr)) {
            pmm.dealloc_frame(frame);
        }
    }
    let mut table = PROCESS_TABLE.lock();
    for mapping in shm_maps {
        if let Some(shm) = table.shm_objects.iter_mut().find(|s| s.id == mapping.shm_id) {
            shm.ref_count = shm.ref_count.saturating_sub(1);
        }
        release_shm_if_dead(&mut table, mapping.shm_id);
    }
}

pub fn current_pid() -> u64 {
    PROCESS_TABLE
        .lock()
        .current_proc()
        .map(|p| p.pid)
        .unwrap_or(0)
}

pub fn is_current_killed() -> bool {
    PROCESS_TABLE
        .lock()
        .current_proc()
        .map(|p| (p.cpu.flags & PROC_FLAG_KILLED) != 0)
        .unwrap_or(false)
}

pub fn check_killed_from_user() {
    if is_current_killed() {
        syscall::abort_user(EXIT_CODE_KILLED);
    }
}

pub fn open_fd(handle: FileHandle) -> Option<u64> {
    let mut table = PROCESS_TABLE.lock();
    let proc = table.current_proc_mut()?;
    for (slot, item) in proc.fd_table.iter_mut().enumerate() {
        if item.is_none() {
            *item = Some(OpenFile { handle, offset: 0 });
            return Some((FD_BASE + slot) as u64);
        }
    }
    None
}

pub fn update_fd_handle(slot: usize, handle: FileHandle) {
    let mut table = PROCESS_TABLE.lock();
    if let Some(proc) = table.current_proc_mut()
        && let Some(Some(file)) = proc.fd_table.get_mut(slot)
    {
        file.handle = handle;
    }
}

pub fn get_fd(slot: usize) -> Option<OpenFile> {
    let table = PROCESS_TABLE.lock();
    let proc = table.current_proc()?;
    *proc.fd_table.get(slot)?
}

pub fn advance_fd(slot: usize, delta: usize) {
    let mut table = PROCESS_TABLE.lock();
    if let Some(proc) = table.current_proc_mut()
        && let Some(Some(file)) = proc.fd_table.get_mut(slot)
    {
        file.offset = file.offset.saturating_add(delta);
    }
}

pub fn close_fd(slot: usize) -> bool {
    let mut table = PROCESS_TABLE.lock();
    let Some(proc) = table.current_proc_mut() else {
        return false;
    };
    let Some(entry) = proc.fd_table.get_mut(slot) else {
        return false;
    };
    if entry.is_none() {
        return false;
    }
    *entry = None;
    true
}

pub fn mmap_alloc(aligned_len: u64, page_count: u64, flags: PageFlags) -> Option<u64> {
    let mut table = PROCESS_TABLE.lock();
    let hhdm = table.hhdm_offset;
    let pmm_ptr = table.active_pmm_ptr();
    if pmm_ptr.is_null() {
        return None;
    }
    let proc = table.current_proc_mut()?;
    let start_va = proc.mmap.next_va;
    let end_va = start_va.checked_add(aligned_len)?;
    if end_va > USER_MMAP_LIMIT {
        return None;
    }

    let mut vmm = unsafe { OffsetPageTable::active(hhdm) };
    let pmm = unsafe { &mut *pmm_ptr };
    let mut mapped_count = 0u64;

    for i in 0..page_count {
        let va = start_va + i * PAGE_SIZE;
        let Some(frame) = pmm.alloc_frame() else {
            for j in 0..mapped_count {
                let rollback = start_va + j * PAGE_SIZE;
                if let Ok(f) = vmm.unmap_page(VirtAddr::new(rollback)) {
                    pmm.dealloc_frame(f);
                }
                let _ = proc.mmap.pages.pop();
            }
            return None;
        };
        unsafe {
            let dst = (frame.start_address().as_u64() + hhdm) as *mut u8;
            ptr::write_bytes(dst, 0, PAGE_SIZE as usize);
        }
        if vmm.map_page(VirtAddr::new(va), frame, flags, pmm).is_err() {
            pmm.dealloc_frame(frame);
            for j in 0..mapped_count {
                let rollback = start_va + j * PAGE_SIZE;
                if let Ok(f) = vmm.unmap_page(VirtAddr::new(rollback)) {
                    pmm.dealloc_frame(f);
                }
                let _ = proc.mmap.pages.pop();
            }
            return None;
        }
        proc.mmap.pages.push(va);
        mapped_count += 1;
    }

    proc.mmap.next_va = end_va;
    Some(start_va)
}

pub fn munmap_range(addr: u64, end: u64) -> bool {
    let mut table = PROCESS_TABLE.lock();
    let hhdm = table.hhdm_offset;
    let pmm_ptr = table.active_pmm_ptr();
    if pmm_ptr.is_null() {
        return false;
    }
    let Some(proc) = table.current_proc_mut() else {
        return false;
    };
    for m in &proc.shm_maps {
        let m_end = m.va.saturating_add(m.page_count * PAGE_SIZE);
        if addr < m_end && end > m.va {
            return false;
        }
    }
    let mut vmm = unsafe { OffsetPageTable::active(hhdm) };
    let pmm = unsafe { &mut *pmm_ptr };

    let mut idx = 0usize;
    while idx < proc.mmap.pages.len() {
        let va = proc.mmap.pages[idx];
        if va >= addr && va < end {
            if let Ok(frame) = vmm.unmap_page(VirtAddr::new(va)) {
                pmm.dealloc_frame(frame);
            }
            proc.mmap.pages.swap_remove(idx);
        } else {
            idx += 1;
        }
    }
    true
}

pub fn shm_create(len: u64) -> Option<u64> {
    if len == 0 || len > MAX_SHM_BYTES {
        return None;
    }
    let aligned_len = len.checked_add(PAGE_SIZE - 1).map(|v| v & !(PAGE_SIZE - 1))?;
    let page_count = (aligned_len / PAGE_SIZE) as usize;
    let mut table = PROCESS_TABLE.lock();
    if table.shm_objects.len() >= MAX_SHM_OBJECTS {
        return None;
    }
    let hhdm = table.hhdm_offset;
    let owner_pid = table.current_proc().map(|p| p.pid).unwrap_or(0);
    let pmm_ptr = table.active_pmm_ptr();
    if pmm_ptr.is_null() {
        return None;
    }
    let pmm = unsafe { &mut *pmm_ptr };
    let mut frames = Vec::with_capacity(page_count);
    for _ in 0..page_count {
        let Some(frame) = pmm.alloc_frame() else {
            for f in frames {
                pmm.dealloc_frame(f);
            }
            return None;
        };
        unsafe {
            let dst = (frame.start_address().as_u64() + hhdm) as *mut u8;
            ptr::write_bytes(dst, 0, PAGE_SIZE as usize);
        }
        frames.push(frame);
    }
    let id = table.next_shm_id;
    table.next_shm_id += 1;
    table.shm_objects.push(ShmObject {
        id,
        owner_pid,
        owner_alive: true,
        unlinked: false,
        ref_count: 0,
        frames,
    });
    Some(id)
}

pub fn shm_map(shm_id: u64, prot: u64) -> Option<u64> {
    let mut flags = PageFlags::PRESENT | PageFlags::USER | PageFlags::NO_EXECUTE;
    if (prot & PROT_WRITE) != 0 {
        flags = flags | PageFlags::WRITABLE;
    }
    let mut table = PROCESS_TABLE.lock();
    let hhdm = table.hhdm_offset;
    let pmm_ptr = table.active_pmm_ptr();
    if pmm_ptr.is_null() {
        return None;
    }
    let shm_idx = table.shm_objects.iter().position(|s| s.id == shm_id && !s.unlinked)?;
    let page_count = table.shm_objects[shm_idx].frames.len() as u64;
    let aligned_len = page_count.checked_mul(PAGE_SIZE)?;

    let cur_idx = table.current;
    let start_va = table.procs[cur_idx].mmap.next_va;
    let end_va = start_va.checked_add(aligned_len)?;
    if end_va > USER_MMAP_LIMIT {
        return None;
    }

    let mut vmm = unsafe { OffsetPageTable::active(hhdm) };
    let pmm = unsafe { &mut *pmm_ptr };
    let mut mapped = 0u64;
    for i in 0..page_count {
        let frame = table.shm_objects[shm_idx].frames[i as usize];
        let va = start_va + i * PAGE_SIZE;
        if vmm.map_page(VirtAddr::new(va), frame, flags, pmm).is_err() {
            for j in 0..mapped {
                let _ = vmm.unmap_page(VirtAddr::new(start_va + j * PAGE_SIZE));
            }
            return None;
        }
        mapped += 1;
    }

    table.shm_objects[shm_idx].ref_count += 1;
    table.procs[cur_idx].mmap.next_va = end_va;
    table.procs[cur_idx].shm_maps.push(ShmMapping {
        shm_id,
        va: start_va,
        page_count,
    });
    Some(start_va)
}

fn release_shm_if_dead(table: &mut ProcessTable, shm_id: u64) {
    let Some(pos) = table.shm_objects.iter().position(|s| s.id == shm_id) else {
        return;
    };
    let should_free = {
        let shm = &table.shm_objects[pos];
        shm.ref_count == 0 && (shm.unlinked || !shm.owner_alive)
    };
    if !should_free {
        return;
    }
    let dead = table.shm_objects.remove(pos);
    let pmm_ptr = table.active_pmm_ptr();
    if !pmm_ptr.is_null() {
        let pmm = unsafe { &mut *pmm_ptr };
        for f in dead.frames {
            pmm.dealloc_frame(f);
        }
    }
}

pub fn shm_unmap(va: u64) -> bool {
    let mut table = PROCESS_TABLE.lock();
    let hhdm = table.hhdm_offset;
    let cur_idx = table.current;
    let Some(pos) = table.procs[cur_idx].shm_maps.iter().position(|m| m.va == va) else {
        return false;
    };
    let mapping = table.procs[cur_idx].shm_maps.remove(pos);
    let mut vmm = unsafe { OffsetPageTable::active(hhdm) };
    for i in 0..mapping.page_count {
        let _ = vmm.unmap_page(VirtAddr::new(mapping.va + i * PAGE_SIZE));
    }
    if let Some(shm) = table.shm_objects.iter_mut().find(|s| s.id == mapping.shm_id) {
        shm.ref_count = shm.ref_count.saturating_sub(1);
    }
    release_shm_if_dead(&mut table, mapping.shm_id);
    true
}

pub fn shm_unlink(shm_id: u64) -> bool {
    let mut table = PROCESS_TABLE.lock();
    let Some(shm) = table.shm_objects.iter_mut().find(|s| s.id == shm_id) else {
        return false;
    };
    shm.unlinked = true;
    release_shm_if_dead(&mut table, shm_id);
    true
}

pub fn ipc_send(dst_pid: u64, mut msg: IpcMsg) -> bool {
    if dst_pid == 0 || (msg.payload_len as usize) > msg.payload.len() {
        return false;
    }
    let mut table = PROCESS_TABLE.lock();
    let sender = table.current_proc().map(|p| p.pid).unwrap_or(0);
    let Some(dst) = table.procs.iter_mut().find(|p| p.pid == dst_pid) else {
        return false;
    };
    if dst.state == InternalState::Zombie || dst.ipc_queue.len() >= MAX_IPC_QUEUE {
        return false;
    }
    msg.sender_pid = sender;
    dst.ipc_queue.push_back(msg);
    true
}

pub fn ipc_recv() -> Option<IpcMsg> {
    let mut table = PROCESS_TABLE.lock();
    let proc = table.current_proc_mut()?;
    proc.ipc_queue.pop_front()
}

pub fn spawn_elf(path: &str, data: &[u8], parent_pid: u64) -> Result<u64, ElfError> {
    let mut table = PROCESS_TABLE.lock();
    if table.procs.len() >= MAX_PROCS {
        return Err(ElfError::OutOfMemory);
    }
    let stack = table.alloc_kernel_stack().ok_or(ElfError::OutOfMemory)?;
    let loaded = {
        let mem = table.mem.as_mut().ok_or(ElfError::AddressSpaceFailed)?;
        match elf::load_elf(data, &mem.kernel_vmm, &mut mem.pmm, mem.hhdm_offset) {
            Ok(loaded) => loaded,
            Err(err) => {
                table.free_stacks.push(stack);
                return Err(err);
            }
        }
    };

    let pid = table.next_pid;
    table.next_pid += 1;

    let cr3 = loaded.user_vmm.pml4_address().as_u64();
    let saved_rsp = ProcessTable::init_process_stack(stack.top);
    let mut name = [0u8; 32];
    let base = basename(path);
    let name_len = base.len().min(32);
    name[..name_len].copy_from_slice(&base[..name_len]);

    let proc = Box::new(Process {
        cpu: ProcessCpuState::new((stack.top - PROC_TRAMPOLINE_RESERVE) & !0xFu64),
        pid,
        parent_pid,
        name,
        name_len: name_len as u8,
        state: InternalState::Ready,
        waiting_for: None,
        exit_code: 0,
        entry: loaded.entry,
        user_stack_top: loaded.stack_top,
        cr3,
        saved_rsp,
        user_vmm: Some(loaded.user_vmm),
        mapped_pages: loaded.mapped_pages,
        fd_table: [None; MAX_FDS],
        mmap: MmapState::new(),
        shm_maps: Vec::new(),
        ipc_queue: VecDeque::new(),
        kernel_stack: Some(stack),
        quantum_left: QUANTUM_TICKS,
    });

    table.procs.push(proc);
    Ok(pid)
}

pub fn kill_pid(target_pid: u64) -> Result<(), ()> {
    if target_pid == 0 {
        return Err(());
    }
    let is_self = {
        let mut table = PROCESS_TABLE.lock();
        let current = table.current_proc().map(|p| p.pid).unwrap_or(0);
        if target_pid == current {
            if let Some(proc) = table.current_proc_mut() {
                proc.cpu.flags |= PROC_FLAG_KILLED;
                proc.exit_code = EXIT_CODE_KILLED;
            }
            true
        } else {
            let Some(proc) = table.procs.iter_mut().find(|p| p.pid == target_pid) else {
                return Err(());
            };
            if proc.state == InternalState::Zombie {
                return Err(());
            }
            proc.cpu.flags |= PROC_FLAG_KILLED;
            proc.exit_code = EXIT_CODE_KILLED;
            if proc.state == InternalState::Blocked {
                proc.state = InternalState::Ready;
                proc.waiting_for = None;
            }
            false
        }
    };
    if is_self {
        syscall::abort_user(EXIT_CODE_KILLED);
    }
    Ok(())
}

pub fn list_proc(index: usize) -> Option<ProcInfo> {
    let table = PROCESS_TABLE.lock();
    let proc = table
        .procs
        .iter()
        .filter(|p| p.pid != 0)
        .nth(index)?;
    Some(ProcInfo {
        pid: proc.pid,
        cr3: proc.cr3,
        user_pages: proc.mapped_pages.len() as u64,
        mmap_pages: proc.mmap.pages.len() as u64,
        exit_code: proc.exit_code,
        state: proc.state.to_abi(),
        name_len: proc.name_len as u32,
        name: proc.name,
    })
}

fn switch_to_next() -> bool {
    let was_enabled = arch::interrupts_enabled();
    arch::disable_interrupts();
    let transition = {
        let mut table = PROCESS_TABLE.lock();
        table.pick_next_transition(false)
    };
    let switched = if let Some((prev_ptr, next_ptr)) = transition {
        unsafe {
            let prev = &mut *prev_ptr;
            let next = &mut *next_ptr;
            prev.cpu.user_gs_base = rdmsr(IA32_KERNEL_GS_BASE);
            wrmsr(IA32_KERNEL_GS_BASE, next.cpu.user_gs_base);
            wrmsr(IA32_GS_BASE, (&raw mut next.cpu) as u64);
            gdt::set_kernel_rsp0(next.cpu.kernel_syscall_rsp);
            if next.cr3 != paging::read_cr3() {
                paging::write_cr3(next.cr3);
            }
            context::switch_context(&raw mut prev.saved_rsp, next.saved_rsp);
        }
        true
    } else {
        false
    };
    arch::restore_interrupts(was_enabled);
    switched
}

pub fn yield_current() -> bool {
    switch_to_next()
}

pub fn on_timer_tick_from_user() {
    let should_preempt = {
        let mut table = PROCESS_TABLE.lock();
        let has_ready = table
            .procs
            .iter()
            .enumerate()
            .any(|(i, p)| i != table.current && p.state == InternalState::Ready);
        if !has_ready {
            false
        } else if let Some(proc) = table.current_proc_mut() {
            if proc.quantum_left > 1 {
                proc.quantum_left -= 1;
                false
            } else {
                proc.quantum_left = QUANTUM_TICKS;
                true
            }
        } else {
            false
        }
    };
    if should_preempt {
        switch_to_next();
    }
}

pub fn wait_pid(target_pid: u64) -> Option<u64> {
    if target_pid == 0 {
        return None;
    }
    loop {
        let action = {
            let mut table = PROCESS_TABLE.lock();
            if let Some(cur) = table.current_proc()
                && (cur.cpu.flags & PROC_FLAG_KILLED) != 0
            {
                return None;
            }
            let Some(pos) = table.procs.iter().position(|p| p.pid == target_pid) else {
                return None;
            };
            if table.procs[pos].pid == table.procs[table.current].pid {
                return None;
            }
            if table.procs[pos].state == InternalState::Zombie {
                let mut dead = table.procs.remove(pos);
                if pos < table.current {
                    table.current -= 1;
                }
                if let Some(stack) = dead.kernel_stack.take() {
                    table.free_stacks.push(stack);
                }
                return Some(dead.exit_code);
            }
            if let Some(cur) = table.current_proc_mut() {
                cur.state = InternalState::Blocked;
                cur.waiting_for = Some(target_pid);
            }
            true
        };
        if action {
            if !switch_to_next() {
                let mut table = PROCESS_TABLE.lock();
                if let Some(cur) = table.current_proc_mut()
                    && cur.state == InternalState::Blocked
                {
                    cur.state = InternalState::Running;
                    cur.waiting_for = None;
                }
                drop(table);
                let was_enabled = arch::interrupts_enabled();
                unsafe {
                    core::arch::asm!("sti", "hlt", "cli", options(nomem, nostack));
                }
                arch::restore_interrupts(was_enabled);
            }
        }
    }
}

fn finish_current_process(exit_code: u64) -> ! {
    arch::disable_interrupts();
    let (pid, parent_pid, name_buf, name_len, leaked) = {
        let mut table = PROCESS_TABLE.lock();
        let kernel_cr3 = table.kernel_cr3;
        if paging::read_cr3() != kernel_cr3 {
            unsafe {
                paging::write_cr3(kernel_cr3);
            }
        }
        let idx = table.current;
        let pid = table.procs[idx].pid;
        let parent_pid = table.procs[idx].parent_pid;
        let name_buf = table.procs[idx].name;
        let name_len = table.procs[idx].name_len as usize;

        let mut user_vmm = table.procs[idx].user_vmm.take();
        let mapped_pages = core::mem::take(&mut table.procs[idx].mapped_pages);
        let mmap_pages = core::mem::take(&mut table.procs[idx].mmap.pages);
        let shm_maps = core::mem::take(&mut table.procs[idx].shm_maps);
        table.procs[idx].ipc_queue.clear();
        table.procs[idx].mmap.next_va = USER_MMAP_BASE;
        table.procs[idx].fd_table = [None; MAX_FDS];

        let leaked = if let Some(mem) = table.mem.as_mut() {
            let mut failed = 0usize;
            if let Some(mut vmm) = user_vmm.take() {
                for mapping in &shm_maps {
                    for i in 0..mapping.page_count {
                        if vmm.unmap_page(VirtAddr::new(mapping.va + i * PAGE_SIZE)).is_err() {
                            failed += 1;
                        }
                    }
                }
                for addr in mmap_pages {
                    match vmm.unmap_page(VirtAddr::new(addr)) {
                        Ok(frame) => mem.pmm.dealloc_frame(frame),
                        Err(_) => failed += 1,
                    }
                }
                for &virt in &mapped_pages {
                    match vmm.unmap_page(virt) {
                        Ok(frame) => mem.pmm.dealloc_frame(frame),
                        Err(_) => failed += 1,
                    }
                }
                unsafe {
                    vmm.destroy_user_address_space(&mut mem.pmm);
                }
            }
            failed
        } else {
            0usize
        };

        for mapping in shm_maps {
            if let Some(shm) = table.shm_objects.iter_mut().find(|s| s.id == mapping.shm_id) {
                shm.ref_count = shm.ref_count.saturating_sub(1);
            }
            release_shm_if_dead(&mut table, mapping.shm_id);
        }

        let owned_ids: Vec<u64> = table
            .shm_objects
            .iter()
            .filter(|s| s.owner_pid == pid)
            .map(|s| s.id)
            .collect();
        for shm_id in owned_ids {
            if let Some(shm) = table.shm_objects.iter_mut().find(|s| s.id == shm_id) {
                shm.owner_alive = false;
            }
            release_shm_if_dead(&mut table, shm_id);
        }

        table.procs[idx].exit_code = exit_code;
        table.procs[idx].state = InternalState::Zombie;
        table.wake_waiters(pid);
        (pid, parent_pid, name_buf, name_len, leaked)
    };

    let mut serial = Uart16550::new(COM1_PORT);
    let name_str = core::str::from_utf8(&name_buf[..name_len]).unwrap_or("?");
    let _ = writeln!(
        serial,
        "process exited (pid={pid}, parent={parent_pid}, name={name_str}, code={exit_code}, leaked_frames={leaked})"
    );

    loop {
        if switch_to_next() {
            arch::halt_loop();
        }
        unsafe {
            core::arch::asm!("sti", "hlt", "cli", options(nomem, nostack));
        }
    }
}

extern "C" fn process_trampoline() -> ! {
    let (entry, stack_top) = {
        let table = PROCESS_TABLE.lock();
        let proc = table.current_proc().expect("missing current process");
        (proc.entry, proc.user_stack_top)
    };
    let exit_code = unsafe { syscall::run_user(entry, stack_top) };
    finish_current_process(exit_code);
}
