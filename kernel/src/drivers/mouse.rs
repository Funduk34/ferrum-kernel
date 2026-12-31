use core::hint::spin_loop;

use crate::abi::{InputEvent, PointerButtons};
use crate::arch::x86_64::port::{inb, outb};
use crate::drivers::input;
use crate::sync::SpinLock;

const PS2_DATA_PORT: u16 = 0x60;
const PS2_STATUS_PORT: u16 = 0x64;
const PS2_ACK: u8 = 0xFA;
const MAX_WAIT_SPINS: u32 = 100_000;

struct MouseState {
    x: i32,
    y: i32,
    max_x: i32,
    max_y: i32,
    buttons: u8,
    cycle: u8,
    packet_len: u8,
    packet: [u8; 4],
}

impl MouseState {
    const fn new() -> Self {
        Self {
            x: 0,
            y: 0,
            max_x: 0,
            max_y: 0,
            buttons: 0,
            cycle: 0,
            packet_len: 3,
            packet: [0; 4],
        }
    }
}

static MOUSE: SpinLock<MouseState> = SpinLock::new(MouseState::new());

fn wait_write() -> bool {
    for _ in 0..MAX_WAIT_SPINS {
        if unsafe { inb(PS2_STATUS_PORT) } & 0x02 == 0 {
            return true;
        }
        spin_loop();
    }
    false
}

fn wait_read() -> bool {
    for _ in 0..MAX_WAIT_SPINS {
        if unsafe { inb(PS2_STATUS_PORT) } & 0x01 != 0 {
            return true;
        }
        spin_loop();
    }
    false
}

fn write_aux(byte: u8) -> Option<u8> {
    if !wait_write() {
        return None;
    }
    unsafe {
        outb(PS2_STATUS_PORT, 0xD4);
    }
    if !wait_write() {
        return None;
    }
    unsafe {
        outb(PS2_DATA_PORT, byte);
    }
    if !wait_read() {
        return None;
    }
    Some(unsafe { inb(PS2_DATA_PORT) })
}

fn write_aux_ack(byte: u8) -> bool {
    write_aux(byte) == Some(PS2_ACK)
}

fn set_sample_rate(rate: u8) -> bool {
    write_aux_ack(0xF3) && write_aux_ack(rate)
}

fn try_enable_wheel() -> bool {
    if !set_sample_rate(200) || !set_sample_rate(100) || !set_sample_rate(80) {
        return false;
    }
    if !write_aux_ack(0xF2) {
        return false;
    }
    if !wait_read() {
        return false;
    }
    let id = unsafe { inb(PS2_DATA_PORT) };
    id == 3 || id == 4
}

pub fn init(width: u32, height: u32) -> (bool, bool) {
    let mut state = MOUSE.lock();
    state.max_x = width.saturating_sub(1) as i32;
    state.max_y = height.saturating_sub(1) as i32;
    state.x = (width / 2) as i32;
    state.y = (height / 2) as i32;
    state.buttons = 0;
    state.cycle = 0;
    state.packet_len = 3;
    drop(state);

    if !wait_write() {
        return (false, false);
    }
    unsafe {
        outb(PS2_STATUS_PORT, 0xA8);
    }

    if !wait_write() {
        return (false, false);
    }
    unsafe {
        outb(PS2_STATUS_PORT, 0x20);
    }
    if !wait_read() {
        return (false, false);
    }
    let mut config = unsafe { inb(PS2_DATA_PORT) };
    config |= 0x02;
    config &= !0x20;

    if !wait_write() {
        return (false, false);
    }
    unsafe {
        outb(PS2_STATUS_PORT, 0x60);
    }
    if !wait_write() {
        return (false, false);
    }
    unsafe {
        outb(PS2_DATA_PORT, config);
    }

    if !write_aux_ack(0xF6) {
        return (false, false);
    }

    let has_wheel = try_enable_wheel();
    if has_wheel {
        MOUSE.lock().packet_len = 4;
    }

    if !write_aux_ack(0xF4) {
        return (false, false);
    }
    (true, has_wheel)
}

pub fn handle_irq() {
    let status = unsafe { inb(PS2_STATUS_PORT) };
    if (status & 0x01) == 0 || (status & 0x20) == 0 {
        return;
    }
    let byte = unsafe { inb(PS2_DATA_PORT) };

    let mut pending_move: Option<InputEvent> = None;
    let mut pending_buttons: [Option<InputEvent>; 3] = [None; 3];
    let mut pending_wheel: Option<InputEvent> = None;

    {
        let mut state = MOUSE.lock();
        if state.cycle == 0 && (byte & 0x08) == 0 {
            return;
        }
        let idx = state.cycle as usize;
        let len = state.packet_len;
        state.packet[idx] = byte;
        state.cycle = (state.cycle + 1) % len;
        if state.cycle != 0 {
            return;
        }

        let flags = state.packet[0];
        if (flags & 0xC0) != 0 {
            return;
        }

        let dx = state.packet[1] as i8 as i32;
        let dy = state.packet[2] as i8 as i32;
        let old_x = state.x;
        let old_y = state.y;
        let new_x = (old_x + dx).clamp(0, state.max_x);
        let new_y = (old_y - dy).clamp(0, state.max_y);
        state.x = new_x;
        state.y = new_y;

        if new_x != old_x || new_y != old_y {
            pending_move = Some(InputEvent::PointerMove { x: new_x, y: new_y });
        }

        let new_buttons = flags & 0x07;
        let changed = state.buttons ^ new_buttons;
        state.buttons = new_buttons;

        let map = [
            (0x01u8, PointerButtons::LEFT),
            (0x02u8, PointerButtons::RIGHT),
            (0x04u8, PointerButtons::MIDDLE),
        ];
        for (slot, &(bit, button)) in map.iter().enumerate() {
            if (changed & bit) != 0 {
                pending_buttons[slot] = Some(InputEvent::PointerButton {
                    button,
                    pressed: (new_buttons & bit) != 0,
                    x: new_x,
                    y: new_y,
                });
            }
        }

        if len == 4 {
            let delta = state.packet[3] as i8 as i32;
            if delta != 0 {
                pending_wheel = Some(InputEvent::PointerWheel {
                    delta,
                    x: new_x,
                    y: new_y,
                });
            }
        }
    }

    if let Some(event) = pending_move {
        input::push(event);
    }
    for event in pending_buttons.into_iter().flatten() {
        input::push(event);
    }
    if let Some(event) = pending_wheel {
        input::push(event);
    }
}
