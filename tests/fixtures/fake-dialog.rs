//! Stands in for the program that shows dialogs, in the Windows tests (`common::fake_dialog`).
//! In its own folder it writes each dialog's arguments, a line each, to `args.<pid>` and `log`, its
//! title to `started` and its pid to `pids`; then it answers by `rules`, or waits for a file
//! `<title>.answer` and prints what that holds (nothing: Allow), or takes a file `answer`, the name
//! of the button one dialog is clicked.

use std::io::Write;
use std::{env, fs, process, thread, time::Duration};

fn main() {
    let dir = env::current_exe().unwrap().parent().unwrap().to_path_buf();
    let args: Vec<String> = env::args().skip(1).collect();
    let title = args.iter().skip_while(|a| *a != "--").nth(1);
    let title = title.cloned().unwrap_or_default();
    let text: String = args.iter().map(|a| format!("{a}\n")).collect();
    let note = |name: &str, line: &str| {
        let mut f = fs::OpenOptions::new();
        let f = f.create(true).append(true).open(dir.join(name));
        f.unwrap().write_all(line.as_bytes()).unwrap();
    };
    let pid = process::id();
    note(&format!("args.{pid}"), &text);
    note("log", &text);
    note("started", &format!("{title}\n"));
    note("pids", &format!("{pid}\n"));
    let pids = fs::read_to_string(dir.join("pids")).unwrap();
    for rule in fs::read_to_string(dir.join("rules")).unwrap().lines() {
        let (has, answer) = rule.split_once('\t').unwrap();
        let hit = match has {
            "#1" => pids.lines().count() == 1,
            _ => text.contains(has),
        };
        if hit {
            return println!("{answer}");
        }
    }
    loop {
        if let Ok(answer) = fs::read_to_string(dir.join(format!("{title}.answer"))) {
            let allow = "button returned:Allow, gave up:false";
            return println!("{}", if answer.is_empty() { allow } else { &answer });
        }
        let mine = dir.join(format!("answer.{pid}"));
        if fs::rename(dir.join("answer"), &mine).is_ok() {
            let button = fs::read_to_string(mine).unwrap();
            return println!("button returned:{button}, gave up:false");
        }
        thread::sleep(Duration::from_millis(20));
    }
}
