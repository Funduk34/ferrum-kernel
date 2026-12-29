#[cfg(target_arch = "x86_64")]
pub mod x86_64;

#[cfg(target_arch = "x86_64")]
pub use x86_64::{
    disable_interrupts, enable_interrupts, halt_loop, init, interrupts_enabled, restore_interrupts,
};
