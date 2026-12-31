use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use crate::abi::{InputEvent, KeyCode, Modifiers};
use crate::arch::x86_64::port::inb;
use crate::drivers::{InputDevice, input};

const PS2_DATA_PORT: u16 = 0x60;
const PS2_STATUS_PORT: u16 = 0x64;
const BUFFER_SIZE: usize = 64;

const EMPTY_BYTE: AtomicU8 = AtomicU8::new(0);
static RING: [AtomicU8; BUFFER_SIZE] = [EMPTY_BYTE; BUFFER_SIZE];
static HEAD: AtomicUsize = AtomicUsize::new(0);
static TAIL: AtomicUsize = AtomicUsize::new(0);
static SHIFT_PRESSED: AtomicBool = AtomicBool::new(false);
static CTRL_PRESSED: AtomicBool = AtomicBool::new(false);
static ALT_PRESSED: AtomicBool = AtomicBool::new(false);
static EXTENDED: AtomicBool = AtomicBool::new(false);

pub struct Ps2Keyboard;

impl Ps2Keyboard {
    pub const fn new() -> Self {
        Self
    }

    pub fn flush(&self) {
        unsafe {
            for _ in 0..1024 {
                if (inb(PS2_STATUS_PORT) & 1) == 0 {
                    break;
                }
                let _ = inb(PS2_DATA_PORT);
            }
        }
    }
}

impl InputDevice for Ps2Keyboard {
    fn poll_char(&mut self) -> Option<char> {
        let tail = TAIL.load(Ordering::Relaxed);
        let head = HEAD.load(Ordering::Acquire);
        if tail == head {
            return None;
        }
        let byte = RING[tail].load(Ordering::Relaxed);
        TAIL.store((tail + 1) % BUFFER_SIZE, Ordering::Release);
        Some(byte as char)
    }
}

fn current_mods() -> Modifiers {
    let mut mods = Modifiers::NONE;
    if SHIFT_PRESSED.load(Ordering::Relaxed) {
        mods = Modifiers(mods.0 | Modifiers::SHIFT.0);
    }
    if CTRL_PRESSED.load(Ordering::Relaxed) {
        mods = Modifiers(mods.0 | Modifiers::CTRL.0);
    }
    if ALT_PRESSED.load(Ordering::Relaxed) {
        mods = Modifiers(mods.0 | Modifiers::ALT.0);
    }
    mods
}

pub fn handle_irq() {
    let status = unsafe { inb(PS2_STATUS_PORT) };
    if (status & 0x01) == 0 || (status & 0x20) != 0 {
        return;
    }
    let scancode = unsafe { inb(PS2_DATA_PORT) };

    if scancode == 0xE0 {
        EXTENDED.store(true, Ordering::Relaxed);
        return;
    }

    let is_extended = EXTENDED.swap(false, Ordering::Relaxed);
    let released = (scancode & 0x80) != 0;
    let code_byte = scancode & 0x7F;

    if is_extended {
        let key_code = match code_byte {
            0x1D => {
                CTRL_PRESSED.store(!released, Ordering::Relaxed);
                KeyCode::Ctrl
            }
            0x38 => {
                ALT_PRESSED.store(!released, Ordering::Relaxed);
                KeyCode::Alt
            }
            0x4B => KeyCode::Left,
            0x4D => KeyCode::Right,
            0x48 => KeyCode::Up,
            0x50 => KeyCode::Down,
            0x47 => KeyCode::Home,
            0x4F => KeyCode::End,
            0x53 => KeyCode::Delete,
            _ => KeyCode::Unknown,
        };
        if key_code != KeyCode::Unknown {
            let mods = current_mods();
            if released {
                input::push(InputEvent::KeyUp {
                    code: key_code,
                    mods,
                });
            } else {
                input::push(InputEvent::KeyDown {
                    code: key_code,
                    scalar: 0,
                    mods,
                });
            }
        }
        return;
    }

    match code_byte {
        0x2A | 0x36 => {
            SHIFT_PRESSED.store(!released, Ordering::Relaxed);
            let mods = current_mods();
            if released {
                input::push(InputEvent::KeyUp {
                    code: KeyCode::Shift,
                    mods,
                });
            } else {
                input::push(InputEvent::KeyDown {
                    code: KeyCode::Shift,
                    scalar: 0,
                    mods,
                });
            }
            return;
        }
        0x1D => {
            CTRL_PRESSED.store(!released, Ordering::Relaxed);
            let mods = current_mods();
            if released {
                input::push(InputEvent::KeyUp {
                    code: KeyCode::Ctrl,
                    mods,
                });
            } else {
                input::push(InputEvent::KeyDown {
                    code: KeyCode::Ctrl,
                    scalar: 0,
                    mods,
                });
            }
            return;
        }
        0x38 => {
            ALT_PRESSED.store(!released, Ordering::Relaxed);
            let mods = current_mods();
            if released {
                input::push(InputEvent::KeyUp {
                    code: KeyCode::Alt,
                    mods,
                });
            } else {
                input::push(InputEvent::KeyDown {
                    code: KeyCode::Alt,
                    scalar: 0,
                    mods,
                });
            }
            return;
        }
        _ => {}
    }

    let shifted = SHIFT_PRESSED.load(Ordering::Relaxed);
    let mods = current_mods();
    let special = match code_byte {
        0x01 => Some((KeyCode::Escape, 0u32)),
        0x0E => Some((KeyCode::Backspace, 0x08u32)),
        0x0F => Some((KeyCode::Tab, b'\t' as u32)),
        0x1C => Some((KeyCode::Enter, b'\n' as u32)),
        0x39 => Some((KeyCode::Space, b' ' as u32)),
        0x3B => Some((KeyCode::F1, 0u32)),
        0x3C => Some((KeyCode::F2, 0u32)),
        0x3D => Some((KeyCode::F3, 0u32)),
        0x3E => Some((KeyCode::F4, 0u32)),
        _ => None,
    };

    if let Some((key_code, scalar)) = special {
        if released {
            input::push(InputEvent::KeyUp {
                code: key_code,
                mods,
            });
        } else {
            input::push(InputEvent::KeyDown {
                code: key_code,
                scalar,
                mods,
            });
            if matches!(key_code, KeyCode::Backspace | KeyCode::Tab | KeyCode::Enter | KeyCode::Space)
            {
                push_console_byte(scalar as u8);
            }
        }
        return;
    }

    if let Some(byte) = decode_scancode(code_byte, shifted) {
        if released {
            input::push(InputEvent::KeyUp {
                code: KeyCode::Char,
                mods,
            });
        } else {
            input::push(InputEvent::KeyDown {
                code: KeyCode::Char,
                scalar: byte as u32,
                mods,
            });
            push_console_byte(byte);
        }
    }
}

fn push_console_byte(byte: u8) {
    let head = HEAD.load(Ordering::Relaxed);
    let next = (head + 1) % BUFFER_SIZE;
    if next != TAIL.load(Ordering::Acquire) {
        RING[head].store(byte, Ordering::Relaxed);
        HEAD.store(next, Ordering::Release);
    }
}

fn decode_scancode(scancode: u8, shifted: bool) -> Option<u8> {
    let ch = match scancode {
        0x02 => if shifted { b'!' } else { b'1' },
        0x03 => if shifted { b'@' } else { b'2' },
        0x04 => if shifted { b'#' } else { b'3' },
        0x05 => if shifted { b'$' } else { b'4' },
        0x06 => if shifted { b'%' } else { b'5' },
        0x07 => if shifted { b'^' } else { b'6' },
        0x08 => if shifted { b'&' } else { b'7' },
        0x09 => if shifted { b'*' } else { b'8' },
        0x0A => if shifted { b'(' } else { b'9' },
        0x0B => if shifted { b')' } else { b'0' },
        0x0C => if shifted { b'_' } else { b'-' },
        0x0D => if shifted { b'+' } else { b'=' },
        0x10 => if shifted { b'Q' } else { b'q' },
        0x11 => if shifted { b'W' } else { b'w' },
        0x12 => if shifted { b'E' } else { b'e' },
        0x13 => if shifted { b'R' } else { b'r' },
        0x14 => if shifted { b'T' } else { b't' },
        0x15 => if shifted { b'Y' } else { b'y' },
        0x16 => if shifted { b'U' } else { b'u' },
        0x17 => if shifted { b'I' } else { b'i' },
        0x18 => if shifted { b'O' } else { b'o' },
        0x19 => if shifted { b'P' } else { b'p' },
        0x1A => if shifted { b'{' } else { b'[' },
        0x1B => if shifted { b'}' } else { b']' },
        0x1E => if shifted { b'A' } else { b'a' },
        0x1F => if shifted { b'S' } else { b's' },
        0x20 => if shifted { b'D' } else { b'd' },
        0x21 => if shifted { b'F' } else { b'f' },
        0x22 => if shifted { b'G' } else { b'g' },
        0x23 => if shifted { b'H' } else { b'h' },
        0x24 => if shifted { b'J' } else { b'j' },
        0x25 => if shifted { b'K' } else { b'k' },
        0x26 => if shifted { b'L' } else { b'l' },
        0x27 => if shifted { b':' } else { b';' },
        0x28 => if shifted { b'"' } else { b'\'' },
        0x29 => if shifted { b'~' } else { b'`' },
        0x2B => if shifted { b'|' } else { b'\\' },
        0x2C => if shifted { b'Z' } else { b'z' },
        0x2D => if shifted { b'X' } else { b'x' },
        0x2E => if shifted { b'C' } else { b'c' },
        0x2F => if shifted { b'V' } else { b'v' },
        0x30 => if shifted { b'B' } else { b'b' },
        0x31 => if shifted { b'N' } else { b'n' },
        0x32 => if shifted { b'M' } else { b'm' },
        0x33 => if shifted { b'<' } else { b',' },
        0x34 => if shifted { b'>' } else { b'.' },
        0x35 => if shifted { b'?' } else { b'/' },
        _ => return None,
    };
    Some(ch)
}
