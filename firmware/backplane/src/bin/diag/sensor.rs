//! Externally powered J12. Standard-speed slots follow docs/data-sheets/DS18B20.pdf.
use core::convert::Infallible;
use cortex_m::peripheral::{SYST, syst::SystClkSource};
use embassy_stm32::gpio::OutputOpenDrain;
use embassy_sync::{blocking_mutex::raw::ThreadModeRawMutex, signal::Signal};
use embassy_time::Timer;
use pdcan_drivers::ds18b20::{self, OneWireBus, SearchState};
use pdcan_types::{SampleStatus, TemperatureReading, TemperatureSensorId};

pub static SAMPLE: Signal<ThreadModeRawMutex, TemperatureReading> = Signal::new();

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
    #[inline(always)]
    fn delay_us(&self, us: u32) {
        let start = SYST::get_current();
        while (start.wrapping_sub(SYST::get_current()) & 0x00ff_ffff) < 24 * us {}
    }
}

impl OneWireBus for Bus {
    type Error = Infallible;
    async fn reset(&mut self) -> Result<bool, Infallible> {
        self.dq.set_low();
        self.delay_us(500);
        let present = cortex_m::interrupt::free(|_| {
            self.dq.set_high();
            self.delay_us(70);
            self.dq.is_low()
        });
        self.delay_us(410);
        Ok(present && self.dq.is_high())
    }
    async fn write_bit(&mut self, bit: bool) -> Result<(), Infallible> {
        cortex_m::interrupt::free(|_| {
            self.dq.set_low();
            self.delay_us(if bit { 5 } else { 60 });
            self.dq.set_high();
        });
        self.delay_us(if bit { 65 } else { 10 });
        Ok(())
    }
    async fn read_bit(&mut self) -> Result<bool, Infallible> {
        let bit = cortex_m::interrupt::free(|_| {
            self.dq.set_low();
            self.delay_us(2);
            self.dq.set_high();
            self.delay_us(7);
            self.dq.is_high()
        });
        self.delay_us(60);
        Ok(bit)
    }
}

// The initial bench fixture has one sensor. Repeat ROM search to support reattachment.
#[embassy_executor::task]
pub async fn sample(mut bus: Bus) {
    let mut seq = 0u16;
    loop {
        if let Ok(Some(rom)) = SearchState::new().next(&mut bus).await {
            let value = if ds18b20::start_conversion_all(&mut bus).await.is_ok() {
                Timer::after_millis(u64::from(ds18b20::MAX_CONVERSION_TIME_MS) + 1).await;
                ds18b20::read_temperature_centi_c(&mut bus, rom).await.ok()
            } else {
                None
            };
            SAMPLE.signal(TemperatureReading {
                sensor: TemperatureSensorId::one_wire(rom.identifier()),
                sequence: seq,
                status: if value.is_some() {
                    SampleStatus::Valid
                } else {
                    SampleStatus::Invalid
                },
                temperature_centi_c: value,
            });
            seq = seq.wrapping_add(1);
        }
        Timer::after_millis(500).await;
    }
}
