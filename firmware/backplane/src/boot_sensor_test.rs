#![no_std]
#![no_main]

use backplane_firmware::INA237_CONFIG;
use core::sync::atomic::{AtomicU32, Ordering::SeqCst};
use embassy_embedded_hal::adapter::BlockingAsync;
use embassy_stm32::gpio::{Level, Output, Speed};
use embassy_stm32::i2c::{self, I2c};
use embassy_stm32::pac::RCC;
use embassy_stm32::rcc::HsiSysDiv;
use embassy_stm32::wdg::IndependentWatchdog;
use embassy_time::{Duration, Instant, Timer};
use panic_halt as _;
use pdcan_drivers::ina237::{DEFAULT_ADDRESS, Ina237, register};

// Read by the SWD bench tool. The matching even sequence words bracket a complete sample.
static BOOT_SENSOR_STATUS: [AtomicU32; 13] = [const { AtomicU32::new(0) }; 13];
static WATCHDOG_REQUEST: AtomicU32 = AtomicU32::new(0);

const fn source_id(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c9dc5_u32;
    let mut i = 0;
    while i < bytes.len() {
        hash = (hash ^ bytes[i] as u32).wrapping_mul(0x01000193);
        i += 1;
    }
    hash
}

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let telemetry = core::hint::black_box(&BOOT_SENSOR_STATUS);
    let reset = RCC.csr2().read().0;
    RCC.csr2().modify(|r| r.set_rmvf(true));
    let mut config = embassy_stm32::Config::default();
    config.rcc.hsi.as_mut().unwrap().sys_div = HsiSysDiv::DIV2;
    let p = embassy_stm32::init(config);
    let _fan1 = Output::new(p.PA2, Level::High, Speed::Low);
    let _fan2 = Output::new(p.PA0, Level::High, Speed::Low);
    let mut config = i2c::Config::default();
    config.timeout = Duration::from_millis(25);
    let mut bus = I2c::new_blocking(p.I2C2, p.PA7, p.PA6, config);
    let sensor = Ina237::new(DEFAULT_ADDRESS, INA237_CONFIG);
    let request = core::hint::black_box(&WATCHDOG_REQUEST);
    let mut watchdog = IndependentWatchdog::new(p.IWDG, 2_000_000);
    watchdog.unleash();
    let mut sequence = 0_u32;
    let mut streak = 0_u32;
    let mut lowest = i16::MAX;
    let mut highest = i16::MIN;
    let mut configured = false;
    loop {
        if request.load(SeqCst) == 0x57444721 {
            // Startup clears this BSS word. Let the independent watchdog expire once.
            core::future::pending::<()>().await;
        }
        watchdog.pet();
        let mut manufacturer = 0;
        let mut temperature = 0;
        let mut bus_mv = 0;
        let result: Result<(), u32> = async {
            if !configured {
                sensor
                    .configure(&mut BlockingAsync::new(&mut bus))
                    .await
                    .map_err(|_| 4u32)?;
            }
            let mut read = |reg| {
                let mut bytes = [0; 2];
                bus.blocking_write_read(DEFAULT_ADDRESS, &[reg], &mut bytes)
                    .map_err(|_| 1u32)?;
                Ok::<_, u32>(u16::from_be_bytes(bytes))
            };
            manufacturer = read(0x3e)?;
            if manufacturer != 0x5449 {
                return Err(2);
            }
            for (reg, expected) in [
                (register::CONFIG, INA237_CONFIG.config_register()),
                (register::ADC_CONFIG, INA237_CONFIG.adc_config),
                (
                    register::SHUNT_CAL,
                    INA237_CONFIG
                        .shunt_calibration()
                        .expect("valid calibration"),
                ),
            ] {
                if read(reg)? != expected {
                    return Err(5);
                }
            }
            let m = sensor
                .read_measurement(&mut BlockingAsync::new(&mut bus))
                .await
                .map_err(|_| 3u32)?;
            temperature = m.die_temperature_centi_c;
            bus_mv = m.bus_voltage_mv;
            Ok(())
        }
        .await;
        configured = result.is_ok();
        if configured {
            streak = streak.saturating_add(1);
            lowest = lowest.min(temperature);
            highest = highest.max(temperature);
        } else {
            streak = 0;
            lowest = i16::MAX;
            highest = i16::MIN;
        }
        let status = result.err().unwrap_or(0);
        sequence = sequence.wrapping_add(2);
        let words = [
            sequence.wrapping_sub(1),
            0x424f4f54,
            const { source_id(include_bytes!("boot_sensor_test.rs")) },
            reset,
            Instant::now().as_secs() as u32,
            status,
            u32::from(manufacturer),
            i32::from(temperature).cast_unsigned(),
            streak,
            i32::from(lowest).cast_unsigned(),
            i32::from(highest).cast_unsigned(),
            bus_mv,
            sequence,
        ];
        for (word, value) in telemetry.iter().zip(words) {
            word.store(value, SeqCst);
        }
        telemetry[0].store(sequence, SeqCst);
        Timer::after_millis(250).await;
    }
}
