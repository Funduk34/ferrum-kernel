use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::x86_64::halt_once;
use crate::arch::x86_64::port::outb;

const PIT_BASE_HZ: u32 = 1_193_182;
const PIT_CHANNEL0_PORT: u16 = 0x40;
const PIT_COMMAND_PORT: u16 = 0x43;
const PIT_MODE_SQUARE_WAVE: u8 = 0x36;

static TICKS: AtomicU64 = AtomicU64::new(0);

pub fn init(hz: u32) {
    let divisor = (PIT_BASE_HZ / hz) as u16;
    unsafe {
        outb(PIT_COMMAND_PORT, PIT_MODE_SQUARE_WAVE);
        outb(PIT_CHANNEL0_PORT, (divisor & 0xFF) as u8);
        outb(PIT_CHANNEL0_PORT, (divisor >> 8) as u8);
    }
}

pub fn tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
}

pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

pub fn sleep_ticks(count: u64) {
    let target = ticks().saturating_add(count);
    while ticks() < target {
        halt_once();
    }
}

