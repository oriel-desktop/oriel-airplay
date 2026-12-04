//! Where the picture comes from.

pub mod wayland;

use std::os::fd::OwnedFd;

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// A buffer on the GPU that the compositor draws a screen into.
pub struct GpuBuffer {
    /// A number no other buffer had, for the encoder to tell one it has
    /// seen from one it has not.
    pub id: u64,
    pub fd: OwnedFd,
    pub stride: u32,
    pub offset: u32,
    pub length: u64,
}

/// One picture of a screen. It is either in `gpu`, or in `bytes`: rows of
/// blue, green, red and one byte more.
#[derive(Clone, Default)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub bytes: Vec<u8>,
    pub gpu: Option<Arc<GpuBuffer>>,
}

/// Where the newest picture waits for the encoder. There is room for one:
/// an encoder that falls behind skips pictures rather than show them late.
#[derive(Default)]
pub struct Latest {
    slot: Mutex<Option<Picture>>,
    arrived: Condvar,
}

impl Latest {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Fills a picture and leaves it here. What is taken back out of
    /// the slot is what the next one is written into, which spares
    /// allocating a whole screen for every picture.
    pub fn put(&self, spare: &mut Picture, fill: impl FnOnce(&mut Picture)) {
        fill(spare);
        let mut slot = self.slot.lock().expect("nothing panics holding it");
        let old = slot.replace(std::mem::take(spare));
        *spare = old.unwrap_or_default();
        self.arrived.notify_one();
    }

    /// The newest picture, waiting for one for at most `patience`.
    pub fn take(&self, patience: Duration) -> Option<Picture> {
        let slot = self.slot.lock().expect("nothing panics holding it");
        let (mut slot, _) = self
            .arrived
            .wait_timeout_while(slot, patience, |slot| slot.is_none())
            .expect("nothing panics holding it");
        slot.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_newest_picture_is_kept() {
        let latest = Latest::new();
        let mut spare = Picture::default();
        latest.put(&mut spare, |picture| picture.width = 1);
        latest.put(&mut spare, |picture| picture.width = 2);
        assert_eq!(latest.take(Duration::ZERO).unwrap().width, 2);
        assert!(latest.take(Duration::ZERO).is_none());
    }
}
