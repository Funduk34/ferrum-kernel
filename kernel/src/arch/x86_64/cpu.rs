use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::x86_64::msr::{EFER_NXE, IA32_EFER, IA32_PAT, rdmsr, wrmsr};

const CR0_WP: u64 = 1 << 16;
const CR4_SMEP: u64 = 1 << 20;
const CR4_SMAP: u64 = 1 << 21;
const CPUID_LEAF1_PAT: u32 = 1 << 16;
const CPUID_LEAF7_SMEP: u32 = 1 << 7;
const CPUID_LEAF7_SMAP: u32 = 1 << 20;
const CPUID_EXT_NX: u32 = 1 << 20;
const PAT_WC: u64 = 0x01;

static SMAP_ENABLED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug)]
pub struct ProtectionStatus {
    pub wp: bool,
    pub smep: bool,
    pub smap: bool,
    pub pat: bool,
}

fn cpuid(leaf: u32, subleaf: u32) -> (u32, u32, u32, u32) {
    let eax: u32;
    let ebx: u32;
    let ecx: u32;
    let edx: u32;
    unsafe {
        asm!(
            "push rbx",
            "cpuid",
            "mov {ebx_out:e}, ebx",
            "pop rbx",
            inout("eax") leaf => eax,
            inout("ecx") subleaf => ecx,
            ebx_out = out(reg) ebx,
            lateout("edx") edx,
            options(nomem, preserves_flags),
        );
    }
    (eax, ebx, ecx, edx)
}

fn read_cr0() -> u64 {
    let value: u64;
    unsafe {
        asm!(
            "mov {out}, cr0",
            out = out(reg) value,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

unsafe fn write_cr0(value: u64) {
    unsafe {
        asm!(
            "mov cr0, {val}",
            val = in(reg) value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

fn read_cr4() -> u64 {
    let value: u64;
    unsafe {
        asm!(
            "mov {out}, cr4",
            out = out(reg) value,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

unsafe fn write_cr4(value: u64) {
    unsafe {
        asm!(
            "mov cr4, {val}",
            val = in(reg) value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

pub fn init_protections() -> ProtectionStatus {
    let (max_ext, _, _, _) = cpuid(0x8000_0000, 0);
    if max_ext >= 0x8000_0001 {
        let (_, _, _, edx) = cpuid(0x8000_0001, 0);
        if (edx & CPUID_EXT_NX) != 0 {
            unsafe {
                wrmsr(IA32_EFER, rdmsr(IA32_EFER) | EFER_NXE);
            }
        }
    }

    unsafe {
        write_cr0(read_cr0() | CR0_WP);
    }

    let (max_leaf, _, _, _) = cpuid(0, 0);
    let has_pat = if max_leaf >= 1 {
        let (_, _, _, edx) = cpuid(1, 0);
        (edx & CPUID_LEAF1_PAT) != 0
    } else {
        false
    };
    if has_pat {
        unsafe {
            let pat = (rdmsr(IA32_PAT) & !(0xFFu64 << 32)) | (PAT_WC << 32);
            wrmsr(IA32_PAT, pat);
        }
    }

    let (has_smep, has_smap) = if max_leaf >= 7 {
        let (_, ebx, _, _) = cpuid(7, 0);
        (
            (ebx & CPUID_LEAF7_SMEP) != 0,
            (ebx & CPUID_LEAF7_SMAP) != 0,
        )
    } else {
        (false, false)
    };

    let mut cr4 = read_cr4();
    if has_smep {
        cr4 |= CR4_SMEP;
    }
    if has_smap {
        cr4 |= CR4_SMAP;
    }
    if has_smep || has_smap {
        unsafe {
            write_cr4(cr4);
        }
    }

    SMAP_ENABLED.store(has_smap, Ordering::Release);

    ProtectionStatus {
        wp: (read_cr0() & CR0_WP) != 0,
        smep: has_smep && (read_cr4() & CR4_SMEP) != 0,
        smap: has_smap && (read_cr4() & CR4_SMAP) != 0,
        pat: has_pat,
    }
}

#[inline]
pub fn clear_ac() {
    if SMAP_ENABLED.load(Ordering::Acquire) {
        unsafe {
            asm!("clac", options(nostack));
        }
    }
}

#[inline]
pub unsafe fn copy_from_user_unchecked(dst: *mut u8, src: *const u8, len: usize) {
    if SMAP_ENABLED.load(Ordering::Acquire) {
        unsafe {
            asm!(
                "stac",
                "cld",
                "rep movsb",
                "clac",
                inout("rdi") dst => _,
                inout("rsi") src => _,
                inout("rcx") len => _,
                options(nostack),
            );
        }
    } else {
        unsafe {
            core::ptr::copy_nonoverlapping(src, dst, len);
        }
    }
}

#[inline]
pub unsafe fn copy_to_user_unchecked(dst: *mut u8, src: *const u8, len: usize) {
    if SMAP_ENABLED.load(Ordering::Acquire) {
        unsafe {
            asm!(
                "stac",
                "cld",
                "rep movsb",
                "clac",
                inout("rdi") dst => _,
                inout("rsi") src => _,
                inout("rcx") len => _,
                options(nostack),
            );
        }
    } else {
        unsafe {
            core::ptr::copy_nonoverlapping(src, dst, len);
        }
    }
}
