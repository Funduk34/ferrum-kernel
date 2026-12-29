use core::arch::asm;
use core::cell::UnsafeCell;
use core::mem::size_of;

pub const KERNEL_CODE_SELECTOR: u16 = 0x08;
pub const KERNEL_DATA_SELECTOR: u16 = 0x10;
pub const TSS_SELECTOR: u16 = 0x18;
pub const DOUBLE_FAULT_IST_INDEX: u8 = 1;

const DOUBLE_FAULT_STACK_SIZE: usize = 16 * 1024;
const KERNEL_CODE_DESC: u64 = 0x00AF_9A00_0000_FFFF;
const KERNEL_DATA_DESC: u64 = 0x00CF_9200_0000_FFFF;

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

#[repr(C, align(16))]
struct AlignedStack([u8; DOUBLE_FAULT_STACK_SIZE]);

#[repr(C, packed)]
struct Tss {
    reserved0: u32,
    rsp: [u64; 3],
    reserved1: u64,
    ist: [u64; 7],
    reserved2: u64,
    reserved3: u16,
    iomap_base: u16,
}

const _: () = assert!(size_of::<Tss>() == 104);

impl Tss {
    const fn new() -> Self {
        Self {
            reserved0: 0,
            rsp: [0; 3],
            reserved1: 0,
            ist: [0; 7],
            reserved2: 0,
            reserved3: 0,
            iomap_base: size_of::<Self>() as u16,
        }
    }
}

#[repr(C, align(8))]
struct Gdt {
    null: u64,
    kernel_code: u64,
    kernel_data: u64,
    tss_low: u64,
    tss_high: u64,
}

#[repr(C, packed)]
struct DescriptorTablePointer {
    limit: u16,
    base: u64,
}

static DOUBLE_FAULT_STACK: SyncCell<AlignedStack> =
    SyncCell::new(AlignedStack([0; DOUBLE_FAULT_STACK_SIZE]));

static TSS: SyncCell<Tss> = SyncCell::new(Tss::new());

static GDT: SyncCell<Gdt> = SyncCell::new(Gdt {
    null: 0,
    kernel_code: KERNEL_CODE_DESC,
    kernel_data: KERNEL_DATA_DESC,
    tss_low: 0,
    tss_high: 0,
});

fn encode_tss_descriptor(base: u64, limit: u64) -> (u64, u64) {
    let low = (limit & 0xFFFF)
        | ((base & 0x00FF_FFFF) << 16)
        | (0x89u64 << 40)
        | (((limit >> 16) & 0x0F) << 48)
        | (((base >> 24) & 0xFF) << 56);
    let high = base >> 32;
    (low, high)
}

pub fn init() {
    unsafe {
        let stack_start = DOUBLE_FAULT_STACK.get() as u64;
        let stack_end = stack_start + DOUBLE_FAULT_STACK_SIZE as u64;
        let tss = &mut *TSS.get();
        tss.ist[(DOUBLE_FAULT_IST_INDEX - 1) as usize] = stack_end;

        let tss_base = tss as *const Tss as u64;
        let tss_limit = (size_of::<Tss>() - 1) as u64;
        let (tss_low, tss_high) = encode_tss_descriptor(tss_base, tss_limit);

        let gdt = &mut *GDT.get();
        gdt.tss_low = tss_low;
        gdt.tss_high = tss_high;

        let gdtr = DescriptorTablePointer {
            limit: (size_of::<Gdt>() - 1) as u16,
            base: gdt as *const Gdt as u64,
        };

        asm!(
            "lgdt [{gdtr}]",
            "push {code_sel}",
            "lea rax, [rip + 2f]",
            "push rax",
            "retfq",
            "2:",
            "mov ax, {data_sel}",
            "mov ds, ax",
            "mov es, ax",
            "mov fs, ax",
            "mov gs, ax",
            "mov ss, ax",
            gdtr = in(reg) &gdtr,
            code_sel = const KERNEL_CODE_SELECTOR as u64,
            data_sel = const KERNEL_DATA_SELECTOR,
            out("rax") _,
            options(preserves_flags),
        );

        asm!(
            "ltr ax",
            in("ax") TSS_SELECTOR,
            options(nomem, nostack, preserves_flags),
        );
    }
}

