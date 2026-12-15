//! What the person at the machine sees: the assist window, the consent question and the
//! banner. Also the clipboard and received files, which must run as the logged-on user.

use crate::platform::{FromUi, ToUi};
use tokio::sync::mpsc::{Receiver, Sender};

/// Runs the UI on the calling thread until `rx` ends or the person closes it.
/// `assist` shows the assist window; otherwise only the banner appears, during sessions.
pub fn run(_assist: bool, _rx: Receiver<ToUi>, _tx: Sender<FromUi>) {
    todo!()
}

/// Asks for the server address. `None` if the person cancels.
pub fn ask_server(_last: Option<&str>) -> Option<String> {
    todo!()
}
