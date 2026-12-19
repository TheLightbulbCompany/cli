#![cfg(windows)]
use std::time::Duration;
use windows_spike::*;

const HELPER: &str = env!("CARGO_BIN_EXE_spike");

#[test]
fn s1_a_standard_user_registers_a_logon_task() {
    let said = as_standard_user(HELPER, &format!("tasks {}", my_sid()));
    println!("S1: see the lines above");
    assert!(said.contains("logon trigger naming itself + every minute: exit=0"));
    assert!(said.contains("stored: logon trigger=true for me=true minute=true"));
    // The control: the same file naming someone else is refused.
    assert!(said.contains("logon trigger naming somebody else: exit=1"));
}

#[test]
fn s2_an_interactive_task_runs_on_demand() {
    println!("S2: the test itself: {} {}", who(), desktop());
    let me = my_sid();
    let run = |logon: &str| {
        let file = std::env::temp_dir().join(format!("spike-{}", unique()));
        let xml = file.with_extension("xml");
        let args = format!("desktop \"{}\"", file.display());
        std::fs::write(&xml, task_xml(&me, "", logon, HELPER, &args)).unwrap();
        let task = format!("Lightbulb spike {logon} {me}");
        let made = schtasks(&["/Create", "/F", "/TN", &task, "/XML", xml.to_str().unwrap()]);
        let ran = schtasks(&["/Run", "/TN", &task]);
        println!("S2: {logon}: create={made:?} run={ran:?}");
        let mut said = None;
        for _ in 0..60 {
            said = std::fs::read_to_string(&file)
                .ok()
                .filter(|s| !s.is_empty());
            if said.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        println!("S2: {logon}: it says {said:?}");
        let (_, list) = schtasks(&["/Query", "/TN", &task, "/V", "/FO", "LIST"]);
        for l in list.lines().filter(|l| {
            ["Status", "Last Run", "Last Result", "Logon Mode"]
                .iter()
                .any(|k| l.starts_with(k))
        }) {
            println!("S2: {logon}: {l}");
        }
        schtasks(&["/Delete", "/F", "/TN", &task]);
        said
    };
    let interactive = run("InteractiveToken");
    // The control: the same task that needs no signed-in session.
    let batch = run("S4U");
    assert!(
        batch.is_some(),
        "Task Scheduler runs nothing here, so S2 is not shown"
    );
    assert!(interactive.is_some());
}
