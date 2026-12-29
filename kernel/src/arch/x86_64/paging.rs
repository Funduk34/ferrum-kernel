use core::arch::asm;

#[inline]
pub fn read_cr3() -> u64 {
    let value: u64;
    unsafe {
        asm!(
            "mov {out}, cr3",
            out = out(reg) value,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

#[inline]
pub unsafe fn write_cr3(phys: u64) {
    unsafe {
        asm!(
            "mov cr3, {val}",
            val = in(reg) phys,
            options(nostack, preserves_flags),
        );
    }
}

#[inline]
pub fn invlpg(addr: u64) {
    unsafe {
        asm!(
            "invlpg [{addr}]",
            addr = in(reg) addr,
            options(nostack, preserves_flags),
        );
    }
}
