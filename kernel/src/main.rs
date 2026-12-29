#![no_std]
#![no_main]

extern crate alloc;

mod arch;
mod drivers;
mod memory;
mod sync;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::panic::PanicInfo;
use limine::BaseRevision;
use limine::framebuffer::Framebuffer;
use limine::request::{
    FramebufferRequest, HhdmRequest, MemoryMapRequest, RequestsEndMarker, RequestsStartMarker,
};

use crate::arch::halt_loop;
use crate::arch::x86_64::{pic, pit};
use crate::drivers::SerialDevice;
use crate::drivers::serial::{COM1_PORT, Uart16550};
use crate::memory::heap;
use crate::memory::pmm::BitmapFrameAllocator;
use crate::memory::vmm::OffsetPageTable;
use crate::memory::{FrameAllocator, PAGE_SIZE, PageFlags, PageMapper, PhysFrame, VirtAddr};

#[used]
#[unsafe(link_section = ".limine_requests_start")]
static _START_MARKER: RequestsStartMarker = RequestsStartMarker::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static BASE_REVISION: BaseRevision = BaseRevision::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static HHDM_REQUEST: HhdmRequest = HhdmRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static MEMORY_MAP_REQUEST: MemoryMapRequest = MemoryMapRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static FRAMEBUFFER_REQUEST: FramebufferRequest = FramebufferRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests_end")]
static _END_MARKER: RequestsEndMarker = RequestsEndMarker::new();

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut serial = Uart16550::new(COM1_PORT);
    serial.init();
    let _ = writeln!(serial, "ferrum kernel started");

    assert!(BASE_REVISION.is_supported());
    if let Some(rev) = BASE_REVISION.loaded_revision() {
        let _ = writeln!(serial, "limine base revision: {rev}");
    }

    arch::init();
    let _ = writeln!(serial, "gdt/tss/idt initialized");

    let hhdm_offset = HHDM_REQUEST.get_response().expect("missing hhdm").offset();
    let mmap = MEMORY_MAP_REQUEST
        .get_response()
        .expect("missing memory map");
    let _ = writeln!(serial, "hhdm offset: {hhdm_offset:#x}");
    let _ = writeln!(serial, "memory map entries: {}", mmap.entries().len());

    let mut pmm = BitmapFrameAllocator::init(mmap.entries(), hhdm_offset)
        .expect("pmm initialization failed");
    let _ = writeln!(
        serial,
        "pmm: usable={} MiB ({} frames), free={}, used={}, bitmap={} bytes @ {:#x}",
        pmm.usable_bytes() / (1024 * 1024),
        pmm.usable_frames(),
        pmm.free_frames(),
        pmm.used_frames(),
        pmm.bitmap_bytes(),
        pmm.bitmap_phys().as_u64(),
    );
    pmm_self_test(&mut pmm, &mut serial);

    let mut vmm = unsafe { OffsetPageTable::active(hhdm_offset) };
    let _ = writeln!(serial, "vmm: pml4 @ {:#x}", vmm.pml4_address().as_u64());
    vmm_self_test(&mut vmm, &mut pmm, &mut serial);

    heap::init(&mut vmm, &mut pmm).expect("heap initialization failed");
    let initial = heap::stats();
    let _ = writeln!(
        serial,
        "heap: start={:#x}, total={} KiB, free={} KiB, blocks={}",
        heap::HEAP_START,
        initial.total_bytes / 1024,
        initial.free_bytes / 1024,
        initial.free_blocks,
    );
    heap_self_test(&mut serial);

    pic::remap();
    pit::init(100);
    pic::unmask(0);
    arch::enable_interrupts();
    let _ = writeln!(serial, "interrupts enabled (pic 32..47, pit=100 Hz)");
    pit::sleep_ticks(10);
    let _ = writeln!(serial, "pit self-test ok (ticks={})", pit::ticks());

    if let Some(response) = FRAMEBUFFER_REQUEST.get_response()
        && let Some(fb) = response.framebuffers().next()
    {
        let _ = writeln!(
            serial,
            "framebuffer: {}x{} {}bpp",
            fb.width(),
            fb.height(),
            fb.bpp()
        );
        draw_boot_screen(&fb);
    }

    halt_loop();
}

fn pmm_self_test(pmm: &mut BitmapFrameAllocator, serial: &mut Uart16550) {
    let initial_free = pmm.free_frames();
    let a = pmm.alloc_frame().expect("alloc frame a failed");
    let b = pmm.alloc_frame().expect("alloc frame b failed");
    assert_ne!(a, b);
    assert!(a.start_address().is_aligned(PAGE_SIZE));
    assert!(b.start_address().is_aligned(PAGE_SIZE));
    assert_eq!(PhysFrame::from_start_address(a.start_address()), Some(a));
    pmm.dealloc_frame(a);
    let c = pmm.alloc_frame().expect("alloc frame c failed");
    assert_eq!(c, a);
    pmm.dealloc_frame(b);
    pmm.dealloc_frame(c);
    assert_eq!(pmm.free_frames(), initial_free);
    let _ = writeln!(
        serial,
        "pmm self-test ok (a={:#x}, b={:#x}, reused={:#x})",
        a.start_address().as_u64(),
        b.start_address().as_u64(),
        c.start_address().as_u64(),
    );
}

fn vmm_self_test(
    vmm: &mut OffsetPageTable,
    pmm: &mut BitmapFrameAllocator,
    serial: &mut Uart16550,
) {
    let kernel_virt = VirtAddr::new(0xffff_ffff_8000_0000);
    let kernel_phys = vmm
        .translate(kernel_virt)
        .expect("kernel base translation failed");

    let test_virt = VirtAddr::new(0xffff_9000_0000_0000);
    assert_eq!(vmm.translate(test_virt), None);

    let frame = pmm.alloc_frame().expect("alloc frame for vmm failed");
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::NO_EXECUTE;
    vmm.map_page(test_virt, frame, flags, pmm)
        .expect("map_page failed");
    assert_eq!(vmm.translate(test_virt), Some(frame.start_address()));

    let magic: u64 = 0xCAFE_BABE_1234_5678;
    let ptr = test_virt.as_u64() as *mut u64;
    let read_back = unsafe {
        ptr.write_volatile(magic);
        ptr.read_volatile()
    };
    assert_eq!(read_back, magic);

    let unmapped = vmm.unmap_page(test_virt).expect("unmap_page failed");
    assert_eq!(unmapped, frame);
    assert_eq!(vmm.translate(test_virt), None);
    pmm.dealloc_frame(frame);

    let _ = writeln!(
        serial,
        "vmm self-test ok (kernel={:#x}, mapped={:#x}->{:#x}, value={:#x})",
        kernel_phys.as_u64(),
        test_virt.as_u64(),
        frame.start_address().as_u64(),
        read_back,
    );
}

fn heap_self_test(serial: &mut Uart16550) {
    let peak_used: usize;
    let vec_sum: u64;
    let text_len: usize;
    let boxed_value: u64;

    {
        let boxed = Box::new(0xDEAD_BEEF_CAFE_BABEu64);
        let mut numbers = Vec::new();
        for i in 0u64..64 {
            numbers.push(i);
        }
        let text = String::from("ferrum heap allocator ok");

        boxed_value = *boxed;
        vec_sum = numbers.iter().sum();
        text_len = text.len();
        assert_eq!(boxed_value, 0xDEAD_BEEF_CAFE_BABE);
        assert_eq!(vec_sum, 2016);
        assert_eq!(text, "ferrum heap allocator ok");

        let during = heap::stats();
        assert!(during.used_bytes > 0);
        peak_used = during.used_bytes;
    }

    let after = heap::stats();
    assert_eq!(after.used_bytes, 0);
    assert_eq!(after.free_bytes, after.total_bytes);
    assert_eq!(after.free_blocks, 1);

    let _ = writeln!(
        serial,
        "heap self-test ok (box={:#x}, vec_sum={}, str_len={}, peak_used={}, after_used={}, blocks={})",
        boxed_value, vec_sum, text_len, peak_used, after.used_bytes, after.free_blocks,
    );
}

fn pack_rgb(fb: &Framebuffer<'_>, r: u8, g: u8, b: u8) -> u32 {
    ((r as u32) << fb.red_mask_shift())
        | ((g as u32) << fb.green_mask_shift())
        | ((b as u32) << fb.blue_mask_shift())
}

fn draw_boot_screen(fb: &Framebuffer<'_>) {
    if fb.bpp() != 32 {
        return;
    }

    let width = fb.width() as usize;
    let height = fb.height() as usize;
    let pitch = fb.pitch() as usize;
    let base = fb.addr();
    let bg = pack_rgb(fb, 0x12, 0x15, 0x1c);
    let accent = pack_rgb(fb, 0xc8, 0x4b, 0x24);

    let rect_x0 = width / 4;
    let rect_x1 = width - rect_x0;
    let rect_y0 = height / 2 - 24;
    let rect_y1 = height / 2 + 24;

    for y in 0..height {
        let row = unsafe { base.add(y * pitch) as *mut u32 };
        let in_y = y >= rect_y0 && y < rect_y1;
        for x in 0..width {
            let color = if in_y && x >= rect_x0 && x < rect_x1 {
                accent
            } else {
                bg
            };
            unsafe {
                row.add(x).write_volatile(color);
            }
        }
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let mut serial = Uart16550::new(COM1_PORT);
    let _ = writeln!(serial, "panic: {info}");
    halt_loop();
}
