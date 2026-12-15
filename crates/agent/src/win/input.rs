//! Mouse and keyboard with SendInput.

use farsight_proto::msg::{Monitor, Notice, ViewerToAgent};

pub struct Input;

impl Input {
    pub fn new() -> Self {
        todo!()
    }
    pub fn handle(&mut self, _msg: &ViewerToAgent, _monitors: &[Monitor]) -> Option<Notice> {
        todo!()
    }
    pub fn release_all(&mut self) {}
}
