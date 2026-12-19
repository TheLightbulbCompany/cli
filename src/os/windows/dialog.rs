//! The question the daemon asks the person, shown by this same program: the daemon starts
//! `lightbulb ask-person` and reads what that child prints. Nobody else's `ask-person` is heard.

use std::cell::Cell;
use std::io;
use std::path::PathBuf;
use std::ptr::null_mut;
use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{HWND, LPARAM, S_OK, WPARAM};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::StationsAndDesktops::{
    GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
};
use windows_sys::Win32::UI::Controls::{
    TaskDialogIndirect, TASKDIALOGCONFIG, TASKDIALOG_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION,
    TDF_CALLBACK_TIMER, TDM_CLICK_BUTTON, TDN_CREATED, TDN_TIMER,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SendMessageW, SetForegroundWindow, SetProcessDPIAware, SetWindowPos, HWND_TOPMOST, SWP_NOMOVE,
    SWP_NOSIZE, WSF_VISIBLE,
};

/// How long the question stays up.
const LIMIT_MS: usize = 600_000;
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
/// a desktop nobody looks at.
fn on_a_persons_desktop() -> bool {
    let (mut session, mut flags) = (0, USEROBJECTFLAGS::default());
    // SAFETY: one out pointer; then this process's own window station, which is not to be closed,
    // and a buffer of the size given.
    unsafe {
        ProcessIdToSessionId(std::process::id(), &mut session) != 0
            && session != 0
            && GetUserObjectInformationW(
                GetProcessWindowStation(),
                UOI_FLAGS,
                (&raw mut flags).cast(),
                size_of::<USEROBJECTFLAGS>() as u32,
                null_mut(),
            ) != 0
            && flags.dwFlags & WSF_VISIBLE as u32 != 0
    }
}

struct Asked {
    limit_ms: usize,
    gave_up: Cell<bool>,
}

/// Shows `text` and waits: the button pressed, or `None` after `limit_ms`. Enter, Esc and closing
/// the window are the first of `buttons`.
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

/// Puts the dialog over every other window as it opens, and ends it once its time is up.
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
            // SAFETY: the dialog's own window.
            unsafe {
                SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
                SetForegroundWindow(hwnd);
            }
        }
        // `wparam`: how many milliseconds it has been up.
        TDN_TIMER if wparam >= asked.limit_ms && !asked.gave_up.replace(true) => {
            // SAFETY: the dialog's own window, and a message without pointers.
            unsafe { SendMessageW(hwnd, TDM_CLICK_BUTTON as u32, FIRST as usize, 0) };
        }
        _ => {}
    }
    S_OK
}

/// These show real dialogs, for a moment each.
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetWindowLongW, PostMessageW, GWL_EXSTYLE, WM_CLOSE, WM_KEYDOWN, WS_EX_TOPMOST,
    };

    const ENTER: usize = 0x0d;

    /// What `ask` answers once `act` was done to its window.
    fn asked(title: &str, limit_ms: usize, act: impl FnOnce(HWND)) -> Option<String> {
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
        // Until its window takes input.
        std::thread::sleep(Duration::from_millis(500));
        act(window);
        asking.join().unwrap().unwrap()
    }

    fn post(window: HWND, message: u32, wparam: usize) {
        // SAFETY: messages without pointers; a window that is gone refuses them.
        assert_ne!(unsafe { PostMessageW(window, message, wparam, 0) }, 0);
    }

    #[test]
    fn enter_declines() {
        let got = asked("lightbulb test: enter", LIMIT_MS, |w| {
            post(w, WM_KEYDOWN, ENTER)
        });
        assert_eq!(got.as_deref(), Some("Don't join"));
    }

    #[test]
    fn closing_the_window_declines() {
        let got = asked("lightbulb test: close", LIMIT_MS, |w| post(w, WM_CLOSE, 0));
        assert_eq!(got.as_deref(), Some("Don't join"));
    }

    #[test]
    fn the_button_pressed_is_the_answer() {
        let join = FIRST as usize + 1;
        let got = asked("lightbulb test: join", LIMIT_MS, |w| {
            post(w, TDM_CLICK_BUTTON as u32, join)
        });
        assert_eq!(got.as_deref(), Some("Join"));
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
