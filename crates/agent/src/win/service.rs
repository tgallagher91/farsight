//! The service in session 0: keeps one `host` process running in the console session and
//! sends Ctrl+Alt+Del when the host asks for it.

/// The `service` role.
pub fn run() {
    todo!()
}

/// Called in the host: asks the service for Ctrl+Alt+Del.
pub fn send_cad() -> bool {
    todo!()
}
