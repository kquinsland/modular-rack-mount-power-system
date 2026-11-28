//! Inject one hardware watchdog reset after a durable Embassy Boot checkpoint.
//! The resumed loader skips that checkpoint, so recovery needs no host release.
use embassy_stm32::{Peri, peripherals::IWDG, wdg::IndependentWatchdog};
use embedded_storage::nor_flash::{ErrorType, NorFlash, ReadNorFlash};

pub struct ProgressWatchdog<'d, F> {
    flash: F,
    watchdog: Option<Peri<'d, IWDG>>,
}

impl<'d, F> ProgressWatchdog<'d, F> {
    pub fn new(flash: F, watchdog: Peri<'d, IWDG>) -> Self {
        Self {
            flash,
            watchdog: Some(watchdog),
        }
    }
}

impl<F: ErrorType> ErrorType for ProgressWatchdog<'_, F> {
    type Error = F::Error;
}

impl<F: ReadNorFlash> ReadNorFlash for ProgressWatchdog<'_, F> {
    const READ_SIZE: usize = F::READ_SIZE;
    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        self.flash.read(offset, bytes)
    }
    fn capacity(&self) -> usize {
        self.flash.capacity()
    }
}

impl<F: NorFlash> NorFlash for ProgressWatchdog<'_, F> {
    const WRITE_SIZE: usize = F::WRITE_SIZE;
    const ERASE_SIZE: usize = F::ERASE_SIZE;
    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        self.flash.erase(from, to)
    }
    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        self.flash.write(offset, bytes)?;
        // Rev A has 55 ACTIVE pages. Embassy records two copies per page.
        // Index 15 is inside forward swap, index 125 is inside reverse copy.
        // Two 8-byte state words precede the progress journal.
        let index = if cfg!(feature = "bench-swap-watchdog") {
            15
        } else {
            125
        };
        if offset == (2 + index) * 8 && bytes == [0; 8] {
            embassy_stm32::pac::RCC.csr2().modify(|r| r.set_rmvf(true));
            let mut wdg = IndependentWatchdog::new(self.watchdog.take().unwrap(), 6_000_000);
            wdg.unleash();
            wdg.pet();
            loop {
                core::hint::spin_loop();
            }
        }
        Ok(())
    }
}
