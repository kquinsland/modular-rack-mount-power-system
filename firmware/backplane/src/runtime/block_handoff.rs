//! Carry only the address hint over the intentional firmware activation reset.
use embassy_stm32::pac::RCC;

pub(super) fn take() -> Option<u8> {
    let flags = RCC.csr2().read();
    let software_reset_only = flags.sftrstf()
        && !flags.pwrrstf()
        && !flags.oblrstf()
        && !flags.iwdgrstf()
        && !flags.wwdgrstf()
        && !flags.lpwrrstf();
    backplane_block_handoff::take(software_reset_only)
}

pub(super) fn publish(confirmed_base: u8) {
    RCC.csr2().modify(|r| r.set_rmvf(true));
    backplane_block_handoff::publish(confirmed_base);
}
