# Farsight design

Date: 2026-12-15. Status: version 1, being built.

## What it is

Farsight lets an operator see and control a Windows computer from a browser, through a server the operator hosts. It covers two cases:

- **Assist:** a person runs `farsight.exe`, reads a code to the operator, and approves the connection.
- **Unattended:** an administrator installs the agent as a service. The operator connects with that machine's access key, including at the lock screen and at UAC prompts.

### Goals for version 1

- Windows 10, Windows 11 and Windows Server 2019 or later, x64.
- Screen view, mouse, keyboard, monitor switching, clipboard text, sending files to the machine, Ctrl+Alt+Del.
- One server process, one HTTPS port, no database server.
- The operator installs nothing.
- A compromised server cannot open a session on a machine by itself.
- A person at the machine can always see that a session is active, and can end it.

### Not in version 1

Direct peer-to-peer connections, hardware encoding, audio, HDR, 4:4:4 colour, RDP-session sharing, fetching files from the machine, several operator accounts, automatic updates, MSI packages, macOS or Linux hosts, a native viewer.

Hidden operation is not a missing feature. Farsight will not support it.

## Approaches considered

| | Chosen: relay over WebSocket | WebRTC | Native viewer |
|---|---|---|---|
| Path | Both ends dial out to the server on 443 | Direct when possible, TURN when not | Either |
| Parts to run | One server | Server plus TURN, UDP ports | Server, plus a signed app per operator OS |
| Cost | The server carries all video. Packet loss stalls the stream, because TCP delivers in order | Rust options either have no TURN client (str0m) or are pre-1.0 (webrtc-rs) | About twice the work |
| Security | End-to-end encrypted, but the browser code comes from the server | The same limit | No browser-code limit |

The message layer does not depend on the transport, so WebRTC data channels can be added later without changing the protocol above them.

**Codec:** VP9 in software (libvpx). It runs on every Windows edition, including N editions, Server, and virtual machines without a GPU. Every current desktop browser decodes it. Measured with this repository's encoder on a 12-core desktop PC, with the whole 2560x1440 screen in motion: 65 to 93 frames per second, or two to three cores at 30 frames per second. An unchanged screen costs almost nothing. A machine with few cores cannot keep up with full-screen motion and gets fewer frames, so hardware encoding is the first thing to add after version 1. Each video message carries a codec number, so hardware H.264 can be added.

## Parts

```
 browser                     server                        Windows machine
+-----------------+   wss   +------------------+   wss   +-----------------------------+
| web/  viewer    |<------->| farsight-server  |<------->| host   SYSTEM, user session |
| WASM: handshake |         | login, machines, |         |  capture, encode, input     |
| and encryption  |         | relay, audit log |         |   |  stdin/stdout pipes     |
+-----------------+         +------------------+         | ui     logged-on user       |
        |                                                |  banner, consent,           |
        +---------- encrypted end to end ----------------|  clipboard, received files  |
                                                         | service  SYSTEM, session 0  |
                                                         |  starts host, Ctrl+Alt+Del  |
                                                         +-----------------------------+
```

- `crates/proto`: messages, handshake and encryption. Compiled into the agent and, as WebAssembly, into the viewer.
- `crates/server`: the server. Platform neutral.
- `crates/agent`: `farsight.exe`. One executable with the roles `service`, `host`, `ui`, `install`, `uninstall`, and assist mode when started with no arguments. The session logic is platform neutral and has a test-pattern source, so the whole path also runs on Linux in tests.
- `web`: the console and viewer. Plain HTML, CSS and JavaScript with no framework and no bundler.

## Trust

1. **The agent decides.** It checks the operator's key or code itself, enforces its own limits on control, clipboard and files, and takes no instruction from the server except "a viewer is waiting".
2. **Keys never reach the server.** The viewer and agent run SPAKE2 over the relay with the access key or code as the password. Someone in the middle gets one guess per attempt.
3. **No fallback.** If the handshake fails, the connection closes. There is no unencrypted mode.
4. **Known limit.** The server delivers the viewer's code to the browser. An attacker who controls the server can change that code and capture a key the next time an operator types it. Until an operator connects, they get nothing. The README says this plainly.
5. **No remote code features.** The server has no plugins, no scripting and no web-based first-run setup. The administrator password comes from the server's command line or environment.

### Access keys and codes

- An access key is generated by the installer: 24 characters from a 32-character alphabet, 120 bits. A supplied key must have at least 20 letters and digits. The key is stored in a file only SYSTEM and Administrators can read. Spaces and dashes are ignored and case does not matter, for keys and for codes.
- An assist code has 10 digits. The first 4 are a routing number assigned by the server. The last 6 are chosen by the agent and are never sent to the server. The viewer splits the code in the browser.
- An assist code works once, lasts 10 minutes, and is discarded after 3 failed handshakes. A new one is then shown. After 9 failed handshakes with no session in between, the agent shows "Too many wrong attempts" and no code until the person clicks for a new one, which resets the count. So every 9 guesses need a click at the machine.
- For access keys, 5 failed handshakes in a minute pause new attempts for a minute.
- A handshake the other side abandons after the agent has replied counts as failed.

### Visibility

- While a session is active and a user is logged on, the `ui` process shows a banner that stays on top, names the operator, and has a Disconnect button.
- If the `ui` process cannot start or stops while a user is logged on, the host ends the session.
- In assist mode, nothing is captured until the person chooses "Allow control" or "View only".
- Each session start and end is written to the Windows event log. Viewers that never become a session, such as refused handshakes and relays that fail to open, are logged at most 10 times a minute, because a server can send them without end.
- The server cannot see inside the encrypted session, so its audit log records only what it sees: `viewer_connected` when the viewer and the agent's relay socket are joined, and `viewer_disconnected` with the close code, which side closed (`viewer`, `machine` or `server`) and the seconds it lasted. A wrong key shows as a short connection that the machine closed with 4003. The agent does not report sessions to the server, because the log would then hold claims from the machine and the control connection would need a message from the agent. The server writes `viewer_disconnected` before it closes either socket.

## Protocol

`crates/proto` is the source of truth for message names and fields. This section explains them.

### Agent control connection: `/ws/agent`, JSON text

1. Server: `challenge { nonce }`, 32 random bytes in base64.
2. Agent, one of:
   - `enroll { token, public_key, name, os, version, sig }`
   - `hello { machine, name, os, version, sig }`
   - `assist { name, os, version }`
3. Server: `welcome { machine }`, `assist_ready { number }` or `error { code, message }`. `code` is `bad_request`, `unauthorized`, `bad_token`, `version` or `busy`.
4. Later, server: `connect { session, operator }`. The agent opens `/ws/relay/{session}`.

`sig` is Ed25519 over `"farsight-agent-auth-v1" || 0x00 || nonce || origin`, base64 in JSON like `nonce` and `public_key`. `origin` is the server origin the agent was configured with, written `scheme://host[:port]` with no trailing slash, so a signature made for one server is useless on another. The server verifies strictly. Enrolment tokens work once and last 15 minutes.

Machine ids, enrolment tokens and session tokens are 128 random bits written as 32 lowercase hex characters. A routing number is a string of 4 digits, so leading zeros survive.

Messages on `/ws/agent` are at most 64 KiB (`MAX_CONTROL`); the largest legitimate one is about 19 KiB. The server reads them before the agent is authenticated, so it sets this as the WebSocket message limit on that route and never buffers more.

### Relay

The viewer opens `/ws/view?machine={id}` or `/ws/view?assist={number}`. This needs a login cookie and a matching `Origin` header. The server creates a random 128-bit session token, valid once for 15 seconds, and sends `connect`. When both sockets are open, it copies binary messages both ways, waiting on the slower side, and closes both when either closes. The largest message is 4 MiB.

Close codes: 4000 ended, 4001 machine offline, 4002 no answer, 4003 not allowed, 4004 replaced by another viewer.

After it closes, the agent reads until the viewer's side has closed too, for up to 5 seconds, so that its `bye` is not lost to a reset connection. A viewer that replaces a session can wait that long before its own starts.

### Handshake

Binary messages. The viewer is SPAKE2 side A and the agent is side B.

1. Viewer to agent: `version, pake_a`
2. Agent to viewer: `version, pake_b`
3. Viewer to agent: `confirm_a`
4. Agent to viewer: `confirm_b`

The viewer proves itself first, so the agent reveals nothing that can be tested offline. The SPAKE2 output goes through HKDF-SHA256 with a hash of the version, the mode, the target identifier and both PAKE messages. That gives two encryption keys and two confirmation keys. The confirmations are HMAC-SHA256 over the same hash and are compared in constant time.

Details, all in `crates/proto/src/handshake.rs`:

- Version 1. Messages 1 and 2 are 34 bytes: the version, then the SPAKE2 message (a side byte and an Edwards25519 point) from the RustCrypto `spake2` crate with identities `farsight viewer` and `farsight agent`. Confirmations are 32 bytes.
- In unattended mode the password is the normalised access key and the target is the machine id. In assist mode the password is the 6-digit secret and the target is the routing number.
- Each side rejects another version, another length, a small-order point (the identity included) and its own point sent back.
- `th = SHA-256("farsight-handshake-v1" || version || mode || u64le(len(target)) || target || pake_a || pake_b)`, with mode 1 for unattended and 2 for assist.
- HKDF-SHA256 with salt `th` and info `farsight-keys-v1` gives 128 bytes: viewer-to-agent key, agent-to-viewer key, viewer confirmation key, agent confirmation key. `confirm_a` and `confirm_b` are HMAC-SHA256 of `th` under the confirmation keys.
- Either side gives up 30 seconds after the relay opens if the handshake has not finished.

### Encrypted messages

Every later message is ChaCha20-Poly1305 with a per-direction key, no associated data, and the nonce `0u32 || u64le(counter)`. Each direction counts from 0 and the counter is never sent, so a replayed, reordered or dropped record fails. A side stops before the counter reaches 2^64 - 1. Any failure closes the connection. The first plaintext byte is the kind:

| Kind | Content |
|---|---|
| 0 | JSON control message |
| 1 | Video: codec u8 (0 is VP9), flags u8 (bit 0 keyframe), reserved u8, frame id u32, width u16, height u16, capture time in ms u32, then data |
| 2 | File chunk: transfer id u32, then at most 64 KiB of data |
| 3 | Cursor shape: hot x, hot y, width, height as u16, then exactly width × height RGBA pixels |

Integers are little-endian. JSON messages are objects whose `t` field names the type. Unknown types, unknown fields and out-of-range values are rejected. Limits: 4 MiB per message, 1 MiB of clipboard text, 2 GiB per file, 1024 bytes for any other string, 64 monitors.

Viewer to agent: `hello`, `mouse { monitor, x, y }`, `button { button, down }`, `wheel { dx, dy }`, `key { code, down }`, `text { text }`, `release_all`, `cad`, `monitor { id }`, `keyframe`, `ack { frame }`, `clipboard { text }`, `file_begin { id, name, size }`, `file_end { id, sha256 }`, `file_cancel { id }`, `bye`.

Agent to viewer: `waiting`, `denied`, `ready { name, os, scope, monitors, active }`, `monitors { monitors, active }`, `cursor { x, y, visible }`, `clipboard { text }`, `file_ack { id, received }`, `file_done { id, ok }`, `notice { code }`, `bye`.

Numbers are integers; a fraction fails to parse. Mouse and cursor positions are pixels in the monitor's own frame, and the agent clamps the mouse to the monitor. Buttons are 0 to 4 as in `MouseEvent.button`. Wheel steps are 120ths of a notch, positive `dy` down and positive `dx` right. Keys are `KeyboardEvent.code` values. Cursor pixels run row by row from the top. The agent sends `file_ack` at least every 1 MiB and at the end. Senders keep within the limits, because a value the receiver rejects ends the session. Clipboard text that is within 1 MiB but too large once escaped as JSON is treated as too large. `scope` is `{ control, clipboard, files }`. A monitor is `{ id, name, width, height, x, y, primary }`. Notice codes are `secure_desktop`, `input_blocked`, `no_monitor`, `capture_failed` and `clipboard_too_large`.

### Pacing

The viewer acknowledges each frame it decodes. The agent limits how many frames are unacknowledged. Over the limit it skips captures, never encoded frames, so the decoder always gets an unbroken stream. The bitrate falls when acknowledgements are late compared with the best recent round trip, and rises slowly when they are not. An unchanged screen sends nothing after a few refinement frames.

## Windows rules

These come from Microsoft's documentation and from reading how existing tools behave. No code was copied from them: RustDesk is AGPL and Sunshine is GPL.

**Processes**

- The service duplicates its own token, sets `TokenSessionId`, and starts the host with `CreateProcessAsUserW` on `winsta0\default` in a kill-on-close job. It does not open `winlogon.exe`.
- It restarts the host when the console session changes. It listens for session-change events and also checks every 3 seconds. Session `0xFFFFFFFF` means there is none yet.
- To stop a host, on service stop, shutdown, uninstall, update or a session change, the service sets an unnamed event that it passed to the host as its only inherited handle, in place of stdin. The host ends its session, which lets go of the keys and buttons it held, and exits. It sends the viewer no `bye`, so the viewer reconnects as after a lost connection. After 2 seconds the service closes the job, which ends a host that has not. When the person closes the assist window, the session ends with `bye`.
- The host starts the `ui` process with the user's token from `WTSQueryUserToken`, and talks to it over inherited anonymous pipes. Only `ERROR_NO_TOKEN` means that nobody is logged on, and only then does a session run without the `ui` process; any other failure ends the session. While the service cannot tell whether someone is logged on, it starts no host and ends one that started with nobody logged on, because that host shows no banner. There is no named pipe to squat on or to secure. The host treats what `ui` sends as untrusted.
- Handles pass only from parent to child, so the host cannot hand the service anything. Ctrl+Alt+Del therefore uses a named event that only SYSTEM may open, and the service calls `SendSAS`. The event carries no data.
- SYSTEM processes never open a path supplied by a viewer or a user.
- `farsight.exe` loads DLLs from System32 only, because the assist exe runs from a downloads folder. Its load configuration sets `DependentLoadFlags` for its own imports, imports whose own imports are not KnownDLLs are delay loaded, and `main` calls `SetDefaultDllDirectories` before they load.

**Capture**

- Desktop Duplication, one monitor at a time, on a thread with no windows or hooks.
- Before duplicating: `OpenInputDesktop`, `SetThreadDesktop`, and a D3D11 device on the adapter that owns the output.
- Any `AcquireNextFrame` result other than success or timeout releases everything and rebuilds, with a back-off.
- The returned surface is unrotated, so the agent rotates it.

**Input**

- `SendInput` on a thread with no windows. The thread re-attaches to the input desktop when it changes, and opens it with `GENERIC_WRITE`. Without that right, input on the secure desktop does nothing and still reports success.
- Keys go by `KeyboardEvent.code` to scan code, with special cases for Pause, NumLock and PrintScreen. Composed text uses `KEYEVENTF_UNICODE`.
- The mouse uses absolute coordinates over the whole virtual desktop. The process is per-monitor DPI aware (v2).
- The agent tracks what it has pressed and releases it on blur, disconnect, timeout and when it stops. In assist mode, while the secure desktop shuts it out, it keeps trying for 5 seconds.

**User process**

- The clipboard needs a window, so it lives here. Echoes are stopped with the clipboard sequence number. Received text is marked to stay out of clipboard history and cloud sync.
- Received files go only to `Downloads\Farsight`, under a sanitised base name, created new and never overwritten, never opened, and marked as downloaded from the internet.
- Clipboard and files are off when no user is logged on.

**Install**

- `farsight.exe install` copies itself to `%ProgramFiles%\Farsight`, creates the service with a quoted path, and adds an uninstall entry. A running exe can be renamed and another file put under its name, and install may run from a folder another user can write to, such as their Downloads. So it opens its file first, sharing it for reading only, so that nobody can write, rename or delete it while install runs, and checks with `NtAreMappedFilesTheSame` that this file is the running image, not just a file of the same name. It copies from that handle into a new file. The folder gets the owner Administrators and a protected DACL: SYSTEM and Administrators full control, Users read and run. A folder that is a reparse point is refused. The configuration file sits beside it, where ordinary users cannot create files, and only SYSTEM and Administrators can read it.
- Ctrl+Alt+Del needs the machine policy `SoftwareSASGeneration`. The installer sets it to 1 only if it is not configured, tells the administrator, and removes it on uninstall. `--no-cad` skips it.

**Known limits**

- In assist mode the agent runs as the logged-on user, so it cannot show UAC prompts or the lock screen. The viewer says so when it happens.
- With Windows 11 Administrator protection on, elevation can need Windows Hello at the machine.
- A machine with no monitor needs a dummy plug or a virtual display driver.
- A sleeping machine cannot be reached.
- If the service process dies or is killed, the job ends the host at once, and keys and buttons it held stay down.
- An existing `%ProgramFiles%\Farsight` gets the protected DACL, but files that others put there before keep their owner, and an update keeps the settings of the configuration file it finds. A folder that ordinary users could write to was already a misconfiguration of Program Files.
- On the `windows-2022` GitHub runner image (Windows Server 2022, build 20348), the lock screen cannot be unlocked through Farsight. After Ctrl+Alt+Del the logon screen is one colour and takes no password. A separate SYSTEM program on that desktop sees the same: one colour in a GDI capture, LogonUI's window in the foreground, and its own typed password unlocks nothing, also with the Farsight service stopped. So the agent is not the cause; why that image does this is not known. Windows Server 2025 unlocks. The test reports it as a known failure.
- Install trusts the storage it runs from. Pinning its file stops other users of this computer, but not whoever controls the file server, removable disk or virtual disk it was started from.

## Hosting the server

The server is one Linux binary in a small container image, run with Docker Compose next to Caddy:

- `farsight-server` listens on plain HTTP inside the Compose network. It keeps its data in one mounted directory: the enrolled machines in a JSON file and the audit log as JSON lines. There is no database.
- Caddy gets and renews the certificate and passes HTTPS and WebSockets through. An existing reverse proxy can take its place.
- It needs a domain name, and port 443 reachable by operators and machines.
- The container runs as an ordinary user with a read-only root file system.
- All video passes through the server, so a 5 Mbit/s session needs about 5 Mbit/s in and 5 out.

## Testing

- `proto`, `server` and the session logic: unit tests on Linux.
- End to end on Linux: server, agent with a test pattern, and headless Chromium. It decodes real frames and checks the input the agent receives.
- End to end on Windows: GitHub Actions runners, with the real capture, input, service and secure-desktop paths, in `tests/windows`.

## Build order

1. Toolchain, workspace, CI, and proof that libvpx links for Linux and Windows.
2. `proto`.
3. In parallel: `server`, agent session logic, Windows capture and input, Windows processes and install, `web`.
4. End to end on Linux, then on Windows runners.
5. Security and correctness review, and fixes.
