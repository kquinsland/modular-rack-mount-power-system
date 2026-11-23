#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, Ordering::SeqCst};
use embassy_stm32::gpio::{Level, Output, Speed};
use embassy_stm32::i2c::{self, I2c};
use embassy_time::{Duration, Timer};
use panic_halt as _;
use pdcan_drivers::ina237::{DEFAULT_ADDRESS, bus_voltage_mv, die_temperature_centi_c, register};

// One writer, one pass per reset. Word 0 becomes 3 after all three phases.
// Each phase holds manufacturer, temperature (signed centi-C), and VBUS (mV).
static SENSOR_RESULT: [AtomicU32; 10] = [const { AtomicU32::new(0) }; 10];

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let p = embassy_stm32::init(Default::default());
    let mut enable = Output::new(p.PB3, Level::Low, Speed::Low);
    let mut config = i2c::Config::default();
    config.timeout = Duration::from_millis(20);
    let mut bus = I2c::new_blocking(p.I2C1, p.PB6, p.PB7, config);
    let result = core::hint::black_box(&SENSOR_RESULT);
    Timer::after_secs(1).await;
    for phase in 0..3 {
        if phase == 1 {
            enable.set_high();
        } else {
            enable.set_low();
        }
        // Allow continuous conversions and switch settling before each read.
        Timer::after_millis(200).await;
        let mut read = |reg| {
            let mut bytes = [0; 2];
            bus.blocking_write_read(DEFAULT_ADDRESS, &[reg], &mut bytes)?;
            Ok::<_, i2c::Error>(u16::from_be_bytes(bytes))
        };
        let sample = (|| {
            let manufacturer = read(0x3e)?;
            let temp = read(register::DIE_TEMP)?;
            let vbus = read(register::VBUS)?;
            Ok::<_, i2c::Error>((manufacturer, temp, vbus))
        })();
        enable.set_low();
        let Ok((id, temp, vbus)) = sample else {
            result[0].store(0xe0 + phase as u32, SeqCst);
            break;
        };
        let i = phase * 3 + 1;
        result[i].store(u32::from(id), SeqCst);
        result[i + 1].store(
            i32::from(die_temperature_centi_c(temp.cast_signed())).cast_unsigned(),
            SeqCst,
        );
        result[i + 2].store(bus_voltage_mv(vbus), SeqCst);
        if id != 0x5449 {
            result[0].store(0xf0 + phase as u32, SeqCst);
            break;
        }
        result[0].store(phase as u32 + 1, SeqCst);
    }
    loop {
        cortex_m::asm::wfi();
    }
}
