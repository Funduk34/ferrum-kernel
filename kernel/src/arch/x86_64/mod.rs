pub mod context;
pub mod gdt;
pub mod idt;
pub mod interrupts;
pub mod paging;
pub mod pic;
pub mod pit;
pub mod port;

use core::arch::asm;

pub fn init() {
    gdt::init();
    idt::init();
}

#[inline]
pub fn enable_interrupts() {
    unsafe {
        asm!("sti", options(nomem, nostack));
    }
}

#[inline]
pub fn halt_once() {
    unsafe {
        asm!("hlt", options(nomem, nostack, preserves_flags));
    }
}

pub fn halt_loop() -> ! {
    loop {
        halt_once();
    }
}
