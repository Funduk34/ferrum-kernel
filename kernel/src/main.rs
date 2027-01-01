#![no_std]
#![no_main]

extern crate alloc;

mod abi;
mod arch;
mod drivers;
mod elf;
mod memory;
mod process;
mod scheduler;
mod sync;
mod user;
mod vfs;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::panic::PanicInfo;
use limine::BaseRevision;
use limine::request::{
    FramebufferRequest, HhdmRequest, MemoryMapRequest, ModuleRequest, RequestsEndMarker,
    RequestsStartMarker,
};

use crate::abi::PixelFormat;
use crate::arch::halt_loop;
use crate::arch::x86_64::syscall::FbTarget;
use crate::arch::x86_64::{cpu, halt_once, pic, pit, syscall};
use crate::drivers::framebuffer::FramebufferConsole;
use crate::drivers::keyboard::Ps2Keyboard;
use crate::drivers::serial::{COM1_PORT, Uart16550};
use crate::drivers::{DisplayConsole, InputDevice, SerialDevice, input, mouse, rtc};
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
#[unsafe(link_section = ".limine_requests")]
static MODULE_REQUEST: ModuleRequest = ModuleRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests_end")]
static _END_MARKER: RequestsEndMarker = RequestsEndMarker::new();

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut serial = Uart16550::new(COM1_PORT);
    serial.init();
    let _ = writeln!(serial, "ferrum kernel started");

    assert!(BASE_REVISION.is_supported());
    let base_rev = BASE_REVISION.loaded_revision().unwrap_or(0);
    let _ = writeln!(serial, "limine base revision: {base_rev}");

    arch::init();
    let cpu_sec = cpu::init_protections();
    let _ = writeln!(serial, "gdt/tss/idt initialized");
    let _ = writeln!(
        serial,
        "cpu protect: wp={} smep={} smap={} pat={}",
        cpu_sec.wp, cpu_sec.smep, cpu_sec.smap, cpu_sec.pat
    );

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

    let mut keyboard = Ps2Keyboard::new();
    keyboard.flush();
    let fb_response = FRAMEBUFFER_REQUEST
        .get_response()
        .and_then(|response| response.framebuffers().next());
    let (mouse_w, mouse_h) = fb_response
        .as_ref()
        .map(|fb| (fb.width() as u32, fb.height() as u32))
        .unwrap_or((1280, 800));
    let (mouse_ok, mouse_wheel) = mouse::init(mouse_w, mouse_h);
    pic::remap();
    pit::init(100);
    pic::unmask(0);
    pic::unmask(1);
    if mouse_ok {
        pic::unmask(12);
    }
    arch::enable_interrupts();
    let _ = writeln!(
        serial,
        "interrupts enabled (pic 32..47, pit=100 Hz, ps2 irq1, mouse={mouse_ok}, wheel={mouse_wheel})"
    );
    pit::sleep_ticks(10);
    let _ = writeln!(serial, "pit self-test ok (ticks={})", pit::ticks());

    scheduler_self_test(&mut vmm, &mut pmm, hhdm_offset, &mut serial);
    vfs_self_test(&mut serial);

    let fb_target = fb_response.as_ref().and_then(|fb| {
        if fb.bpp() != 32 {
            return None;
        }
        let width = u32::try_from(fb.width()).ok()?;
        let height = u32::try_from(fb.height()).ok()?;
        let pitch_bytes = u32::try_from(fb.pitch()).ok()?;
        if width == 0 || height == 0 || pitch_bytes < width.checked_mul(4)? || !pitch_bytes.is_multiple_of(4) {
            return None;
        }
        let red_shift = fb.red_mask_shift();
        let green_shift = fb.green_mask_shift();
        let blue_shift = fb.blue_mask_shift();
        if red_shift >= 32 || green_shift >= 32 || blue_shift >= 32 {
            return None;
        }
        if cpu_sec.pat {
            let fb_bytes = (fb.height() as usize).saturating_mul(fb.pitch() as usize);
            let wc_pages = vmm.set_write_combining(fb.addr() as u64, fb_bytes);
            let _ = writeln!(serial, "framebuffer wc enabled ({wc_pages} entries)");
        }
        Some(FbTarget {
            addr: fb.addr() as usize,
            width,
            height,
            pitch_bytes,
            red_shift,
            green_shift,
            blue_shift,
            format: PixelFormat::Xrgb8888,
        })
    });

    syscall::init(hhdm_offset, fb_target);
    process::init_bootstrap(hhdm_offset, vmm.pml4_address().as_u64());
    let now = rtc::read_wallclock();
    let _ = writeln!(
        serial,
        "rtc: {:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        now.year, now.month, now.day, now.hour, now.minute, now.second
    );
    let frames_before_user = pmm.free_frames();
    let (ring3_exit, user_pml4_a) = user::run_ring3_self_test(&vmm, &mut pmm, hhdm_offset);
    assert_eq!(ring3_exit, 42);
    assert_ne!(user_pml4_a, vmm.pml4_address().as_u64());
    let _ = writeln!(
        serial,
        "ring3 self-test ok (exit_code={ring3_exit}, pml4={user_pml4_a:#x})"
    );

    let (fault_exit, user_pml4_b) = user::run_ring3_fault_test(&vmm, &mut pmm, hhdm_offset);
    assert_eq!(fault_exit, 142);
    assert_eq!(pmm.free_frames(), frames_before_user);
    let _ = writeln!(
        serial,
        "ring3 fault containment ok (exit_code={fault_exit}, pml4={user_pml4_b:#x}, leaked_frames=0)"
    );

    if let Some(module_response) = MODULE_REQUEST.get_response()
        && let Some(module) = module_response.modules().first()
    {
        let module_bytes = unsafe {
            core::slice::from_raw_parts(module.addr(), module.size() as usize)
        };
        let _ = writeln!(serial, "module found: {} bytes", module_bytes.len());
        let elf_bytes = if vfs::tar::is_tar_archive(module_bytes) {
            match vfs::mount_initrd(module_bytes) {
                Ok(count) => {
                    let _ = writeln!(serial, "initrd mounted ({count} entries)");
                    vfs::lookup("desktop")
                        .or_else(|| vfs::lookup("boot/desktop"))
                        .map(|entry| entry.data)
                }
                Err(err) => {
                    let _ = writeln!(serial, "initrd error: {err:?}");
                    None
                }
            }
        } else {
            Some(module_bytes)
        };
        if let Some(target_elf) = elf_bytes {
            let frames_before_elf = pmm.free_frames();
            let kernel_cr3 = vmm.pml4_address().as_u64();
            let _ = writeln!(serial, "starting init process (kernel_cr3={kernel_cr3:#x})");
            process::attach_kernel_memory(vmm, pmm, hhdm_offset);
            input::clear();
            match process::spawn_elf("desktop", target_elf, 0) {
                Ok(pid) => {
                    let code = process::wait_pid(pid).unwrap_or(u64::MAX);
                    let leaked = frames_before_elf.saturating_sub(process::free_frames());
                    let _ = writeln!(
                        serial,
                        "elf module exited (pid={pid}, code={code}, leaked_frames={leaked})"
                    );
                    halt_loop();
                }
                Err(err) => {
                    let _ = writeln!(serial, "elf module error: {err:?}");
                    halt_loop();
                }
            }
        }
    }

    let mut console = fb_response.and_then(|fb| {
        let _ = writeln!(
            serial,
            "framebuffer: {}x{} {}bpp",
            fb.width(),
            fb.height(),
            fb.bpp()
        );
        FramebufferConsole::new(&fb)
    });

    if let Some(con) = console.as_mut() {
        con.set_fg(0xc8, 0x4b, 0x24);
        let _ = writeln!(con, "ferrum-kernel v1.0.0 (x86_64)");
        con.set_fg(0xe6, 0xe9, 0xf0);
        let _ = writeln!(con, "limine: base revision {base_rev}");
        let _ = writeln!(con, "arch:   gdt/tss/idt ready");
        let _ = writeln!(con, "pmm:    {} MiB usable", pmm.usable_bytes() / (1024 * 1024));
        let _ = writeln!(con, "vmm:    pml4 @ {:#x}", vmm.pml4_address().as_u64());
        let _ = writeln!(con, "heap:   {} KiB ready", initial.total_bytes / 1024);
        let _ = writeln!(con, "irq:    pic 32..47, pit 100 Hz, ps/2 ready");
        let _ = writeln!(con, "sched:  round-robin ready (task {})", scheduler::current_task().0);
        let _ = writeln!(con, "user:   ring3 syscall ok (exit={ring3_exit})");
        let _ = writeln!(con, "sec:    irq-lock, uptr-check, fault-iso ({fault_exit})");
        let _ = writeln!(
            con,
            "cpu:    wp={} smep={} smap={}",
            cpu_sec.wp, cpu_sec.smep, cpu_sec.smap
        );
        let _ = writeln!(con);
        con.set_fg(0xc8, 0x4b, 0x24);
        let _ = write!(con, "> ");
        con.set_fg(0xe6, 0xe9, 0xf0);
    }

    let _ = writeln!(serial, "console ready");

    loop {
        while let Some(ch) = keyboard.poll_char() {
            match ch {
                '\n' => {
                    let _ = writeln!(serial);
                    if let Some(con) = console.as_mut() {
                        con.put_char('\n');
                        con.set_fg(0xc8, 0x4b, 0x24);
                        let _ = write!(con, "> ");
                        con.set_fg(0xe6, 0xe9, 0xf0);
                    }
                }
                '\x08' => {
                    let _ = write!(serial, "\x08 \x08");
                    if let Some(con) = console.as_mut() {
                        con.put_char('\x08');
                    }
                }
                _ => {
                    serial.write_byte(ch as u8);
                    if let Some(con) = console.as_mut() {
                        con.put_char(ch);
                    }
                }
            }
        }
        halt_once();
    }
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

fn task_a() {
    let mut serial = Uart16550::new(COM1_PORT);
    for step in 1..=3 {
        let _ = writeln!(
            serial,
            "task {} (a): step {}",
            scheduler::current_task().0,
            step
        );
        scheduler::yield_now();
    }
}

fn task_b() {
    let mut serial = Uart16550::new(COM1_PORT);
    for step in 1..=3 {
        let _ = writeln!(
            serial,
            "task {} (b): step {}",
            scheduler::current_task().0,
            step
        );
        scheduler::yield_now();
    }
}

fn scheduler_self_test(
    vmm: &mut OffsetPageTable,
    pmm: &mut BitmapFrameAllocator,
    hhdm_offset: u64,
    serial: &mut Uart16550,
) {
    scheduler::init();
    let (id_a, guard_a) = scheduler::spawn(task_a, vmm, pmm, hhdm_offset);
    let (id_b, guard_b) = scheduler::spawn(task_b, vmm, pmm, hhdm_offset);
    assert_eq!(vmm.translate(VirtAddr::new(guard_a)), None);
    assert_eq!(vmm.translate(VirtAddr::new(guard_b)), None);
    assert!(vmm.translate(VirtAddr::new(guard_a + PAGE_SIZE)).is_some());
    assert!(vmm.translate(VirtAddr::new(guard_b + PAGE_SIZE)).is_some());
    let _ = writeln!(
        serial,
        "scheduler spawned tasks {} and {} (guards={:#x}, {:#x})",
        id_a.0, id_b.0, guard_a, guard_b
    );
    while scheduler::has_ready_tasks() {
        scheduler::yield_now();
    }
    let _ = writeln!(
        serial,
        "scheduler self-test ok (current={})",
        scheduler::current_task().0
    );
}

fn vfs_self_test(serial: &mut Uart16550) {
    use crate::vfs::Vfs;
    const NAME: &[u8] = b"hello.txt";
    const CONTENT: &[u8] = b"ferrum vfs ok";
    const ARCHIVE: [u8; 1536] = {
        let mut buf = [0u8; 1536];
        let mut i = 0;
        while i < NAME.len() {
            buf[i] = NAME[i];
            i += 1;
        }
        buf[100] = b'0';
        buf[101] = b'6';
        buf[102] = b'4';
        buf[103] = b'4';
        buf[124] = b'0';
        buf[125] = b'1';
        buf[126] = b'5';
        buf[156] = b'0';
        buf[257] = b'u';
        buf[258] = b's';
        buf[259] = b't';
        buf[260] = b'a';
        buf[261] = b'r';
        let mut csum = 0usize;
        let mut j = 0;
        while j < 512 {
            csum += if j >= 148 && j < 156 {
                b' ' as usize
            } else {
                buf[j] as usize
            };
            j += 1;
        }
        let mut p = 148;
        while p < 154 {
            buf[p] = b'0';
            p += 1;
        }
        let mut pos = 153;
        let mut tmp = csum;
        loop {
            buf[pos] = b'0' + (tmp % 8) as u8;
            tmp /= 8;
            if tmp == 0 || pos == 148 {
                break;
            }
            pos -= 1;
        }
        buf[154] = 0;
        buf[155] = b' ';
        let mut k = 0;
        while k < CONTENT.len() {
            buf[512 + k] = CONTENT[k];
            k += 1;
        }
        buf
    };

    assert!(vfs::tar::is_tar_archive(&ARCHIVE));
    let fs = vfs::tar::TarVfs::parse(&ARCHIVE).expect("tar parse failed");
    let entry = fs.lookup("hello.txt").expect("tar lookup failed");
    let mut out = [0u8; 32];
    let got = fs.read_at(&entry, 0, &mut out);
    assert_eq!(&out[..got], CONTENT);
    let mut dir_entries = Vec::new();
    fs.list_dir("/", &mut dir_entries);
    assert_eq!(dir_entries.len(), 1);
    assert_eq!(dir_entries[0].name, "hello.txt");
    let ram_h = vfs::create_file("notes/test.txt").expect("ramfs create failed");
    let (ram_h, wrote) = vfs::write_handle(ram_h, 0, b"pulse notes ok").expect("ramfs write failed");
    assert_eq!(wrote, 14);
    let mut ram_buf = [0u8; 32];
    let read_n = vfs::read_handle(ram_h, 0, &mut ram_buf);
    assert_eq!(&ram_buf[..read_n], b"pulse notes ok");
    let mut ram_list = Vec::new();
    vfs::list_dir("notes", &mut ram_list);
    assert_eq!(ram_list.len(), 1);
    assert_eq!(ram_list[0].name, "test.txt");
    assert!(vfs::create_file("../escape.txt").is_err());
    vfs::unlink_path("notes/test.txt").expect("ramfs unlink failed");
    assert!(vfs::open_path("notes/test.txt").is_none());
    assert_eq!(vfs::ramfs_bytes_used(), 0);
    let _ = writeln!(
        serial,
        "vfs self-test ok (ustar entries={}, bytes={got}, ramfs rw/unlink ok)",
        dir_entries.len()
    );
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    arch::disable_interrupts();
    let mut serial = Uart16550::new(COM1_PORT);
    let _ = writeln!(serial, "panic: {info}");
    halt_loop();
}
