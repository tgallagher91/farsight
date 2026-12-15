//! A platform for tests on Linux: a test pattern, and input that is only recorded.

use crate::platform::{Frame, UiLink, Update};
use farsight_proto::msg::{Monitor, Notice, ViewerToAgent};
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

pub fn start_ui(_assist: bool) -> Option<UiLink> {
    todo!()
}
pub fn send_cad() -> bool {
    false
}
pub fn log_event(text: &str) {
    eprintln!("{text}");
}
