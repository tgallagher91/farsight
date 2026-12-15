//! Keeps a window-less thread attached to the desktop that receives input.

/// The input desktop this thread is attached to. One per thread; closes its handle on drop.
pub struct InputDesktop;

impl InputDesktop {
    pub fn new() -> Self {
        todo!()
    }
    /// Re-attaches the calling thread if the input desktop changed. Returns `Ok(true)` if
    /// it did, and `Err` if this process may not open the current input desktop.
    pub fn follow(&mut self) -> Result<bool, windows::core::Error> {
        todo!()
    }
}
