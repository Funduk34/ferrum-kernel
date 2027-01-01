use core::mem::{align_of, size_of};

pub const USER_ADDR_LIMIT: u64 = 0x0000_8000_0000_0000;
pub const MAX_WRITE_LEN: usize = 4096;

pub const SYS_READ: u64 = 0;
pub const SYS_WRITE: u64 = 1;
pub const SYS_OPEN: u64 = 2;
pub const SYS_CLOSE: u64 = 3;
pub const SYS_MMAP: u64 = 9;
pub const SYS_MUNMAP: u64 = 11;
pub const SYS_YIELD: u64 = 24;
pub const SYS_GETPID: u64 = 39;
pub const SYS_SPAWN: u64 = 59;
pub const SYS_EXIT: u64 = 60;
pub const SYS_WAIT: u64 = 61;
pub const SYS_KILL: u64 = 62;
pub const SYS_CREATE: u64 = 85;
pub const SYS_UNLINK: u64 = 87;
pub const SYS_TICKS: u64 = 228;
pub const SYS_FB_INFO: u64 = 256;
pub const SYS_FB_PRESENT: u64 = 257;
pub const SYS_POLL_EVENT: u64 = 258;
pub const SYS_POWEROFF: u64 = 259;
pub const SYS_READDIR: u64 = 260;
pub const SYS_PS: u64 = 261;
pub const SYS_WALLCLOCK: u64 = 262;
pub const SYS_SHM_CREATE: u64 = 263;
pub const SYS_SHM_MAP: u64 = 264;
pub const SYS_SHM_UNMAP: u64 = 265;
pub const SYS_SHM_UNLINK: u64 = 266;
pub const SYS_IPC_SEND: u64 = 267;
pub const SYS_IPC_RECV: u64 = 268;
pub const SYS_FB_PRESENT_BATCH: u64 = 269;
pub const SYS_FWRITE: u64 = 270;

pub const PROT_READ: u64 = 1;
pub const PROT_WRITE: u64 = 2;
pub const PROT_EXEC: u64 = 4;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FsDirEntry {
    pub size: u64,
    pub kind: u32,
    pub name_len: u32,
    pub name: [u8; 64],
}

#[allow(dead_code)]
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Xrgb8888 = 0,
    Bgra8888 = 1,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FbInfo {
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub format: PixelFormat,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCode {
    Unknown = 0,
    Escape = 1,
    Enter = 2,
    Backspace = 3,
    Tab = 4,
    Space = 5,
    Left = 6,
    Right = 7,
    Up = 8,
    Down = 9,
    Home = 10,
    End = 11,
    Delete = 12,
    F1 = 13,
    F2 = 14,
    F3 = 15,
    F4 = 16,
    Shift = 17,
    Ctrl = 18,
    Alt = 19,
    Char = 20,
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers(pub u8);

impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const SHIFT: Self = Self(1 << 0);
    pub const CTRL: Self = Self(1 << 1);
    pub const ALT: Self = Self(1 << 2);
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PointerButtons(pub u8);

#[allow(dead_code)]
impl PointerButtons {
    pub const NONE: Self = Self(0);
    pub const LEFT: Self = Self(1 << 0);
    pub const RIGHT: Self = Self(1 << 1);
    pub const MIDDLE: Self = Self(1 << 2);
}

#[allow(dead_code)]
#[repr(C, u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    KeyDown {
        code: KeyCode,
        scalar: u32,
        mods: Modifiers,
    },
    KeyUp {
        code: KeyCode,
        mods: Modifiers,
    },
    PointerMove {
        x: i32,
        y: i32,
    },
    PointerButton {
        button: PointerButtons,
        pressed: bool,
        x: i32,
        y: i32,
    },
    PointerWheel {
        delta: i32,
        x: i32,
        y: i32,
    },
    Tick {
        ticks: u64,
    },
    Quit,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcState {
    Ready = 0,
    Running = 1,
    Zombie = 2,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: u64,
    pub cr3: u64,
    pub user_pages: u64,
    pub mmap_pages: u64,
    pub exit_code: u64,
    pub state: ProcState,
    pub name_len: u32,
    pub name: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WallClock {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub weekday: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpcMsg {
    pub sender_pid: u64,
    pub kind: u32,
    pub payload_len: u32,
    pub payload: [u8; 48],
}

const _: () = assert!(size_of::<FbInfo>() == 16);
const _: () = assert!(align_of::<FbInfo>() == 4);
const _: () = assert!(size_of::<DamageRect>() == 16);
const _: () = assert!(align_of::<DamageRect>() == 4);
const _: () = assert!(size_of::<InputEvent>() == 24);
const _: () = assert!(align_of::<InputEvent>() == 8);
const _: () = assert!(size_of::<FsDirEntry>() == 80);
const _: () = assert!(align_of::<FsDirEntry>() == 8);
const _: () = assert!(size_of::<ProcInfo>() == 80);
const _: () = assert!(align_of::<ProcInfo>() == 8);
const _: () = assert!(size_of::<WallClock>() == 8);
const _: () = assert!(align_of::<WallClock>() == 2);
const _: () = assert!(size_of::<IpcMsg>() == 64);
const _: () = assert!(align_of::<IpcMsg>() == 8);
