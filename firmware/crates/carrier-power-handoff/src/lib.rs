#![no_std]

// Both carrier linker scripts reserve these two words outside runtime-owned RAM.
// Accessed only from thread mode immediately before reset or on bootloader entry.
unsafe extern "C" {
    static mut __carrier_update_cookie: [u32; 2];
}

const COOKIE: u32 = 0x5044_5550;

pub fn request() {
    let words = (&raw mut __carrier_update_cookie).cast::<u32>();
    // SAFETY: both aligned words belong exclusively to the update handoff.
    critical_section::with(|_| unsafe {
        words.add(1).write_volatile(!COOKIE);
        words.write_volatile(COOKIE);
    });
}

pub fn consume(software_reset: bool) -> bool {
    let words = (&raw mut __carrier_update_cookie).cast::<u32>();
    // On power-on SRAM contents are unspecified: discard without reading.
    critical_section::with(|_| unsafe {
        let valid = software_reset
            && words.read_volatile() == COOKIE
            && words.add(1).read_volatile() == !COOKIE;
        words.write_volatile(0);
        valid
    })
}
