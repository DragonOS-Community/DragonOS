use core::arch::asm;

fn out(port: u16, value: u8) {
    unsafe { asm!("out dx, al", in("dx") port, in("al") value, options(nostack)) }
}

pub(super) fn init() {
    out(0x3f9, 0);
    out(0x3fb, 0x80);
    out(0x3f8, 1);
    out(0x3f9, 0);
    out(0x3fb, 3);
}

pub(super) fn write(message: &[u8]) {
    for &byte in message {
        for _ in 0..100_000 {
            let status: u8;
            unsafe {
                asm!("in al, dx", in("dx") 0x3fdu16, out("al") status, options(nostack));
            }
            if status & 0x20 != 0 {
                out(0x3f8, byte);
                break;
            }
        }
    }
}

pub(super) fn write_hex(value: u64) {
    for position in (0..16).rev() {
        let nibble = ((value >> (position * 4)) & 0xf) as u8;
        let digit = if nibble < 10 {
            b'0' + nibble
        } else {
            b'a' + nibble - 10
        };
        write(&[digit]);
    }
}

pub(super) fn stop() -> ! {
    loop {
        core::hint::spin_loop();
    }
}
