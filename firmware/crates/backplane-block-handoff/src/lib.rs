#![no_std]

//! The current backplane block is a hint for a fresh CAN claim after a planned reset.
//! The writer invalidates first and publishes the tag last. The reader consumes it
//! on every reset, including cold and fault resets where it must ignore SRAM.

use core::ptr::{read_volatile, write_volatile};

// "PB" and record format 1 in the high bytes. The low byte is the block base.
const TAG: u32 = 0x5042_0100;

unsafe extern "C" {
    static mut __backplane_block_hint: [u32; 2];
    // The first word in the installed loader vector table is its initial MSP.
    static __flash_bank_base: u32;
}

/// Publish just before an intentional system reset, after clearing old reset causes.
pub fn publish(base: u8) {
    let words = (&raw mut __backplane_block_hint).cast::<u32>();
    // SAFETY: Both aligned words are reserved from the bootloader and application.
    critical_section::with(|_| unsafe { publish_at(words, base) });
}

/// Takes and invalidates the record. The allocator must still validate the
/// proposed address against its pool and other devices on the physical bus.
#[must_use]
pub fn take(software_reset_only: bool) -> Option<u8> {
    let words = (&raw mut __backplane_block_hint).cast::<u32>();
    // SAFETY: The mailbox has two aligned words. On cold reset they may be uninitialized.
    critical_section::with(|_| unsafe {
        // Legacy loader stacks start eight bytes higher and may have used these
        // words during swap. Only trust a hint on the matching loader layout.
        let layout_matches = read_volatile(&raw const __flash_bank_base) as usize == words.addr();
        take_at(words, software_reset_only && layout_matches)
    })
}

unsafe fn publish_at(words: *mut u32, base: u8) {
    let value = TAG | u32::from(base);
    unsafe {
        write_volatile(words, 0);
        write_volatile(words.add(1), !value);
        write_volatile(words, value);
    }
}

unsafe fn take_at(words: *mut u32, software_reset_only: bool) -> Option<u8> {
    unsafe {
        if !software_reset_only {
            write_volatile(words, 0);
            return None;
        }
        let value = read_volatile(words);
        write_volatile(words, 0);
        // Check the tag before touching the integrity word, which may be stale.
        if value & !0xff == TAG && read_volatile(words.add(1)) == !value {
            Some(value.to_le_bytes()[0])
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consume_once_and_ignore_cold_watchdog_or_incomplete_records() {
        let mut words = [0; 2];
        for base in [0x20, 0x38, 0x78] {
            // SAFETY: This test exclusively owns both mailbox words.
            unsafe {
                let ptr = words.as_mut_ptr();
                assert_eq!(take_at(ptr, true), None);
                publish_at(ptr, base);
                assert_eq!(take_at(ptr, true), Some(base));
                assert_eq!(take_at(ptr, true), None);
                publish_at(ptr, base);
                assert_eq!(take_at(ptr, false), None);
                assert_eq!(take_at(ptr, true), None);
                for bit in 0..64 {
                    publish_at(ptr, base);
                    words[bit / 32] ^= 1 << (bit % 32);
                    assert_eq!(take_at(ptr, true), None);
                }
            }
        }
    }
}
