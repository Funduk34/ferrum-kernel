pub mod round_robin;

use core::hint::spin_loop;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::x86_64::context::switch_context;
use crate::memory::{FrameAllocator, PAGE_SIZE, PageFlags, PageMapper, VirtAddr};
use crate::scheduler::round_robin::RoundRobinScheduler;
use crate::sync::SpinLock;

const STACK_REGION_BASE: u64 = 0xffff_b000_0000_0000;
const TASK_STACK_PAGES: u64 = 4;
const TASK_SLOT_PAGES: u64 = TASK_STACK_PAGES + 1;

static NEXT_STACK_SLOT: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskId(pub usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Ready,
    Running,
    Finished,
}

#[derive(Clone, Copy, Debug)]
pub struct TaskStack {
    pub guard_addr: u64,
    pub top: u64,
}

pub trait Scheduler {
    fn spawn(&mut self, entry: fn(), stack: TaskStack) -> TaskId;
    fn schedule(&mut self) -> Option<(TaskId, *mut u64, u64)>;
    fn current_task(&self) -> TaskId;
}

static SCHEDULER: SpinLock<RoundRobinScheduler> = SpinLock::new(RoundRobinScheduler::new());

fn allocate_guarded_stack(
    vmm: &mut impl PageMapper,
    pmm: &mut impl FrameAllocator,
    hhdm_offset: u64,
) -> TaskStack {
    let slot = NEXT_STACK_SLOT.fetch_add(1, Ordering::Relaxed);
    let guard_addr = STACK_REGION_BASE + slot * TASK_SLOT_PAGES * PAGE_SIZE;
    let stack_base = guard_addr + PAGE_SIZE;
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::NO_EXECUTE;

    for i in 0..TASK_STACK_PAGES {
        let virt = VirtAddr::new(stack_base + i * PAGE_SIZE);
        let frame = pmm.alloc_frame().expect("alloc task stack frame failed");
        unsafe {
            let dst = (frame.start_address().as_u64() + hhdm_offset) as *mut u8;
            core::ptr::write_bytes(dst, 0, PAGE_SIZE as usize);
        }
        vmm.map_page(virt, frame, flags, pmm)
            .expect("map task stack page failed");
    }

    let top = stack_base + TASK_STACK_PAGES * PAGE_SIZE;
    TaskStack { guard_addr, top }
}

pub fn init() {
    SCHEDULER.lock().init_kernel_task();
}

pub fn spawn(
    entry: fn(),
    vmm: &mut impl PageMapper,
    pmm: &mut impl FrameAllocator,
    hhdm_offset: u64,
) -> (TaskId, u64) {
    let stack = allocate_guarded_stack(vmm, pmm, hhdm_offset);
    let guard = stack.guard_addr;
    let id = SCHEDULER.lock().spawn(entry, stack);
    (id, guard)
}

pub fn current_task() -> TaskId {
    SCHEDULER.lock().current_task()
}

pub fn has_ready_tasks() -> bool {
    SCHEDULER.lock().has_ready_tasks()
}

pub fn yield_now() {
    let transition = SCHEDULER.lock().schedule();
    if let Some((_next_id, old_rsp, new_rsp)) = transition {
        unsafe {
            switch_context(old_rsp, new_rsp);
        }
    }
}

pub(crate) extern "C" fn task_trampoline() -> ! {
    let entry = SCHEDULER.lock().current_entry();
    if let Some(func) = entry {
        func();
    }
    SCHEDULER.lock().mark_current_finished();
    loop {
        yield_now();
        spin_loop();
    }
}
