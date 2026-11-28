//! Transmission witness for Rev A commissioning. The application service loop
//! is the sole producer for FDCAN1's TX queue.
use embassy_stm32::{
    can::{Can, frame::FdFrame},
    pac::FDCAN1,
};
use embassy_time::{Duration, Timer, with_timeout};

/// `Can::write_fd` returns when queued. A claimant must observe a successful
/// transmission before starting its quiet window, including on a disconnected bus.
pub async fn transmit_confirmed(bus: &mut Can<'_>, frame: &FdFrame) -> bool {
    let queue = FDCAN1.txfqs().read();
    if queue.tfqf() {
        return false;
    }
    let index = usize::from(queue.tfqpi());
    if with_timeout(Duration::from_millis(10), bus.write_fd(frame))
        .await
        .is_err()
    {
        return false;
    }
    // TXBAR clears the prior TXBTO occurrence bit in this mailbox. No other
    // task enqueues during this wait, so a reused mailbox cannot acknowledge it.
    let result = with_timeout(Duration::from_millis(20), async {
        while FDCAN1.txbrp().read().trp(index) {
            Timer::after_millis(1).await;
        }
        FDCAN1.txbto().read().to(index)
    })
    .await;
    if let Ok(sent) = result {
        return sent;
    }
    // Drop the stale proposal before a disconnected controller rejoins and our
    // allocator transmits a fresh nonce. Cancellation targets only this mailbox.
    FDCAN1.txbcr().write(|w| w.set_cr(index, true));
    false
}
