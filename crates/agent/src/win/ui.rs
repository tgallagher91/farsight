//! What the person at the machine sees: the assist window, the consent question and the
//! banner. Also the clipboard and received files, which must run as the logged-on user.
//!
//! The UI thread runs a plain message loop. A bridge thread waits on the channel and
//! hands each message to the UI thread with `PostMessageW` to a message-only window, so
//! nothing polls. File messages stay on the bridge thread, which writes the files. The
//! UI thread sends through an unbounded queue that the bridge forwards, so a slow
//! session never freezes the window or the Disconnect button.
//!
//! For tests: the window classes and control ids below are public, and nothing else
//! identifies the windows. The consent question is a task dialog titled "Farsight"
//! with the button ids `ID_ALLOW`, `ID_VIEW_ONLY` and `ID_DECLINE`.

#[path = "clipboard.rs"]
mod clipboard;

use crate::files::{Files, one_line};
use crate::platform::{Answer, CodeState, FromUi, ToUi};
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{Receiver, Sender, UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::AddClipboardFormatListener;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::{SS_CENTER, SS_ENDELLIPSIS, SS_NOPREFIX};
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HRESULT, HSTRING, PCWSTR, w};

pub const HUB_CLASS: &str = "FarsightHub";
pub const ASSIST_CLASS: &str = "FarsightAssist";
pub const BANNER_CLASS: &str = "FarsightBanner";
pub const SERVER_CLASS: &str = "FarsightServer";

// Assist window.
pub const ID_INTRO: i32 = 101;
pub const ID_SERVER: i32 = 102;
pub const ID_CODE: i32 = 103;
pub const ID_COPY: i32 = 104;
pub const ID_NEW_CODE: i32 = 105;
pub const ID_STATUS: i32 = 106;
pub const ID_WARNING: i32 = 107;
// Banner.
pub const ID_BANNER_TEXT: i32 = 201;
pub const ID_DISCONNECT: i32 = 202;
// Server address window; its buttons are IDOK and IDCANCEL.
pub const ID_PROMPT: i32 = 301;
pub const ID_ADDRESS: i32 = 302;
pub const ID_ERROR: i32 = 303;
// Consent task dialog.
pub const ID_ALLOW: i32 = 401;
pub const ID_VIEW_ONLY: i32 = 402;
pub const ID_DECLINE: i32 = 403;

/// How long the consent buttons that allow anything ignore input.
const CONSENT_DELAY: Duration = Duration::from_millis(500);
const WM_EVENT: u32 = WM_APP + 1;
const LONGEST_OPERATOR: usize = 64;

type TaskDialogFn =
    unsafe extern "system" fn(*const TASKDIALOGCONFIG, *mut i32, *mut i32, *mut BOOL) -> HRESULT;

/// State of the UI thread. Never hold a borrow across a call into Windows: most of them
/// send messages, which re-enter the window procedures.
#[derive(Default)]
struct App {
    hub: Cell<HWND>,
    assist: Cell<HWND>,
    banner: Cell<HWND>,
    dialog: Cell<HWND>,
    asking: Cell<bool>,
    dismissed: Cell<bool>,
    opened: Cell<Option<Instant>>,
    quitting: Cell<bool>,
    banner_closing: Cell<bool>,
    task_dialog: Cell<Option<TaskDialogFn>>,
    pending_ask: RefCell<Option<(String, String)>>,
    out: RefCell<Option<UnboundedSender<FromUi>>>,
    /// The code the Copy button copies.
    code: RefCell<String>,
    address: RefCell<Option<String>>,
    /// Each window's fonts, made for its DPI.
    fonts: RefCell<Vec<(HWND, Fonts)>>,
}

/// What `bridge` has for the UI thread. WM_EVENT carries nothing but "look here", so a
/// message that another program posts to the hub window can do no more than that.
static EVENTS: std::sync::Mutex<std::collections::VecDeque<Option<ToUi>>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

thread_local! {
    static APP: App = App::default();
}

fn send(m: FromUi) {
    APP.with(|a| {
        if let Some(out) = &*a.out.borrow() {
            let _ = out.send(m);
        }
    });
}

/// Runs the UI on the calling thread until `rx` ends or the person closes it.
/// `assist` is the server of an assist agent, which shows the assist window; otherwise
/// only the banner appears, during sessions.
pub fn run(assist: Option<&str>, rx: Receiver<ToUi>, tx: Sender<FromUi>) {
    // SAFETY: plain Win32 calls on this thread; every window is created and destroyed here.
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        load_comctl();
        register_classes();
        let Ok(hub) = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            &HSTRING::from(HUB_CLASS),
            None,
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        ) else {
            super::log_event("Farsight could not create its user interface window.");
            return;
        };
        APP.with(|a| {
            a.hub.set(hub);
            a.quitting.set(false);
        });
        let _ = AddClipboardFormatListener(hub);

        let (out, out_rx) = unbounded_channel();
        APP.with(|a| *a.out.borrow_mut() = Some(out.clone()));
        let (stop, stop_rx) = oneshot::channel::<()>();
        let files = Files::new(crate::files::downloads());
        let hub_raw = hub.0 as isize;
        let bridge =
            std::thread::spawn(move || bridge(rx, tx, out, out_rx, stop_rx, hub_raw, files));

        if let Some(server) = assist {
            create_assist(server);
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let a = APP.with(|a| a.assist.get());
            if !a.is_invalid() && IsDialogMessageW(a, &msg).as_bool() {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        APP.with(|a| a.quitting.set(true));
        clipboard::stop();
        hide_banner();
        let a = APP.with(|a| a.assist.get());
        if !a.is_invalid() {
            let _ = DestroyWindow(a);
        }
        let _ = DestroyWindow(hub);
        APP.with(|a| {
            a.hub.set(HWND::default());
            a.out.take()
        });
        // Ends the bridge, which deletes unfinished files and drops `tx`.
        drop(stop);
        let _ = bridge.join();
    }
}

/// Waits on the channel without polling: file messages are handled here, the rest are
/// posted to the hub window. `None` tells the UI the channel ended.
fn bridge(
    mut rx: Receiver<ToUi>,
    tx: Sender<FromUi>,
    out: UnboundedSender<FromUi>,
    mut out_rx: UnboundedReceiver<FromUi>,
    mut stop: oneshot::Receiver<()>,
    hub: isize,
    mut files: Files,
) {
    let post = |ev: Option<ToUi>| {
        EVENTS.lock().unwrap().push_back(ev);
        // SAFETY: plain call; a window that is gone makes it fail harmlessly.
        let _ = unsafe { PostMessageW(Some(HWND(hub as _)), WM_EVENT, WPARAM(0), LPARAM(0)) };
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime");
    rt.block_on(async move {
        tokio::spawn(async move {
            while let Some(m) = out_rx.recv().await {
                if tx.send(m).await.is_err() {
                    break;
                }
            }
        });
        loop {
            tokio::select! {
                _ = &mut stop => break,
                m = rx.recv() => match m {
                    None => {
                        post(None);
                        break;
                    }
                    Some(
                        m @ (ToUi::FileBegin { .. }
                        | ToUi::FileChunk { .. }
                        | ToUi::FileEnd { .. }
                        | ToUi::FileCancel { .. }),
                    ) => {
                        for r in files.handle(m) {
                            let _ = out.send(r);
                        }
                    }
                    Some(m) => {
                        if m == ToUi::SessionEnded {
                            files.handle(ToUi::SessionEnded);
                        }
                        post(Some(m));
                    }
                },
            }
        }
    });
}

/// Asks for the server address. `None` if the person cancels.
pub fn ask_server(last: Option<&str>) -> Option<String> {
    // SAFETY: plain Win32 calls on this thread; the window is created and destroyed here.
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        load_comctl();
        register_classes();
        let h = window(
            SERVER_CLASS,
            "Farsight",
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
        )?;
        let prompt = "Enter the address of the Farsight server that the person helping you \
                      gave you, for example support.example.com.";
        child(h, w!("STATIC"), prompt, SS_NOPREFIX.0, ID_PROMPT);
        let edit = child_ex(
            h,
            WS_EX_CLIENTEDGE,
            w!("EDIT"),
            last.unwrap_or_default(),
            WS_TABSTOP.0 | ES_AUTOHSCROLL as u32,
            ID_ADDRESS,
        );
        SendMessageW(
            edit,
            EM_LIMITTEXT,
            Some(WPARAM(farsight_proto::MAX_FIELD)),
            None,
        );
        child(h, w!("STATIC"), "", SS_NOPREFIX.0, ID_ERROR);
        child(
            h,
            w!("BUTTON"),
            "OK",
            WS_TABSTOP.0 | BS_DEFPUSHBUTTON as u32,
            IDOK.0,
        );
        child(h, w!("BUTTON"), "Cancel", WS_TABSTOP.0, IDCANCEL.0);
        layout_server(h);
        centre(h);
        let _ = ShowWindow(h, SW_SHOW);
        let _ = SetForegroundWindow(h);
        let _ = SetFocus(Some(edit));
        SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if !IsDialogMessageW(h, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        APP.with(|a| a.address.take())
    }
}

/// `TaskDialogIndirect`, which only Common Controls 6 has. The manifest in farsight.exe
/// selects version 6; an import would stop the exe from starting where it is missing.
/// Loading it here also gives this thread's standard controls the version 6 look.
fn load_comctl() {
    // SAFETY: `TaskDialogFn` is the real signature.
    let f = unsafe { super::system_fn::<TaskDialogFn>("comctl32.dll", c"TaskDialogIndirect") };
    if f.is_none() {
        super::log_event(
            "Farsight could not load Common Controls 6; it will decline every request.",
        );
    }
    APP.with(|a| a.task_dialog.set(f));
}

type WndProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

unsafe fn register_classes() {
    let procs: [(&str, WndProc); 4] = [
        (HUB_CLASS, hub_proc),
        (ASSIST_CLASS, assist_proc),
        (BANNER_CLASS, banner_proc),
        (SERVER_CLASS, server_proc),
    ];
    // SAFETY: the class name lives for the call; registering twice fails harmlessly.
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default().into();
        for (name, proc_) in procs {
            let name = HSTRING::from(name);
            let class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(proc_),
                hInstance: instance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
                lpszClassName: PCWSTR(name.as_ptr()),
                ..Default::default()
            };
            RegisterClassExW(&class);
        }
    }
}

unsafe fn window(class: &str, title: &str, style: WINDOW_STYLE) -> Option<HWND> {
    // SAFETY: the strings live for the call.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            &HSTRING::from(class),
            &HSTRING::from(title),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1,
            1,
            None,
            None,
            None,
            None,
        )
        .ok()
    }
}

unsafe fn child(parent: HWND, class: PCWSTR, text: &str, style: u32, id: i32) -> HWND {
    // SAFETY: as in `child_ex`.
    unsafe { child_ex(parent, WINDOW_EX_STYLE::default(), class, text, style, id) }
}

unsafe fn child_ex(
    parent: HWND,
    ex: WINDOW_EX_STYLE,
    class: PCWSTR,
    text: &str,
    style: u32,
    id: i32,
) -> HWND {
    // SAFETY: the strings live for the call; the id is passed as the menu handle.
    unsafe {
        CreateWindowExW(
            ex,
            class,
            &HSTRING::from(text),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
            0,
            0,
            0,
            0,
            Some(parent),
            Some(HMENU(id as usize as _)),
            None,
            None,
        )
        .unwrap_or_default()
    }
}

unsafe fn item(h: HWND, id: i32) -> HWND {
    // SAFETY: plain call; an unknown id gives a null handle.
    unsafe { GetDlgItem(Some(h), id).unwrap_or_default() }
}

unsafe fn set_text(h: HWND, id: i32, text: &str) {
    // SAFETY: the string lives for the call.
    unsafe {
        let _ = SetWindowTextW(item(h, id), &HSTRING::from(text));
    }
}

unsafe fn text_of(h: HWND) -> String {
    // SAFETY: the buffer is as long as the length passed.
    unsafe {
        let mut buf = vec![0u16; GetWindowTextLengthW(h) as usize + 1];
        let n = GetWindowTextW(h, &mut buf);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}

/// The system message font (Segoe UI by default) at the window's DPI, and a large one.
struct Fonts {
    dpi: u32,
    normal: HFONT,
    big: HFONT,
}

unsafe fn fonts(h: HWND) -> (u32, HFONT, HFONT) {
    // SAFETY: plain GDI calls; the fonts are deleted when replaced or in `free_fonts`.
    unsafe {
        let dpi = GetDpiForWindow(h).max(96);
        let known = APP.with(|a| {
            let fonts = a.fonts.borrow();
            let f = fonts.iter().find(|(w, _)| *w == h).map(|(_, f)| f);
            f.map(|f| (f.dpi, f.normal, f.big))
        });
        if let Some(f) = known
            && f.0 == dpi
        {
            return f;
        }
        let mut m = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        let _ = SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            m.cbSize,
            Some(&mut m as *mut _ as _),
            0,
            dpi,
        );
        let mut lf = m.lfMessageFont;
        let normal = CreateFontIndirectW(&lf);
        lf.lfHeight = lf.lfHeight * 5 / 2;
        lf.lfWeight = 600;
        let big = CreateFontIndirectW(&lf);
        free_fonts(h);
        let new = Fonts { dpi, normal, big };
        APP.with(|a| a.fonts.borrow_mut().push((h, new)));
        (dpi, normal, big)
    }
}

unsafe fn free_fonts(h: HWND) {
    let old = APP.with(|a| {
        let mut fonts = a.fonts.borrow_mut();
        let i = fonts.iter().position(|(w, _)| *w == h)?;
        Some(fonts.swap_remove(i).1)
    });
    if let Some(f) = old {
        // SAFETY: fonts this thread made. On a DPI change the children still hold them
        // until the layout sets the new ones; a deleted HFONT there is a stale handle that
        // GDI checks, not memory that is read.
        unsafe {
            let _ = DeleteObject(f.normal.into());
            let _ = DeleteObject(f.big.into());
        }
    }
}

/// Size of `text` in `font`: one line if `width` is 0, else wrapped to `width`.
unsafe fn measure(h: HWND, font: HFONT, text: &str, width: i32) -> (i32, i32) {
    if text.is_empty() && width > 0 {
        return (0, 0);
    }
    // SAFETY: the DC is released and its font restored before returning.
    unsafe {
        let dc = GetDC(Some(h));
        let old = SelectObject(dc, font.into());
        let mut buf: Vec<u16> = if text.is_empty() { "X" } else { text }
            .encode_utf16()
            .collect();
        let mut r = RECT {
            right: width,
            ..Default::default()
        };
        let lines = if width > 0 {
            DT_WORDBREAK
        } else {
            DT_SINGLELINE
        };
        DrawTextW(dc, &mut buf, &mut r, lines | DT_CALCRECT | DT_NOPREFIX);
        SelectObject(dc, old);
        ReleaseDC(Some(h), dc);
        (r.right, r.bottom)
    }
}

unsafe fn place(h: HWND, id: i32, font: HFONT, x: i32, y: i32, w: i32, height: i32) {
    // SAFETY: plain calls on a child of `h`, on its thread.
    unsafe {
        let c = item(h, id);
        SendMessageW(
            c,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        let _ = SetWindowPos(c, None, x, y, w, height, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Places wrapped text and returns the y below it.
unsafe fn place_text(h: HWND, id: i32, font: HFONT, x: i32, y: i32, w: i32) -> i32 {
    // SAFETY: as in `place` and `measure`.
    unsafe {
        let height = measure(h, font, &text_of(item(h, id)), w).1;
        place(h, id, font, x, y, w, height);
        y + height
    }
}

unsafe fn button_width(h: HWND, font: HFONT, id: i32, dpi: u32) -> i32 {
    // SAFETY: as in `measure`.
    unsafe { (measure(h, font, &text_of(item(h, id)), 0).0 + scale(24, dpi)).max(scale(88, dpi)) }
}

fn scale(v: i32, dpi: u32) -> i32 {
    v * dpi as i32 / 96
}

unsafe fn resize_client(h: HWND, dpi: u32, w: i32, height: i32) {
    // SAFETY: plain calls with valid out pointers, on the window's thread.
    unsafe {
        let style = WINDOW_STYLE(GetWindowLongPtrW(h, GWL_STYLE) as u32);
        let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(h, GWL_EXSTYLE) as u32);
        let mut r = RECT {
            right: w,
            bottom: height,
            ..Default::default()
        };
        let _ = AdjustWindowRectExForDpi(&mut r, style, false, ex, dpi);
        let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
        let _ = SetWindowPos(h, None, 0, 0, r.right - r.left, r.bottom - r.top, flags);
    }
}

unsafe fn work_area(h: HWND) -> RECT {
    // SAFETY: plain calls with valid out pointers.
    unsafe {
        let mut r = RECT::default();
        let _ = GetWindowRect(h, &mut r);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST), &mut mi);
        mi.rcWork
    }
}

unsafe fn centre(h: HWND) {
    // SAFETY: plain calls with valid out pointers, on the window's thread.
    unsafe {
        let (mut r, work) = (RECT::default(), work_area(h));
        let _ = GetWindowRect(h, &mut r);
        let x = work.left + (work.right - work.left - (r.right - r.left)) / 2;
        let y = work.top + (work.bottom - work.top - (r.bottom - r.top)) / 2;
        let _ = SetWindowPos(
            h,
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Moves `h` back inside the work area of the nearest monitor.
unsafe fn keep_visible(h: HWND) {
    // SAFETY: plain calls with valid out pointers, on the window's thread.
    unsafe {
        let (mut r, work) = (RECT::default(), work_area(h));
        let _ = GetWindowRect(h, &mut r);
        let x = r.left.min(work.right - (r.right - r.left)).max(work.left);
        let y = r.top.min(work.bottom - (r.bottom - r.top)).max(work.top);
        if (x, y) != (r.left, r.top) {
            let _ = SetWindowPos(
                h,
                None,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

unsafe fn dpi_changed(h: HWND, lp: LPARAM, layout: unsafe fn(HWND)) {
    // SAFETY: WM_DPICHANGED passes the suggested window rectangle. Another process cannot
    // pass a pointer of its own: the system copies the rectangle when it sends the message
    // across processes, and refuses to post it (part 6 of tests/windows checks this).
    unsafe {
        let r = *(lp.0 as *const RECT);
        let flags = SWP_NOZORDER | SWP_NOACTIVATE;
        let _ = SetWindowPos(
            h,
            None,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            flags,
        );
        layout(h);
    }
}

fn command(wp: WPARAM) -> Option<i32> {
    // Only clicks and IsDialogMessage's IDOK/IDCANCEL; edit notifications carry a code.
    (wp.0 >> 16 & 0xFFFF == BN_CLICKED as usize).then_some((wp.0 & 0xFFFF) as i32)
}

/// Ends `run`, after the consent question if one is open.
fn quit() {
    let (first, asking) = APP.with(|a| (!a.quitting.replace(true), a.asking.get()));
    if !first {
        return;
    }
    if asking {
        dismiss();
    } else {
        // SAFETY: no preconditions.
        unsafe { PostQuitMessage(0) };
    }
}

unsafe extern "system" fn hub_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: messages for our hub window, on its thread.
    unsafe {
        match msg {
            WM_EVENT => {
                // Not locked while handling: that can run a dialog, which comes back here.
                loop {
                    let next = EVENTS.lock().unwrap().pop_front();
                    let Some(ev) = next else { break };
                    handle(ev);
                }
            }
            WM_CLIPBOARDUPDATE => {
                if let Some(m) = clipboard::changed(h) {
                    send(m);
                }
            }
            _ => return DefWindowProcW(h, msg, wp, lp),
        }
        LRESULT(0)
    }
}

unsafe fn handle(ev: Option<ToUi>) {
    // SAFETY: called on the UI thread, which owns every window used here.
    unsafe {
        match ev {
            None => quit(),
            // A code shown while asking does not cancel the question: the used code may
            // simply be replaced. SessionEnded, another Ask or the channel ending do.
            Some(ToUi::Code(state)) => update_assist(state),
            Some(ToUi::Ask { operator, server }) => ask(operator, server),
            Some(ToUi::SessionStarted { operator, control }) => {
                clipboard::start();
                show_banner(&operator, control);
            }
            Some(ToUi::SessionEnded) => {
                dismiss();
                clipboard::stop();
                hide_banner();
            }
            Some(ToUi::Clipboard(text)) => {
                if clipboard::active() {
                    clipboard::write(APP.with(|a| a.hub.get()), &text);
                }
            }
            // File messages are handled on the bridge thread.
            Some(_) => {}
        }
    }
}

// Assist window.

unsafe fn create_assist(server: &str) {
    // SAFETY: plain calls on the UI thread; the strings live for each call.
    unsafe {
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let Some(h) = window(ASSIST_CLASS, "Farsight", style) else {
            return quit();
        };
        APP.with(|a| a.assist.set(h));
        let intro = "Farsight lets someone help you by seeing and controlling this computer \
                     while this window is open.";
        let server = format!("Server: {}", one_line(server, 200));
        let warning = "Only give this code to someone you contacted yourself and trust. Never \
                       give it to someone who called or messaged you first. Closing this \
                       window ends the connection.";
        let text = SS_NOPREFIX.0;
        child(h, w!("STATIC"), intro, text, ID_INTRO);
        child(h, w!("STATIC"), &server, text, ID_SERVER);
        child(h, w!("STATIC"), "", text | SS_CENTER.0, ID_CODE);
        child(h, w!("BUTTON"), "&Copy code", WS_TABSTOP.0, ID_COPY);
        child(
            h,
            w!("BUTTON"),
            "&Get a new code",
            WS_TABSTOP.0,
            ID_NEW_CODE,
        );
        child(h, w!("STATIC"), "", text, ID_STATUS);
        child(h, w!("STATIC"), warning, text, ID_WARNING);
        update_assist(CodeState::Connecting);
        centre(h);
        let _ = ShowWindow(h, SW_SHOW);
        let _ = SetForegroundWindow(h);
    }
}

unsafe fn update_assist(state: CodeState) {
    let h = APP.with(|a| a.assist.get());
    if h.is_invalid() {
        return;
    }
    let none = "—".to_string();
    let (code, status, ready, new_code) = match state {
        CodeState::Connecting => (none, "Connecting to the server…".to_string(), false, false),
        CodeState::Ready(code) => (
            one_line(&code, 32),
            "Read this code to the person helping you. It works once and expires after \
             10 minutes."
                .to_string(),
            true,
            false,
        ),
        CodeState::TooManyAttempts => (
            none,
            "Too many wrong attempts, so there is no code now. When you are ready, get a \
             new code."
                .to_string(),
            false,
            true,
        ),
        CodeState::Failed(why) => (
            none,
            format!("Could not connect: {}", one_line(&why, 200)),
            false,
            false,
        ),
    };
    APP.with(|a| *a.code.borrow_mut() = if ready { code.clone() } else { String::new() });
    // SAFETY: `h` is our assist window.
    unsafe {
        set_text(h, ID_CODE, &code);
        set_text(h, ID_STATUS, &status);
        let (copy, again) = (item(h, ID_COPY), item(h, ID_NEW_CODE));
        let _ = EnableWindow(copy, ready);
        let _ = EnableWindow(again, true);
        let _ = ShowWindow(again, if new_code { SW_SHOW } else { SW_HIDE });
        layout_assist(h);
        if GetForegroundWindow() == h {
            let focus = match (ready, new_code) {
                (true, _) => copy,
                (_, true) => again,
                _ => h,
            };
            let _ = SetFocus(Some(focus));
        }
    }
}

unsafe fn layout_assist(h: HWND) {
    // SAFETY: plain calls on our window and its children, on their thread.
    unsafe {
        let (dpi, font, big) = fonts(h);
        let s = |v| scale(v, dpi);
        let (m, w) = (s(16), s(400));
        let mut y = place_text(h, ID_INTRO, font, m, m, w) + s(8);
        y = place_text(h, ID_SERVER, font, m, y, w) + s(12);
        let code_height = measure(h, big, "0", 0).1;
        place(h, ID_CODE, big, m, y, w, code_height);
        y += code_height + s(8);
        let button_height = measure(h, font, "X", 0).1 + s(12);
        let mut x = m;
        for id in [ID_COPY, ID_NEW_CODE] {
            let bw = button_width(h, font, id, dpi);
            place(h, id, font, x, y, bw, button_height);
            x += bw + s(8);
        }
        y += button_height + s(12);
        y = place_text(h, ID_STATUS, font, m, y, w) + s(12);
        y = place_text(h, ID_WARNING, font, m, y, w);
        resize_client(h, dpi, w + 2 * m, y + m);
    }
}

unsafe extern "system" fn assist_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: messages for our assist window, on its thread.
    unsafe {
        match msg {
            WM_COMMAND => match command(wp) {
                Some(ID_COPY) => {
                    let code = APP.with(|a| a.code.borrow().clone());
                    if !code.is_empty() {
                        clipboard::write(APP.with(|a| a.hub.get()), &code);
                    }
                }
                Some(ID_NEW_CODE) => {
                    send(FromUi::NewCode);
                    // Focus must not stay on a disabled button, or the keyboard goes dead.
                    let _ = SetFocus(Some(h));
                    let _ = EnableWindow(item(h, ID_NEW_CODE), false);
                }
                // Escape.
                Some(id) if id == IDCANCEL.0 => {
                    let _ = DestroyWindow(h);
                }
                _ => {}
            },
            WM_DPICHANGED => dpi_changed(h, lp, layout_assist),
            WM_DESTROY => {
                APP.with(|a| a.assist.set(HWND::default()));
                quit();
            }
            WM_NCDESTROY => free_fonts(h),
            _ => return DefWindowProcW(h, msg, wp, lp),
        }
        LRESULT(0)
    }
}

// Consent.

/// Shows the consent question, and any that arrive while it is open, one at a time.
unsafe fn ask(operator: String, server: String) {
    if APP.with(|a| a.asking.get()) {
        // A new question replaces the open one, which gets no answer.
        APP.with(|a| *a.pending_ask.borrow_mut() = Some((operator, server)));
        dismiss();
        return;
    }
    let mut next = Some((operator, server));
    while let Some((operator, server)) = next {
        // SAFETY: called on the UI thread.
        if let Some(answer) = unsafe { consent(&operator, &server) } {
            send(FromUi::Answer(answer));
        }
        next = APP.with(|a| a.pending_ask.take());
        if APP.with(|a| a.quitting.get()) {
            // SAFETY: no preconditions.
            unsafe { PostQuitMessage(0) };
            return;
        }
    }
}

/// Closes an open consent question without an answer: the session that asked is over.
fn dismiss() {
    let dialog = APP.with(|a| {
        if a.asking.get() {
            a.dismissed.set(true);
        }
        a.dialog.get()
    });
    if !dialog.is_invalid() {
        // SAFETY: the dialog belongs to this thread; Decline is always enabled.
        unsafe {
            SendMessageW(
                dialog,
                TDM_CLICK_BUTTON.0 as u32,
                Some(WPARAM(ID_DECLINE as usize)),
                None,
            );
        }
    }
}

/// `None` if dismissed. Without Common Controls 6 every request is declined.
unsafe fn consent(operator: &str, server: &str) -> Option<Answer> {
    let Some(task_dialog) = APP.with(|a| a.task_dialog.get()) else {
        return Some(Answer::Decline);
    };
    let operator = match one_line(operator, LONGEST_OPERATOR) {
        o if o.is_empty() => "Someone".to_string(),
        o => o,
    };
    let server = one_line(server, 200);
    let title = HSTRING::from("Farsight");
    let main = HSTRING::from(format!("{operator} wants to connect to this computer"));
    let content = HSTRING::from(format!(
        "The connection goes through the server {server}.\n\n\
         Allow control: {operator} can see your screen and use this computer as if sitting \
         at it.\n\
         View only: {operator} can see your screen but cannot use your mouse or keyboard.\n\
         Decline: {operator} gets nothing.\n\n\
         Only allow someone you contacted yourself and trust. You can end the connection \
         at any time with the Disconnect button."
    ));
    let buttons = [
        (ID_ALLOW, w!("&Allow control")),
        (ID_VIEW_ONLY, w!("&View only")),
        (ID_DECLINE, w!("&Decline")),
    ]
    .map(|(id, text)| TASKDIALOG_BUTTON {
        nButtonID: id,
        pszButtonText: text,
    });
    let parent = APP.with(|a| a.assist.get());
    // SAFETY: our own window, or none.
    unsafe {
        if !parent.is_invalid() && IsIconic(parent).as_bool() {
            let _ = ShowWindow(parent, SW_RESTORE);
        }
    }
    let mut flags = TDF_ALLOW_DIALOG_CANCELLATION | TDF_CALLBACK_TIMER;
    if !parent.is_invalid() {
        flags |= TDF_POSITION_RELATIVE_TO_WINDOW;
    }
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: parent,
        dwFlags: flags,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        Anonymous1: TASKDIALOGCONFIG_0 {
            pszMainIcon: TD_WARNING_ICON,
        },
        pszMainInstruction: PCWSTR(main.as_ptr()),
        pszContent: PCWSTR(content.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: ID_DECLINE,
        pfCallback: Some(consent_callback),
        ..Default::default()
    };
    APP.with(|a| {
        a.asking.set(true);
        a.dismissed.set(false);
        a.opened.set(Some(Instant::now()));
    });
    let mut button = 0;
    // SAFETY: `config` and the strings it points to outlive the modal call.
    let result = unsafe {
        task_dialog(
            &config,
            &mut button,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    let dismissed = APP.with(|a| {
        a.asking.set(false);
        a.dialog.set(HWND::default());
        a.dismissed.get()
    });
    if dismissed {
        return None;
    }
    Some(match button {
        ID_ALLOW if result.is_ok() => Answer::Control,
        ID_VIEW_ONLY if result.is_ok() => Answer::ViewOnly,
        // Decline, Escape, the close button, or a failure.
        _ => Answer::Decline,
    })
}

/// Keeps "Allow control" and "View only" disabled, and ignores them, for the first
/// half second, so a key press meant for another window cannot allow anything.
unsafe extern "system" fn consent_callback(
    h: HWND,
    msg: u32,
    wp: WPARAM,
    _lp: LPARAM,
    _data: isize,
) -> HRESULT {
    let enable = |on: bool| {
        for id in [ID_ALLOW, ID_VIEW_ONLY] {
            // SAFETY: `h` is the task dialog calling us.
            unsafe {
                SendMessageW(
                    h,
                    TDM_ENABLE_BUTTON.0 as u32,
                    Some(WPARAM(id as usize)),
                    Some(LPARAM(on as isize)),
                );
            }
        }
    };
    match TASKDIALOG_NOTIFICATIONS(msg as _) {
        TDN_CREATED => {
            APP.with(|a| a.dialog.set(h));
            enable(false);
        }
        TDN_TIMER if wp.0 as u128 >= CONSENT_DELAY.as_millis() => enable(true),
        TDN_BUTTON_CLICKED if [ID_ALLOW, ID_VIEW_ONLY].contains(&(wp.0 as i32)) => {
            let early = APP.with(|a| {
                a.dismissed.get() || a.opened.get().is_none_or(|t| t.elapsed() < CONSENT_DELAY)
            });
            if early {
                return S_FALSE;
            }
        }
        _ => {}
    }
    S_OK
}

// Banner.

unsafe fn show_banner(operator: &str, control: bool) {
    let operator = match one_line(operator, LONGEST_OPERATOR) {
        o if o.is_empty() => "Someone".to_string(),
        o => o,
    };
    let text = if control {
        format!("{operator} is connected and can control this computer")
    } else {
        format!("{operator} is connected and can see this screen")
    };
    // SAFETY: plain Win32 calls on the UI thread.
    unsafe {
        let h = APP.with(|a| a.banner.get());
        if !h.is_invalid() {
            let _ = SetWindowTextW(h, &HSTRING::from(text.as_str()));
            set_text(h, ID_BANNER_TEXT, &text);
            let _ = EnableWindow(item(h, ID_DISCONNECT), true);
            layout_banner(h);
            return keep_visible(h);
        }
        let mut primary = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(
            MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY),
            &mut primary,
        );
        let work = primary.rcWork;
        let Ok(h) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            &HSTRING::from(BANNER_CLASS),
            &HSTRING::from(text.as_str()),
            WS_POPUP | WS_BORDER,
            work.left,
            work.top,
            1,
            1,
            None,
            None,
            None,
            None,
        ) else {
            // The host ends the session when the UI cannot show it.
            return quit();
        };
        APP.with(|a| a.banner.set(h));
        child(
            h,
            w!("STATIC"),
            &text,
            SS_NOPREFIX.0 | SS_ENDELLIPSIS.0,
            ID_BANNER_TEXT,
        );
        child(h, w!("BUTTON"), "Disconnect", 0, ID_DISCONNECT);
        layout_banner(h);
        let mut r = RECT::default();
        let _ = GetWindowRect(h, &mut r);
        let x = work.left + (work.right - work.left - (r.right - r.left)) / 2;
        let flags = SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
        let _ = SetWindowPos(h, Some(HWND_TOPMOST), x, work.top, 0, 0, flags);
        SetTimer(Some(h), 1, 1000, None);
    }
}

unsafe fn hide_banner() {
    let h = APP.with(|a| a.banner.replace(HWND::default()));
    if !h.is_invalid() {
        APP.with(|a| a.banner_closing.set(true));
        // SAFETY: our banner, on its thread.
        let _ = unsafe { DestroyWindow(h) };
        APP.with(|a| a.banner_closing.set(false));
    }
}

unsafe fn layout_banner(h: HWND) {
    // SAFETY: plain calls on our window and its children, on their thread.
    unsafe {
        let (dpi, font, _) = fonts(h);
        let s = |v| scale(v, dpi);
        let (text_w, text_h) = measure(h, font, &text_of(item(h, ID_BANNER_TEXT)), 0);
        let text_w = text_w.min(s(560));
        let (bw, bh) = (button_width(h, font, ID_DISCONNECT, dpi), text_h + s(12));
        let m = s(8);
        place(
            h,
            ID_BANNER_TEXT,
            font,
            m + s(4),
            m + (bh - text_h) / 2,
            text_w,
            text_h,
        );
        place(h, ID_DISCONNECT, font, m + s(16) + text_w, m, bw, bh);
        resize_client(h, dpi, text_w + bw + s(28) + m, bh + 2 * m);
    }
}

/// Puts the banner back on top, shown, and on screen.
unsafe fn reassert(h: HWND) {
    // SAFETY: plain calls on our banner, on its thread.
    unsafe {
        if IsIconic(h).as_bool() || !IsWindowVisible(h).as_bool() {
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        }
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
        keep_visible(h);
    }
}

unsafe extern "system" fn banner_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: messages for our banner, on its thread. The system copies the WINDOWPOS and
    // RECT of messages sent from other processes, and refuses to post them; see dpi_changed.
    unsafe {
        match msg {
            // Dragging anywhere but the button moves it.
            WM_NCHITTEST => {
                let hit = DefWindowProcW(h, msg, wp, lp);
                return if hit.0 == HTCLIENT as isize {
                    LRESULT(HTCAPTION as isize)
                } else {
                    hit
                };
            }
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_CLOSE => {}
            WM_SYSCOMMAND
                if matches!(wp.0 as u32 & 0xFFF0, SC_CLOSE | SC_MINIMIZE | SC_MAXIMIZE) => {}
            WM_WINDOWPOSCHANGING => {
                if !APP.with(|a| a.banner_closing.get()) {
                    let pos = &mut *(lp.0 as *mut WINDOWPOS);
                    pos.flags &= !SWP_HIDEWINDOW;
                }
                return DefWindowProcW(h, msg, wp, lp);
            }
            WM_TIMER | WM_DISPLAYCHANGE => reassert(h),
            WM_DPICHANGED => {
                dpi_changed(h, lp, layout_banner);
                keep_visible(h);
            }
            WM_COMMAND if command(wp) == Some(ID_DISCONNECT) => {
                send(FromUi::Disconnect);
                let _ = EnableWindow(item(h, ID_DISCONNECT), false);
            }
            WM_NCDESTROY => free_fonts(h),
            _ => return DefWindowProcW(h, msg, wp, lp),
        }
        LRESULT(0)
    }
}

// Server address window.

unsafe fn layout_server(h: HWND) {
    // SAFETY: plain calls on our window and its children, on their thread.
    unsafe {
        let (dpi, font, _) = fonts(h);
        let s = |v| scale(v, dpi);
        let (m, w) = (s(16), s(360));
        let mut y = place_text(h, ID_PROMPT, font, m, m, w) + s(8);
        let line = measure(h, font, "X", 0).1;
        place(h, ID_ADDRESS, font, m, y, w, line + s(10));
        y += line + s(10) + s(8);
        let error = place_text(h, ID_ERROR, font, m, y, w);
        y = if error > y { error + s(8) } else { y };
        let (ok, cancel) = (
            button_width(h, font, IDOK.0, dpi),
            button_width(h, font, IDCANCEL.0, dpi),
        );
        let bh = line + s(12);
        place(h, IDCANCEL.0, font, m + w - cancel, y, cancel, bh);
        place(h, IDOK.0, font, m + w - cancel - s(8) - ok, y, ok, bh);
        resize_client(h, dpi, w + 2 * m, y + bh + m);
    }
}

unsafe extern "system" fn server_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: messages for our server window, on its thread.
    unsafe {
        match msg {
            WM_COMMAND => match command(wp) {
                Some(id) if id == IDOK.0 => {
                    match crate::net::parse_origin(text_of(item(h, ID_ADDRESS)).trim()) {
                        Ok(origin) => {
                            APP.with(|a| *a.address.borrow_mut() = Some(origin));
                            let _ = DestroyWindow(h);
                        }
                        Err(why) => {
                            set_text(h, ID_ERROR, &one_line(&why, 200));
                            layout_server(h);
                            let _ = SetFocus(Some(item(h, ID_ADDRESS)));
                        }
                    }
                }
                Some(id) if id == IDCANCEL.0 => {
                    let _ = DestroyWindow(h);
                }
                _ => {}
            },
            WM_DPICHANGED => dpi_changed(h, lp, layout_server),
            WM_DESTROY => PostQuitMessage(0),
            WM_NCDESTROY => free_fonts(h),
            _ => return DefWindowProcW(h, msg, wp, lp),
        }
        LRESULT(0)
    }
}

#[cfg(test)]
mod tests {
    /// Shows nothing: finds the task dialog through the embedded manifest, with the DLL
    /// search restricted as `main` restricts it.
    #[test]
    fn task_dialog_available() {
        super::super::harden_dll_search();
        super::load_comctl();
        assert!(super::APP.with(|a| a.task_dialog.get()).is_some());
    }
}
