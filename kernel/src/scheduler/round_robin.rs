use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use crate::scheduler::{Scheduler, TaskId, TaskState, task_trampoline};

const TASK_STACK_U128_LEN: usize = 1024;
const TASK_STACK_BYTES: usize = TASK_STACK_U128_LEN * 16;

struct Task {
    id: TaskId,
    state: TaskState,
    rsp: u64,
    entry: Option<fn()>,
    _stack: Option<Box<[u128]>>,
}

pub struct RoundRobinScheduler {
    tasks: Vec<Box<Task>>,
    current: usize,
}

impl RoundRobinScheduler {
    pub const fn new() -> Self {
        Self {
            tasks: Vec::new(),
            current: 0,
        }
    }

    pub fn init_kernel_task(&mut self) {
        if !self.tasks.is_empty() {
            return;
        }
        let task = Box::new(Task {
            id: TaskId(0),
            state: TaskState::Running,
            rsp: 0,
            entry: None,
            _stack: None,
        });
        self.tasks.push(task);
        self.current = 0;
    }

    pub fn current_entry(&self) -> Option<fn()> {
        self.tasks.get(self.current)?.entry
    }

    pub fn mark_current_finished(&mut self) {
        if let Some(task) = self.tasks.get_mut(self.current) {
            task.state = TaskState::Finished;
        }
    }

    pub fn has_ready_tasks(&self) -> bool {
        self.tasks
            .iter()
            .enumerate()
            .any(|(idx, task)| idx != self.current && task.state == TaskState::Ready)
    }

    fn init_stack(stack: &mut [u128]) -> u64 {
        let base = stack.as_mut_ptr() as u64;
        let top = (base + TASK_STACK_BYTES as u64) & !0xFu64;
        let entry_addr = task_trampoline as *const () as u64;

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
}

impl Scheduler for RoundRobinScheduler {
    fn spawn(&mut self, entry: fn()) -> TaskId {
        if self.tasks.is_empty() {
            self.init_kernel_task();
        }
        let id = TaskId(self.tasks.len());
        let mut stack = vec![0u128; TASK_STACK_U128_LEN].into_boxed_slice();
        let initial_rsp = Self::init_stack(&mut stack);
        let task = Box::new(Task {
            id,
            state: TaskState::Ready,
            rsp: initial_rsp,
            entry: Some(entry),
            _stack: Some(stack),
        });
        self.tasks.push(task);
        id
    }

    fn schedule(&mut self) -> Option<(TaskId, *mut u64, u64)> {
        let len = self.tasks.len();
        if len <= 1 {
            return None;
        }

        let mut next = None;
        for offset in 1..len {
            let idx = (self.current + offset) % len;
            if self.tasks[idx].state == TaskState::Ready {
                next = Some(idx);
                break;
            }
        }

        let next_idx = next?;
        let prev_idx = self.current;

        if self.tasks[prev_idx].state == TaskState::Running {
            self.tasks[prev_idx].state = TaskState::Ready;
        }
        self.tasks[next_idx].state = TaskState::Running;
        self.current = next_idx;

        let old_rsp = &mut self.tasks[prev_idx].rsp as *mut u64;
        let new_rsp = self.tasks[next_idx].rsp;
        Some((self.tasks[next_idx].id, old_rsp, new_rsp))
    }

    fn current_task(&self) -> TaskId {
        self.tasks
            .get(self.current)
            .map(|task| task.id)
            .unwrap_or(TaskId(0))
    }
}

