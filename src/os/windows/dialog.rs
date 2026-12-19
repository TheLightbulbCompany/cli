//! The question the daemon asks the person, shown by this same program: the daemon starts
//! `lightbulb ask-person` and reads what that child prints. Nobody else's `ask-person` is heard.

use std::cell::Cell;
use std::io;
use std::path::PathBuf;
use std::ptr::null_mut;
use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{HANDLE, HWND, LPARAM, S_FALSE, S_OK, WPARAM};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::StationsAndDesktops::{
    GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW, UOI_FLAGS, UOI_NAME,
    USEROBJECTFLAGS,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Controls::{
    TaskDialogIndirect, TASKDIALOGCONFIG, TASKDIALOG_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION,
    TDF_CALLBACK_TIMER, TDM_CLICK_BUTTON, TDM_ENABLE_BUTTON, TDN_BUTTON_CLICKED, TDN_CREATED,
    TDN_TIMER,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, SendMessageW, SetForegroundWindow, SetProcessDPIAware, SetWindowPos,
    HWND_TOPMOST, SWP_NOMOVE, SWP_NOSIZE, WSF_VISIBLE,
};

/// How long the question stays up.
const LIMIT_MS: usize = 600_000;
/// How long the dialog has the keyboard before a button other than the first can be pressed: what
/// a person was typing into another window (Tab, Enter) must not be a yes.
const SETTLE_MS: usize = 1_500;
/// The first button's id, the others' after it: none is an id Windows uses itself (Esc and the
/// close box answer 2).
const FIRST: i32 = 100;

/// The program that shows a dialog: this one.
pub fn dialog_program() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}

/// `dialog_program`'s arguments for one dialog. No shell reads them.
pub fn dialog_args(title: &str, text: &str, buttons: &[&str]) -> Vec<String> {
    ["ask-person", "--", title, text]
        .iter()
        .chain(buttons)
        .map(|s| s.to_string())
        .collect()
}

/// `lightbulb ask-person -- <title> <text> <button>…`: prints the answer as `dialog` reads it.
/// The exit code: 0 with an answer or when nobody gave one in time, 1 where nobody can be asked.
pub fn ask_person(args: &[String]) -> i32 {
    let [title, text, buttons @ ..] = args else {
        return 2;
    };
    if buttons.is_empty() {
        return 2;
    }
    match ask(title, text, buttons, LIMIT_MS) {
        Ok(Some(b)) => println!("button returned:{b}"),
        Ok(None) => println!("gave up:true"),
        Err(e) => {
            eprintln!("nobody can be asked here: {e}");
            return 1;
        }
    }
    0
}

/// Whether a person could see a window of this process: not from a service or over ssh, which have
/// a desktop nobody looks at, nor on a private desktop some program made.
fn on_a_persons_desktop() -> bool {
    /// Asks window station or desktop `of` for `what`.
    fn about<T>(of: HANDLE, what: i32, mut into: T) -> Option<T> {
        // SAFETY: a handle (a null one is refused) and a buffer of the size given. `T` is only
        // ever a struct or an array of plain numbers.
        let ok = unsafe {
            GetUserObjectInformationW(
                of,
                what,
                (&raw mut into).cast(),
                size_of::<T>() as u32,
                null_mut(),
            )
        };
        (ok != 0).then_some(into)
    }
    let mut session = 0;
    // SAFETY: one out pointer.
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 || session == 0 {
        return false;
    }
    // SAFETY: no pointers; this process's own, neither of which is to be closed.
    let (station, desktop) = unsafe {
        (
            GetProcessWindowStation(),
            GetThreadDesktop(GetCurrentThreadId()),
        )
    };
    let seen = about(station, UOI_FLAGS, USEROBJECTFLAGS::default())
        .is_some_and(|f| f.dwFlags & WSF_VISIBLE as u32 != 0);
    // A longer name does not fit, and is not it.
    let name = about(desktop, UOI_NAME, [0u16; 16]).map(|n| String::from_utf16_lossy(&n));
    seen && name.is_some_and(|n| n.trim_end_matches('\0').eq_ignore_ascii_case("Default"))
}

struct Asked {
    limit_ms: usize,
    gave_up: Cell<bool>,
    /// How many buttons there are.
    buttons: usize,
    /// When it last came to the foreground, in milliseconds since it opened; `None` while it is
    /// behind.
    front_since: Cell<Option<usize>>,
    /// Whether every button can be pressed, not only the first.
    ready: Cell<bool>,
}

impl Asked {
    /// Lets the buttons after the first be pressed, or not.
    fn set_ready(&self, dialog: HWND, ready: bool) {
        self.ready.set(ready);
        for id in (FIRST as usize..).take(self.buttons).skip(1) {
            // SAFETY: the dialog's own window, and a message without pointers.
            unsafe { SendMessageW(dialog, TDM_ENABLE_BUTTON as u32, id, ready.into()) };
        }
    }
}

/// Shows `text` and waits: the button pressed, or `None` after `limit_ms`. Enter, Esc and closing
/// the window are the first of `buttons`; the others work once it has been in front for `SETTLE_MS`.
fn ask(title: &str, text: &str, buttons: &[String], limit_ms: usize) -> io::Result<Option<String>> {
    if !on_a_persons_desktop() {
        return Err(io::Error::other("no desktop"));
    }
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain([0]).collect() };
    let (title, text) = (wide(title), wide(text));
    let names: Vec<Vec<u16>> = buttons.iter().map(|b| wide(b)).collect();
    let rows: Vec<TASKDIALOG_BUTTON> = (FIRST..)
        .zip(&names)
        .map(|(id, name)| TASKDIALOG_BUTTON {
            nButtonID: id,
            pszButtonText: name.as_ptr(),
        })
        .collect();
    let asked = Asked {
        limit_ms,
        gave_up: Cell::new(false),
        buttons: buttons.len(),
        front_since: Cell::new(None),
        ready: Cell::new(false),
    };
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        dwFlags: TDF_CALLBACK_TIMER | TDF_ALLOW_DIALOG_CANCELLATION,
        pszWindowTitle: title.as_ptr(),
        pszContent: text.as_ptr(),
        cButtons: rows.len() as u32,
        pButtons: rows.as_ptr(),
        nDefaultButton: FIRST,
        pfCallback: Some(on_event),
        lpCallbackData: &raw const asked as isize,
        ..Default::default()
    };
    let mut pressed = 0;
    // SAFETY: takes nothing; refused, the text is only less sharp.
    unsafe { SetProcessDPIAware() };
    // SAFETY: `config` and all it points to live until this returns, which is after the last
    // `on_event`; one out pointer, and null for the two answers not asked for.
    let r = unsafe { TaskDialogIndirect(&config, &mut pressed, null_mut(), null_mut()) };
    if r != S_OK {
        return Err(io::Error::other(format!("the dialog failed ({r:#x})")));
    }
    if asked.gave_up.get() {
        return Ok(None);
    }
    let at = usize::try_from(pressed - FIRST).unwrap_or(0);
    Ok(Some(buttons.get(at).unwrap_or(&buttons[0]).clone()))
}

/// Puts the dialog over every other window as it opens, holds back its yes until the person can
/// have seen it, and ends it once its time is up.
unsafe extern "system" fn on_event(
    hwnd: HWND,
    event: u32,
    wparam: WPARAM,
    _: LPARAM,
    asked: isize,
) -> HRESULT {
    // SAFETY: the `Asked` that `ask` gave with this function, alive until the dialog is closed.
    let asked = unsafe { &*(asked as *const Asked) };
    match event as i32 {
        // Windows may keep the keyboard where the person is typing; the dialog is in front anyway.
        TDN_CREATED => {
            asked.set_ready(hwnd, false);
            // SAFETY: the dialog's own window.
            unsafe {
                SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
                SetForegroundWindow(hwnd);
            }
        }
        // About five times a second. `wparam`: how many milliseconds it has been up.
        TDN_TIMER => {
            if wparam >= asked.limit_ms && !asked.gave_up.replace(true) {
                // SAFETY: the dialog's own window, and a message without pointers.
                unsafe { SendMessageW(hwnd, TDM_CLICK_BUTTON as u32, FIRST as usize, 0) };
                return S_OK;
            }
            // SAFETY: takes nothing.
            let front = unsafe { GetForegroundWindow() } == hwnd;
            let since = front.then(|| asked.front_since.get().unwrap_or(wparam));
            asked.front_since.set(since);
            let ready = since.is_some_and(|s| wparam.saturating_sub(s) >= SETTLE_MS);
            if ready != asked.ready.get() {
                asked.set_ready(hwnd, ready);
            }
        }
        // `wparam`: the button's id. However it was pressed, a yes before its time is not taken and
        // the dialog stays.
        TDN_BUTTON_CLICKED if wparam > FIRST as usize && !asked.ready.get() => return S_FALSE,
        _ => {}
    }
    S_OK
}

/// These show real dialogs, for a moment each.
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYEVENTF_KEYUP, VK_MENU};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetWindowLongW, GetWindowTextW, PostMessageW, GWL_EXSTYLE, WM_CLOSE,
        WM_KEYDOWN, WS_EX_TOPMOST,
    };

    const TAB: usize = 0x09;
    const ENTER: usize = 0x0d;
    /// Less than `LIMIT_MS`, so that a test that fails does not wait that long.
    const SOON_MS: usize = 10_000;
    const JOIN: usize = FIRST as usize + 1;
    /// One at a time: each takes the keyboard as it opens, and a yes needs it for `SETTLE_MS`.
    static SCREEN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// What `ask` answers once `act` was done to its window.
    fn asked(title: &str, limit_ms: usize, act: impl FnOnce(HWND)) -> Option<String> {
        let _alone = SCREEN.lock().unwrap_or_else(|e| e.into_inner());
        let name: Vec<u16> = title.encode_utf16().chain([0]).collect();
        let t = title.to_string();
        let asking = std::thread::spawn(move || {
            let buttons = ["Don't join", "Join"].map(String::from);
            ask(&t, "A test.", &buttons, limit_ms)
        });
        let end = Instant::now() + Duration::from_secs(10);
        let window = loop {
            // SAFETY: no class, and a NUL-terminated title.
            let w = unsafe { FindWindowW(std::ptr::null(), name.as_ptr()) };
            // SAFETY: a window, or null, which is refused.
            let style = unsafe { GetWindowLongW(w, GWL_EXSTYLE) } as u32;
            if style & WS_EX_TOPMOST != 0 {
                break w;
            }
            assert!(!asking.is_finished(), "{:?}", asking.join());
            assert!(Instant::now() < end, "no dialog in front");
            std::thread::sleep(Duration::from_millis(20));
        };
        // Until its window takes input, and well before `SETTLE_MS`.
        std::thread::sleep(Duration::from_millis(300));
        act(window);
        asking.join().unwrap().unwrap()
    }

    fn post(window: HWND, message: u32, wparam: usize) {
        // SAFETY: messages without pointers; a window that is gone refuses them.
        assert_ne!(unsafe { PostMessageW(window, message, wparam, 0) }, 0);
    }

    #[test]
    fn enter_declines() {
        let got = asked("lightbulb test: enter", SOON_MS, |w| {
            post(w, WM_KEYDOWN, ENTER)
        });
        assert_eq!(got.as_deref(), Some("Don't join"));
    }

    #[test]
    fn closing_the_window_declines() {
        let got = asked("lightbulb test: close", SOON_MS, |w| post(w, WM_CLOSE, 0));
        assert_eq!(got.as_deref(), Some("Don't join"));
    }

    #[test]
    fn the_button_pressed_is_the_answer() {
        // Pressed until it is taken, which closes the window. It must be in front for that.
        // SAFETY: the window, or one that is gone, which is refused; a buffer with its length.
        let press = |w| unsafe {
            // Shown when the test fails: which window had the keyboard, and was it given up.
            let (mut name, front) = ([0u16; 80], GetForegroundWindow());
            let len = GetWindowTextW(front, name.as_mut_ptr(), name.len() as i32);
            let name = String::from_utf16_lossy(&name[..len as usize]);
            // On GitHub's arm computer Windows' own Search stays in front: a program that sent the
            // last key may take its place.
            if front != w && std::env::var_os("GITHUB_ACTIONS").is_some() {
                keybd_event(VK_MENU as u8, 0, 0, 0);
                keybd_event(VK_MENU as u8, 0, KEYEVENTF_KEYUP, 0);
            }
            let given = SetForegroundWindow(w);
            println!("in front: {name:?}, ours: {}, given: {given}", front == w);
            PostMessageW(w, TDM_CLICK_BUTTON as u32, JOIN, 0) != 0
        };
        let got = asked("lightbulb test: join", SOON_MS, |w| {
            while press(w) {
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        assert_eq!(got.as_deref(), Some("Join"));
    }

    #[test]
    fn a_press_in_the_first_second_does_nothing() {
        let got = asked("lightbulb test: early", SOON_MS, |w| {
            post(w, TDM_CLICK_BUTTON as u32, JOIN);
            post(w, WM_CLOSE, 0);
        });
        assert_eq!(got.as_deref(), Some("Don't join"));
    }

    /// What a person types in a terminal, as the dialog opens over it.
    #[test]
    fn tab_and_enter_at_once_are_no_yes() {
        let got = asked("lightbulb test: tab", SOON_MS, |w| {
            post(w, WM_KEYDOWN, TAB);
            post(w, WM_KEYDOWN, ENTER);
        });
        assert_eq!(got.as_deref(), Some("Don't join"));
    }

    #[test]
    fn no_answer_in_time_is_none() {
        assert_eq!(asked("lightbulb test: time", 1_500, |_| ()), None);
    }

    #[test]
    fn the_first_button_comes_first_and_the_texts_are_arguments() {
        let a = dialog_args("T", "a\nb \" & calc", &["Decline", "Allow"]);
        let want = [
            "ask-person",
            "--",
            "T",
            "a\nb \" & calc",
            "Decline",
            "Allow",
        ];
        assert_eq!(a, want);
        assert_eq!(ask_person(&["T".into(), "x".into()]), 2);
    }
}
