pub mod gdt;
pub mod idt;
pub mod interrupts;
pub mod paging;
pub mod port;

use core::arch::asm;

pub fn init() {
    gdt::init();
    idt::init();
}

pub fn halt_loop() -> ! {
    loop {
        unsafe {
            asm!("hlt", options(nomem, nostack, preserves_flags));
        }
    }
}
