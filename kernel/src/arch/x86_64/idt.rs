use core::arch::asm;
use core::cell::UnsafeCell;
use core::mem::size_of;

use crate::arch::x86_64::gdt::{
    CRITICAL_FAULT_IST_INDEX, DOUBLE_FAULT_IST_INDEX, KERNEL_CODE_SELECTOR,
};
use crate::arch::x86_64::interrupts;

const IDT_ENTRIES: usize = 256;
const INTERRUPT_GATE_ATTR: u8 = 0x8E;
const DEBUG_VECTOR: usize = 1;
const NMI_VECTOR: usize = 2;
const DOUBLE_FAULT_VECTOR: usize = 8;
const MACHINE_CHECK_VECTOR: usize = 18;

#[repr(transparent)]
struct SyncCell<T>(UnsafeCell<T>);

unsafe impl<T> Sync for SyncCell<T> {}

impl<T> SyncCell<T> {
    const fn new(value: T) -> Self {
        Self(UnsafeCell::new(value))
    }

    fn get(&self) -> *mut T {
        self.0.get()
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

const _: () = assert!(size_of::<IdtEntry>() == 16);

impl IdtEntry {
    const fn missing() -> Self {
        Self {
            offset_low: 0,
            selector: 0,
            ist: 0,
            type_attr: 0,
            offset_mid: 0,
            offset_high: 0,
            reserved: 0,
        }
    }

    fn new(handler: u64, ist: u8) -> Self {
        Self {
            offset_low: handler as u16,
            selector: KERNEL_CODE_SELECTOR,
            ist,
            type_attr: INTERRUPT_GATE_ATTR,
            offset_mid: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            reserved: 0,
        }
    }
}

#[repr(C, packed)]
struct DescriptorTablePointer {
    limit: u16,
    base: u64,
}

#[repr(C, align(16))]
struct Idt([IdtEntry; IDT_ENTRIES]);

static IDT: SyncCell<Idt> = SyncCell::new(Idt([IdtEntry::missing(); IDT_ENTRIES]));

pub fn init() {
    unsafe {
        let idt = &mut *IDT.get();
        let stubs = interrupts::exception_stub_table();
        for (vector, &stub) in stubs.iter().enumerate() {
            let ist = match vector {
                DOUBLE_FAULT_VECTOR => DOUBLE_FAULT_IST_INDEX,
                DEBUG_VECTOR | NMI_VECTOR | MACHINE_CHECK_VECTOR => CRITICAL_FAULT_IST_INDEX,
                _ => 0,
            };
            idt.0[vector] = IdtEntry::new(stub, ist);
        }

        let irq_stubs = interrupts::irq_stub_table();
        for (irq, &stub) in irq_stubs.iter().enumerate() {
            idt.0[32 + irq] = IdtEntry::new(stub, 0);
        }

        let idtr = DescriptorTablePointer {
            limit: (size_of::<Idt>() - 1) as u16,
            base: idt as *const Idt as u64,
        };

        asm!(
            "lidt [{idtr}]",
            idtr = in(reg) &idtr,
            options(readonly, nostack, preserves_flags),
        );
    }
}

