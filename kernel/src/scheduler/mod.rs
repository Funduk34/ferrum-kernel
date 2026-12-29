pub mod round_robin;

use crate::arch::x86_64::context::switch_context;
use crate::arch::x86_64::halt_loop;
use crate::scheduler::round_robin::RoundRobinScheduler;
use crate::sync::SpinLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskId(pub usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Ready,
    Running,
    Finished,
}

pub trait Scheduler {
    fn spawn(&mut self, entry: fn()) -> TaskId;
    fn schedule(&mut self) -> Option<(TaskId, *mut u64, u64)>;
    fn current_task(&self) -> TaskId;
}

static SCHEDULER: SpinLock<RoundRobinScheduler> = SpinLock::new(RoundRobinScheduler::new());

pub fn init() {
    SCHEDULER.lock().init_kernel_task();
}

pub fn spawn(entry: fn()) -> TaskId {
    SCHEDULER.lock().spawn(entry)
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
        halt_loop();
    }
}

