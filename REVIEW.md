# Review instructions

Farsight controls Windows machines remotely. Its agent runs as SYSTEM. `docs/design.md` is the agreed design.

## Important

Use Important for findings that would:

- let anyone see, control or write to a machine without the access key, the assist code or the person's approval
- let a logged-on user, a viewer or the server gain SYSTEM or administrator rights, or make a SYSTEM process open a path or run a command they chose
- leak a key, code, token, password, clipboard text or typed text into a log, an error message or the server
- let a session run without the banner while a user is logged on, or capture anything before consent in assist mode
- weaken the handshake or add a fallback around it
- cause undefined behaviour in `unsafe` code, a panic on hostile input, or unbounded memory from a peer
- leave keys or mouse buttons held down, or lose or overwrite a user's file

A difference between the code and `docs/design.md` is Important if it affects security, otherwise a Nit.

## Always check

- Every viewer message is checked against the session's scope in the agent, not only in the browser.
- Data from the viewer, the server and the `ui` process is treated as hostile.
- Each `unsafe` block has a `SAFETY` comment that is true.
- Windows handles are closed on every path, and only the intended handles are inherited.
- No code is copied from GPL or AGPL projects.

## Do not report

- Formatting, lint and anything else `./x check` enforces
- `Cargo.lock` and generated files
- Features that `docs/design.md` lists as not in version 1
- Shortcuts marked `ponytail:`, unless the stated limit is wrong or unsafe

Report at most five Nits. Cite file and line for every claim about behaviour.
