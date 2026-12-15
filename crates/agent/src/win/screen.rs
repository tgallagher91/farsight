//! Screen capture with Desktop Duplication.

use crate::platform::{Frame, Update};
use std::time::Duration;

pub struct Screen;

impl Screen {
    pub fn new() -> Self {
        todo!()
    }
    pub fn select(&mut self, _id: u32) {}
    pub fn next(&mut self, _timeout: Duration, _on_frame: &mut dyn FnMut(&Frame<'_>)) -> Update {
        todo!()
    }
}
