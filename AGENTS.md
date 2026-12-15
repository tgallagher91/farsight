# Working on Farsight

Farsight lets an operator see and control a Windows computer from a browser, through a server they host. The agent on the Windows machine runs as SYSTEM, so a mistake here can hand someone a whole computer. Security comes before convenience and speed.

Read [docs/design.md](docs/design.md) before you change behaviour. It is the agreed design: the protocol, the trust rules, the Windows rules and what is not in version 1. If a change departs from it, update it in the same pull request.

## Build and test

You need only Docker and bash. Never install a toolchain on the host.

```
./x check    # formatting and lint for Linux, Windows and WebAssembly; warnings are errors
./x test     # tests on Linux, and the WebAssembly under Node
./x agent    # dist/farsight.exe
./x server   # dist/farsight-server
./x web      # web/pkg
./x e2e      # server, test-pattern agent and web page in headless Chromium, on Linux
./x windows  # what tests/windows needs on a Windows runner; see .github/workflows/windows.yml
./x all      # everything; run this before you open a pull request
./x cargo ARGS...
```

Run `./x` with no arguments for the full list. The first run builds the image and takes several minutes.

- Parallel checkouts need separate caches: set `XDG_CACHE_HOME`.
- After you change dependencies, run `./x cargo check` once without `--locked`, and commit `Cargo.lock`.
- The `windows` crate is pinned to an exact version and its API changes between releases. Read the docs for that version.

## Where things are

| Path | What it is |
|---|---|
| `crates/proto` | Messages, handshake, encryption, limits. Also compiled to WebAssembly for the viewer |
| `crates/server` | Login, machine list, relay, audit log |
| `crates/agent` | `farsight.exe`. `src/platform.rs` is the line between session logic and the operating system |
| `crates/agent/src/win` | Everything that calls Windows |
| `crates/agent/src/fake.rs` | A test pattern in place of Windows, so the session logic runs on Linux |
| `web` | Console and viewer: plain HTML, CSS and JavaScript. `web/pkg` is generated |

`crates/proto` is the contract between all the parts. When you change a message, change the agent, the viewer and `docs/design.md` with it.

## Rules that must hold

- The agent decides who gets in and what they may do. Check every viewer message against the session's scope in the agent. Hiding a button in the browser is not a check.
- Treat everything from the viewer, the server and the `ui` process as hostile. Bound every length and count.
- The server never receives an access key or the last six digits of an assist code.
- No fallback around the handshake, and no unencrypted mode.
- A session is always visible to a person who is logged on, and they can end it. Do not add a hidden or silent mode, or a way to turn off the banner.
- In assist mode, capture nothing before the person agrees.
- A SYSTEM process never opens a path or runs a command that a viewer, a user or the server supplied. Received files are handled as the logged-on user.
- Never log keys, codes, tokens, passwords, cookies, session ids, clipboard text or typed text.
- The server gets no plugins, no scripting and no setup page in the browser.

## Code

- Write the smallest code that is correct. No abstraction with one use, no option nobody asked for. Prefer the standard library, then what is already a dependency.
- Do not cut input validation, security checks, or error handling that prevents data loss.
- Comment only what the code cannot say. Mark a deliberate shortcut with `ponytail:` and its limit.
- Every `unsafe` block has a `SAFETY` comment that is true.
- Non-trivial logic gets one small test, with `cargo test` or plain Node. A bug fix gets a test that fails without it.
- Do not copy code from RustDesk, Sunshine or any other GPL or AGPL project. This repository is Apache-2.0.
- New dependencies need a licence that `crates/agent/about.toml` accepts, and a reason.

## Testing on Windows

Running `farsight.exe` can capture the screen, move the mouse and install a SYSTEM service.

- On a computer someone is using, run only commands that show no window, send no input, change no setting and need no elevation, such as `--version`, `--help` and `selftest-encode`.
- Never write captured pixels to a file, a log or test output.
- Test input, the service, UAC prompts and the lock screen on a throwaway virtual machine or a CI runner.

## Pull requests

- One subject per pull request. Say what changed, why, and how you tested it. List what you did not test.
- Do not push to `main`, force-push, or merge your own pull request, unless a maintainer asks.
- [REVIEW.md](REVIEW.md) says what reviewers look for.
- This repository is public. Put no personal names, email addresses, machine names, local paths or secrets in files, commit messages or pull requests.
- Once there is a release, do not describe an unfixed vulnerability in a public issue, commit or pull request. Tell the maintainer privately.
