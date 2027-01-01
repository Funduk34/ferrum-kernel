use core::alloc::{GlobalAlloc, Layout};
use core::mem::{align_of, size_of};
use core::ptr::{self, NonNull};

use crate::memory::{FrameAllocator, MapError, PAGE_SIZE, PageFlags, PageMapper, VirtAddr};
use crate::sync::SpinLock;

pub const HEAP_START: u64 = 0xffff_a000_0000_0000;
pub const HEAP_SIZE: usize = 2 * 1024 * 1024;

#[repr(C)]
struct ListNode {
    size: usize,
    next: *mut ListNode,
}

unsafe impl Send for FreeListAllocator {}

pub struct FreeListAllocator {
    head: *mut ListNode,
    heap_start: usize,
    heap_end: usize,
    total_bytes: usize,
    used_bytes: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct HeapStats {
    pub total_bytes: usize,
    pub used_bytes: usize,
    pub free_bytes: usize,
    pub free_blocks: usize,
}

impl FreeListAllocator {
    pub const fn new() -> Self {
        Self {
            head: ptr::null_mut(),
            heap_start: 0,
            heap_end: 0,
            total_bytes: 0,
            used_bytes: 0,
        }
    }

    unsafe fn init(&mut self, heap_start: usize, heap_size: usize) {
        self.head = ptr::null_mut();
        self.heap_start = heap_start;
        self.heap_end = heap_start.checked_add(heap_size).expect("heap overflow");
        self.total_bytes = heap_size;
        self.used_bytes = 0;
        unsafe {
            self.add_free_region(heap_start, heap_size);
        }
    }

    fn size_align(layout: Layout) -> Option<(usize, usize)> {
        let min_align = align_of::<ListNode>();
        let min_size = size_of::<ListNode>();
        let aligned = layout.align_to(min_align).ok()?;
        let padded = aligned.pad_to_align();
        let size = align_up(padded.size().max(min_size), min_size)?;
        Some((size, padded.align()))
    }

    unsafe fn add_free_region(&mut self, addr: usize, size: usize) {
        let end = addr.checked_add(size).expect("heap free overflow");
        assert!(addr >= self.heap_start && end <= self.heap_end, "heap free out of bounds");

        let node_ptr = addr as *mut ListNode;
        let mut prev: *mut ListNode = ptr::null_mut();
        let mut curr = self.head;

        while !curr.is_null() && (curr as usize) < addr {
            prev = curr;
            curr = unsafe { (*curr).next };
        }

        if !prev.is_null() {
            let prev_end = (prev as usize) + unsafe { (*prev).size };
            assert!(prev_end <= addr, "heap double free or overlap");
        }
        if !curr.is_null() {
            assert!(end <= curr as usize, "heap double free or overlap");
        }

        unsafe {
            node_ptr.write(ListNode { size, next: curr });
        }

        if prev.is_null() {
            self.head = node_ptr;
        } else {
            unsafe {
                (*prev).next = node_ptr;
            }
        }

        unsafe {
            if !curr.is_null() && addr + size == curr as usize {
                (*node_ptr).size += (*curr).size;
                (*node_ptr).next = (*curr).next;
            }
            if !prev.is_null() && (prev as usize) + (*prev).size == addr {
                (*prev).size += (*node_ptr).size;
                (*prev).next = (*node_ptr).next;
            }
        }
    }

    fn find_region(&mut self, size: usize, align: usize) -> Option<usize> {
        let min_size = size_of::<ListNode>();
        let mut prev: *mut ListNode = ptr::null_mut();
        let mut curr = self.head;

        while !curr.is_null() {
            let region_start = curr as usize;
            let region_size = unsafe { (*curr).size };
            let region_end = region_start + region_size;
            let region_next = unsafe { (*curr).next };

            let Some(mut alloc_start) = align_up(region_start, align) else {
                prev = curr;
                curr = region_next;
                continue;
            };
            let mut front_size = alloc_start - region_start;
            if front_size != 0 && front_size < min_size {
                let Some(shifted) = region_start
                    .checked_add(min_size)
                    .and_then(|start| align_up(start, align))
                else {
                    prev = curr;
                    curr = region_next;
                    continue;
                };
                alloc_start = shifted;
                front_size = alloc_start - region_start;
            }

            if let Some(alloc_end) = alloc_start.checked_add(size)
                && alloc_end <= region_end
            {
                let excess_size = region_end - alloc_end;
                if excess_size == 0 || excess_size >= min_size {
                    let tail_ptr = if excess_size >= min_size {
                        let tail = alloc_end as *mut ListNode;
                        unsafe {
                            tail.write(ListNode {
                                size: excess_size,
                                next: region_next,
                            });
                        }
                        tail
                    } else {
                        region_next
                    };

                    if front_size >= min_size {
                        unsafe {
                            (*curr).size = front_size;
                            (*curr).next = tail_ptr;
                        }
                    } else if prev.is_null() {
                        self.head = tail_ptr;
                    } else {
                        unsafe {
                            (*prev).next = tail_ptr;
                        }
                    }

                    self.used_bytes += size;
                    return Some(alloc_start);
                }
            }

            prev = curr;
            curr = region_next;
        }

        None
    }

    fn stats(&self) -> HeapStats {
        let mut free_blocks = 0usize;
        let mut curr = self.head;
        while !curr.is_null() {
            free_blocks += 1;
            curr = unsafe { (*curr).next };
        }
        HeapStats {
            total_bytes: self.total_bytes,
            used_bytes: self.used_bytes,
            free_bytes: self.total_bytes.saturating_sub(self.used_bytes),
            free_blocks,
        }
    }
}

pub struct LockedHeap(SpinLock<FreeListAllocator>);

impl LockedHeap {
    pub const fn new() -> Self {
        Self(SpinLock::new(FreeListAllocator::new()))
    }
}

unsafe impl GlobalAlloc for LockedHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Some((size, align)) = FreeListAllocator::size_align(layout) else {
            return ptr::null_mut();
        };
        match self.0.lock().find_region(size, align) {
            Some(addr) => addr as *mut u8,
            None => ptr::null_mut(),
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if NonNull::new(ptr).is_none() {
            return;
        }
        let Some((size, _align)) = FreeListAllocator::size_align(layout) else {
            return;
        };
        let mut allocator = self.0.lock();
        unsafe {
            allocator.add_free_region(ptr as usize, size);
        }
        allocator.used_bytes = allocator.used_bytes.saturating_sub(size);
    }
}

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::new();

pub fn init(vmm: &mut impl PageMapper, pmm: &mut impl FrameAllocator) -> Result<(), MapError> {
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::NO_EXECUTE;
    let page_count = (HEAP_SIZE as u64) / PAGE_SIZE;

    for i in 0..page_count {
        let virt = VirtAddr::new(HEAP_START + i * PAGE_SIZE);
        let frame = pmm.alloc_frame().ok_or(MapError::FrameAllocationFailed)?;
        vmm.map_page(virt, frame, flags, pmm)?;
    }

    unsafe {
        ALLOCATOR.0.lock().init(HEAP_START as usize, HEAP_SIZE);
    }
    Ok(())
}

pub fn stats() -> HeapStats {
    ALLOCATOR.0.lock().stats()
}

fn align_up(addr: usize, align: usize) -> Option<usize> {
    addr.checked_add(align - 1).map(|v| v & !(align - 1))
}

