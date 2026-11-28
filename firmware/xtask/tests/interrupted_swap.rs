//! Run the locked Embassy Boot algorithm on the carrier's flash geometry.
//! A simulated reset discards the bootloader instance and retains all completed
//! writes and page erases. Torn flash words and electrical behavior require hardware.
use std::cell::Cell;

use embassy_boot::{BlockingFirmwareState, BootError, BootLoader, BootLoaderConfig};
use embedded_storage::nor_flash::{ErrorType, NorFlash, NorFlashErrorKind, ReadNorFlash};

// See bootloader/memory.x and the STM32C0 flash driver.
const PAGE: usize = 2048;
const WORD: usize = 8;
const ACTIVE: usize = 110 * 1024;

struct Partition<'a> {
    data: &'a mut [u8],
    completed: &'a Cell<usize>,
    cut: Option<usize>,
}

impl Partition<'_> {
    fn before_change(&self) -> Result<(), NorFlashErrorKind> {
        let done = self.completed.get();
        if self.cut == Some(done) {
            return Err(NorFlashErrorKind::Other);
        }
        self.completed.set(done + 1);
        Ok(())
    }
}

impl ErrorType for Partition<'_> {
    type Error = NorFlashErrorKind;
}

impl ReadNorFlash for Partition<'_> {
    const READ_SIZE: usize = 1;
    fn capacity(&self) -> usize {
        self.data.len()
    }
    fn read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), Self::Error> {
        let start = offset as usize;
        out.copy_from_slice(&self.data[start..start + out.len()]);
        Ok(())
    }
}

impl NorFlash for Partition<'_> {
    const WRITE_SIZE: usize = WORD;
    const ERASE_SIZE: usize = PAGE;
    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        assert_eq!(from as usize % PAGE, 0);
        assert_eq!(to as usize % PAGE, 0);
        for page in (from as usize..to as usize).step_by(PAGE) {
            self.before_change()?;
            self.data[page..page + PAGE].fill(0xff);
        }
        Ok(())
    }
    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        let start = offset as usize;
        assert_eq!(start % WORD, 0);
        assert_eq!(bytes.len() % WORD, 0);
        self.before_change()?;
        let dest = &mut self.data[start..start + bytes.len()];
        // STM32C0 permits reprogramming an all-zero double word (RM0490 §4.3.6).
        // https://www.st.com/resource/en/reference_manual/dm00781702.pdf
        for (old, new) in dest
            .as_chunks::<WORD>()
            .0
            .iter()
            .zip(bytes.as_chunks::<WORD>().0)
        {
            assert!(old.iter().all(|&v| v == 0xff) || new.iter().all(|&v| v == 0));
        }
        dest.copy_from_slice(bytes);
        Ok(())
    }
}

#[derive(Clone)]
struct ImageSlots {
    active: Vec<u8>,
    dfu: Vec<u8>,
    state: Vec<u8>,
}

impl ImageSlots {
    fn boot(&mut self, cut: Option<usize>) -> Result<usize, BootError> {
        let completed = Cell::new(0);
        let config = BootLoaderConfig {
            active: Partition {
                data: &mut self.active,
                completed: &completed,
                cut,
            },
            dfu: Partition {
                data: &mut self.dfu,
                completed: &completed,
                cut,
            },
            state: Partition {
                data: &mut self.state,
                completed: &completed,
                cut,
            },
        };
        BootLoader::new(config).prepare_boot(&mut [0; PAGE])?;
        Ok(completed.get())
    }
}

#[test]
fn reset_at_each_swap_and_revert_boundary() {
    let old: Vec<u8> = (0..ACTIVE)
        .map(|n| (n / PAGE + n % 251).to_le_bytes()[0])
        .collect();
    let new: Vec<_> = old.iter().map(|b| !b).collect();
    let mut staged = ImageSlots {
        active: old.clone(),
        dfu: vec![0xff; ACTIVE + PAGE],
        state: vec![0xff; 8192],
    };
    staged.dfu[..ACTIVE].copy_from_slice(&new);
    let completed = Cell::new(0);
    let state = Partition {
        data: &mut staged.state,
        completed: &completed,
        cut: None,
    };
    BlockingFirmwareState::new(state, &mut [0; WORD])
        .mark_updated()
        .unwrap();

    let mut swapped = staged.clone();
    let forward = swapped.boot(None).unwrap();
    assert_eq!(swapped.active, new);
    let mut reverted = swapped.clone();
    let backward = reverted.boot(None).unwrap();
    assert_eq!(reverted.active, old);

    for (initial, count, expected) in [(&staged, forward, &new), (&swapped, backward, &old)] {
        for cut in 0..count {
            let mut flash = initial.clone();
            assert!(flash.boot(Some(cut)).is_err(), "missing injected cut {cut}");
            flash.boot(None).unwrap();
            assert!(
                flash.active == *expected,
                "wrong image after cut {cut}/{count}"
            );
            // Leave the trial unconfirmed: another reset must always return to the original.
            flash.boot(None).unwrap();
            assert!(
                flash.active == old,
                "failed rollback after cut {cut}/{count}"
            );
        }
    }
    println!("Verified {forward} forward and {backward} reverse flash operation boundaries");
}
