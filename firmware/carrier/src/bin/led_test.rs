#![no_std]
#![no_main]

use embassy_stm32::gpio::{Level, Output, OutputType, Speed};
use embassy_stm32::rcc::HsiSysDiv;
use embassy_stm32::time::Hertz;
use embassy_stm32::timer::{
    Channel,
    low_level::CountingMode,
    simple_pwm::{PwmPin, SimplePwm},
};
use embassy_stm32::{bind_interrupts, dma, peripherals::DMA1_CH1};
use embassy_time::Timer;
use panic_halt as _;

bind_interrupts!(struct LedIrqs {
    DMA1_CHANNEL1 => dma::InterruptHandler<DMA1_CH1>;
});

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let mut config = embassy_stm32::Config::default();
    config.rcc.hsi.as_mut().unwrap().sys_div = HsiSysDiv::DIV2;
    let p = embassy_stm32::init(config);
    let _pd_enable = Output::new(p.PB3, Level::Low, Speed::Low);
    let pin = PwmPin::new(p.PB8, OutputType::PushPull);
    let mut led = SimplePwm::new(
        p.TIM3,
        Some(pin),
        None,
        None,
        None,
        Hertz(800_000),
        CountingMode::EdgeAlignedUp,
    );
    let mut dma = p.DMA1_CH1;
    loop {
        led.set_frequency(Hertz(800_000));
        Timer::after_millis(5).await;
        // One GRB word per frame, MSB first. Low guard periods let the
        // compare preload settle and leave DIN low while a color is latched.
        for grb in [0x002000u32, 0x200000, 0x000020, 0] {
            let mut frame = [0u16; 28];
            for (bit, duty) in frame[1..25].iter_mut().enumerate() {
                *duty = if grb & (1 << (23 - bit)) == 0 { 8 } else { 15 };
            }
            led.waveform_up(dma.reborrow(), LedIrqs, Channel::Ch1, &frame)
                .await;
            Timer::after_secs(1).await;
        }
        // The black frame clears a latched pixel before the PWM comparison.
        led.set_frequency(Hertz(200));
        for _ in 0..3 {
            led.channel(Channel::Ch1).set_duty_cycle_percent(25);
            Timer::after_millis(250).await;
            led.channel(Channel::Ch1).set_duty_cycle_fully_off();
            Timer::after_millis(250).await;
        }
        Timer::after_secs(2).await;
    }
}
