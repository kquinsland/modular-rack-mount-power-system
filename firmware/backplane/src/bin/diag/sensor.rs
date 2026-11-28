//! Externally powered J12. Standard-speed slots follow docs/data-sheets/DS18B20.pdf.
use core::convert::Infallible;
use cortex_m::peripheral::{SYST, syst::SystClkSource};
use embassy_stm32::gpio::OutputOpenDrain;
use embassy_sync::{blocking_mutex::raw::ThreadModeRawMutex, channel::Channel};
use embassy_time::Timer;
use pdcan_drivers::ds18b20::{self, OneWireBus, SearchState};
use pdcan_types::{SampleStatus, TemperatureReading, TemperatureSensorId};

pub static SAMPLES: Channel<ThreadModeRawMutex, TemperatureReading, 2> = Channel::new();

pub struct Bus {
    dq: OutputOpenDrain<'static>,
    _timer: SYST,
}

impl Bus {
    pub fn new(dq: OutputOpenDrain<'static>, mut timer: SYST) -> Self {
        timer.set_clock_source(SystClkSource::Core);
        timer.set_reload(0x00ff_ffff);
        timer.clear_current();
        timer.enable_counter();
        Self { dq, _timer: timer }
    }

    // The diagnostic uses a 24 MHz core clock. SysTick counts down modulo 2^24.
    #[inline]
    fn delay_us(us: u32) {
        let start = SYST::get_current();
        while (start.wrapping_sub(SYST::get_current()) & 0x00ff_ffff) < 24 * us {}
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "1-Wire slots must finish synchronously within the async bus trait"
)]
impl OneWireBus for Bus {
    type Error = Infallible;
    async fn reset(&mut self) -> Result<bool, Infallible> {
        self.dq.set_low();
        Self::delay_us(500);
        let present = cortex_m::interrupt::free(|_| {
            self.dq.set_high();
            Self::delay_us(70);
            self.dq.is_low()
        });
        Self::delay_us(410);
        Ok(present && self.dq.is_high())
    }
    async fn write_bit(&mut self, bit: bool) -> Result<(), Infallible> {
        cortex_m::interrupt::free(|_| {
            self.dq.set_low();
            Self::delay_us(if bit { 5 } else { 60 });
            self.dq.set_high();
        });
        Self::delay_us(if bit { 65 } else { 10 });
        Ok(())
    }
    async fn read_bit(&mut self) -> Result<bool, Infallible> {
        let bit = cortex_m::interrupt::free(|_| {
            self.dq.set_low();
            Self::delay_us(2);
            self.dq.set_high();
            Self::delay_us(7);
            self.dq.is_high()
        });
        Self::delay_us(60);
        Ok(bit)
    }
}

// Keep the search cursor across readings. Restart each sweep to pick up changes on J12.
#[embassy_executor::task]
pub async fn sample(mut bus: Bus) {
    let mut seq = 0u16;
    loop {
        let mut search = SearchState::new();
        loop {
            let rom = match search.next(&mut bus).await {
                Ok(Some(rom)) => rom,
                Err(ds18b20::Error::Rom(ds18b20::RomError::WrongFamily(_))) => continue,
                _ => break,
            };
            let value = if ds18b20::start_conversion_all(&mut bus).await.is_ok() {
                Timer::after_millis(u64::from(ds18b20::MAX_CONVERSION_TIME_MS) + 1).await;
                ds18b20::read_temperature_centi_c(&mut bus, rom).await.ok()
            } else {
                None
            };
            SAMPLES
                .send(TemperatureReading {
                    sensor: TemperatureSensorId::one_wire(rom.identifier()),
                    sequence: seq,
                    status: if value.is_some() {
                        SampleStatus::Valid
                    } else {
                        SampleStatus::Invalid
                    },
                    temperature_centi_c: value,
                })
                .await;
            seq = seq.wrapping_add(1);
        }
        Timer::after_millis(500).await;
    }
}
