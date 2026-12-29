pub mod pmm;

pub const PAGE_SIZE: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(transparent)]
pub struct PhysAddr(pub u64);

impl PhysAddr {
    pub const fn new(addr: u64) -> Self {
        Self(addr)
    }

    pub const fn as_u64(self) -> u64 {
        self.0
    }

    pub const fn is_aligned(self, align: u64) -> bool {
        self.0.is_multiple_of(align)
    }

    pub const fn align_down(self, align: u64) -> Self {
        Self(self.0 & !(align - 1))
    }

    pub const fn align_up(self, align: u64) -> Self {
        Self((self.0 + align - 1) & !(align - 1))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PhysFrame {
    start: PhysAddr,
}

impl PhysFrame {
    pub const fn from_start_address(addr: PhysAddr) -> Option<Self> {
        if addr.is_aligned(PAGE_SIZE) {
            Some(Self { start: addr })
        } else {
            None
        }
    }

    pub const fn from_index(index: usize) -> Self {
        Self {
            start: PhysAddr::new((index as u64) * PAGE_SIZE),
        }
    }

    pub const fn start_address(self) -> PhysAddr {
        self.start
    }

    pub const fn index(self) -> usize {
        (self.start.as_u64() / PAGE_SIZE) as usize
    }
}

pub trait FrameAllocator {
    fn alloc_frame(&mut self) -> Option<PhysFrame>;
    fn dealloc_frame(&mut self, frame: PhysFrame);
}

