//! Bench-only PC6 recorder. No I2C or power-policy actions in the edge task.
use core::cell::RefCell;
use embassy_stm32::{Peri, bind_interrupts, exti::ExtiInput, gpio::Pull, mode::Async, peripherals};
use embassy_sync::blocking_mutex::{Mutex, raw::CriticalSectionRawMutex};
use embassy_time::Instant;

bind_interrupts!(struct PinIrq {
    EXTI4_15 => embassy_stm32::exti::InterruptHandler<embassy_stm32::interrupt::typelevel::EXTI4_15>;
});

const DEPTH: usize = 64;
#[derive(Clone, Copy)]
struct Observation {
    us: u64,
    high: bool,
}
struct History {
    total: u32,
    samples: [Observation; DEPTH],
}
static HISTORY: Mutex<CriticalSectionRawMutex, RefCell<History>> =
    Mutex::new(RefCell::new(History {
        total: 0,
        samples: [Observation { us: 0, high: false }; DEPTH],
    }));

pub fn start(
    s: embassy_executor::Spawner,
    pin: Peri<'static, peripherals::PC6>,
    ch: Peri<'static, peripherals::EXTI6>,
) {
    s.spawn(record(ExtiInput::new(pin, ch, Pull::None, PinIrq)).unwrap());
}

#[embassy_executor::task]
async fn record(mut pin: ExtiInput<'static, Async>) {
    loop {
        let sample = Observation {
            us: Instant::now().as_micros(),
            high: pin.is_high(),
        };
        HISTORY.lock(|history| {
            let mut h = history.borrow_mut();
            let slot = h.total as usize % DEPTH;
            h.samples[slot] = sample;
            h.total += 1;
        });
        pin.wait_for_any_edge().await;
    }
}

#[cfg(feature = "diag-recovery-test")]
static DETECTION: Mutex<CriticalSectionRawMutex, RefCell<(u64, u64)>> =
    Mutex::new(RefCell::new((0, 0)));

#[cfg(feature = "diag-recovery-test")]
pub fn start_fault_window() {
    DETECTION.lock(|v| *v.borrow_mut() = (Instant::now().as_micros(), 0));
}

// Candidate calls this at the actual mismatch decision. The unchanged baseline
// has no detector, so its detection timestamp must stay absent.
#[cfg(feature = "diag-recovery-test")]
#[allow(dead_code)]
pub fn policy_mismatch_detected() {
    DETECTION.lock(|v| {
        let mut times = v.borrow_mut();
        if times.0 != 0 && times.1 == 0 {
            times.1 = Instant::now().as_micros();
        }
    });
}

#[cfg(feature = "diag-policy-recovery")]
pub fn edge_count() -> u32 {
    HISTORY.lock(|h| h.borrow().total)
}

// A non-destructive read by sequence number. Sequence 0 is the initial level.
// Times refer to executor observation, not a hardware input-capture peripheral.
pub fn snapshot(request: &[u8]) -> Option<[u8; 48]> {
    let f: &[u8; 16] = request.try_into().ok()?;
    #[cfg(feature = "diag-recovery-test")]
    if f[..2] == [pdcan_protocol::diag::VERSION, 132] && f[10..] == [0; 6] {
        let mut out = [0; 48];
        out[..16].copy_from_slice(f);
        let (start, detected) = DETECTION.lock(|v| *v.borrow());
        out[16..24].copy_from_slice(&start.to_le_bytes());
        out[24..32].copy_from_slice(&detected.to_le_bytes());
        return Some(out);
    }
    if f[..2] != [pdcan_protocol::diag::VERSION, 131] || f[14..] != [0; 2] {
        return None;
    }
    let seq = u32::from_le_bytes(f[10..14].try_into().unwrap());
    let mut out = [0; 48];
    out[..16].copy_from_slice(f);
    HISTORY.lock(|history| {
        let h = history.borrow();
        out[16..20].copy_from_slice(&h.total.to_le_bytes());
        out[20..28].copy_from_slice(&Instant::now().as_micros().to_le_bytes());
        if seq < h.total && h.total - seq <= u32::try_from(DEPTH).unwrap() {
            let sample = h.samples[seq as usize % DEPTH];
            out[28] = 1;
            out[29] = u8::from(sample.high);
            out[30..38].copy_from_slice(&sample.us.to_le_bytes());
        }
        if h.total != 0 {
            out[38] = u8::from(h.samples[(h.total - 1) as usize % DEPTH].high);
        }
    });
    #[cfg(feature = "diag-recovery-test")]
    for (dst, value) in out[39..45]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(pdcan_drivers::sw3538::recovery_observer::snapshot())
    {
        dst.copy_from_slice(&value.to_le_bytes());
    }
    #[cfg(feature = "diag-recovery-test")]
    {
        out[45] = 1;
        out[46] = 1; // Reset-cause witness available. Activation clears old flags.
        out[47] = u8::from(embassy_stm32::pac::RCC.csr2().read().iwdgrstf());
    } // Acceptance instrumentation ABI.
    Some(out)
}
