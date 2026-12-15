//! Starting processes in the right session with the right token, and the pipes to `ui`.

use crate::platform::UiLink;

/// Starts `farsight.exe ui` as the user logged on to this session, linked over inherited
/// anonymous pipes. `None` if nobody is logged on.
pub fn start_ui(_assist: bool) -> Option<UiLink> {
    todo!()
}

/// The `ui` role: bridges stdin and stdout to [`super::ui::run`].
pub fn ui_main() {
    todo!()
}
