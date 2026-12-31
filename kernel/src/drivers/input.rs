use crate::abi::InputEvent;
use crate::sync::SpinLock;

const QUEUE_CAPACITY: usize = 128;

struct EventQueue {
    items: [InputEvent; QUEUE_CAPACITY],
    head: usize,
    tail: usize,
    count: usize,
}

impl EventQueue {
    const fn new() -> Self {
        Self {
            items: [InputEvent::Quit; QUEUE_CAPACITY],
            head: 0,
            tail: 0,
            count: 0,
        }
    }

    fn push(&mut self, event: InputEvent) {
        if matches!(event, InputEvent::PointerMove { .. }) && self.count > 0 {
            let last = (self.head + QUEUE_CAPACITY - 1) % QUEUE_CAPACITY;
            if matches!(self.items[last], InputEvent::PointerMove { .. }) {
                self.items[last] = event;
                return;
            }
        }
        if self.count == QUEUE_CAPACITY {
            return;
        }
        self.items[self.head] = event;
        self.head = (self.head + 1) % QUEUE_CAPACITY;
        self.count += 1;
    }

    fn pop(&mut self) -> Option<InputEvent> {
        if self.count == 0 {
            return None;
        }
        let event = self.items[self.tail];
        self.tail = (self.tail + 1) % QUEUE_CAPACITY;
        self.count -= 1;
        Some(event)
    }

    fn clear(&mut self) {
        self.head = 0;
        self.tail = 0;
        self.count = 0;
    }
}

static EVENTS: SpinLock<EventQueue> = SpinLock::new(EventQueue::new());

pub fn push(event: InputEvent) {
    EVENTS.lock().push(event);
}

pub fn pop() -> Option<InputEvent> {
    EVENTS.lock().pop()
}

pub fn clear() {
    EVENTS.lock().clear();
}
