#![cfg(windows)]
use std::fs::OpenOptions;
use std::os::windows::io::AsRawHandle;
use std::time::Duration;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_spike::*;
use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;

/// Opens `path` from here; what the client got, and the client id the server saw.
async fn connect(server: &NamedPipeServer, path: String) -> (String, Option<u32>) {
    let open = move || OpenOptions::new().read(true).write(true).open(path);
    let got = tokio::task::spawn_blocking(open).await.unwrap();
    let seen = tokio::time::timeout(Duration::from_millis(500), server.connect()).await;
    let pid = matches!(seen, Ok(Ok(()))).then(|| {
        let mut pid = 0;
        // SAFETY: a live pipe handle and one out pointer.
        unsafe { GetNamedPipeClientProcessId(server.as_raw_handle() as _, &mut pid) };
        pid
    });
    (code(&got), pid)
}

#[tokio::test]
async fn s3_the_local_network_route() {
    let me = std::process::id();
    let host = std::env::var("COMPUTERNAME").unwrap();
    for route in [
        r"\\localhost",
        r"\\127.0.0.1",
        r"\\?\UNC\localhost",
        &format!(r"\\{host}"),
    ] {
        let shown = route.replace(&host, "<computer name>");
        for reject in [true, false] {
            let name = format!("spike-{}", unique());
            let server = ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(reject)
                .create(format!(r"\\.\pipe\{name}"))
                .unwrap();
            let far = connect(&server, format!(r"{route}\pipe\{name}")).await;
            println!(
                "S3: {shown} reject={reject}: client={} server saw pid={:?} (me {me})",
                far.0, far.1
            );
            if reject {
                assert!(far.0 != "ok" && far.1.is_none());
                let near = connect(&server, format!(r"\\.\pipe\{name}")).await;
                println!(
                    "S3: then the same pipe as \\\\.\\pipe: {} server saw pid={:?}",
                    near.0, near.1
                );
                assert_eq!(near, ("ok".into(), Some(me)));
            } else {
                // The control: without the switch this route does reach the pipe.
                assert_eq!(
                    far.0, "ok",
                    "the route is closed on this computer, so S3 is not shown"
                );
            }
        }
    }
}

#[tokio::test]
async fn s4_another_standard_user() {
    let me = my_sid();
    println!("S4: the owner: {}", who());
    let mut keep = vec![];
    let mut names = vec![];
    for (label, sddl) in [
        ("mine", Some(format!("D:P(A;;GA;;;{me})"))),
        ("planned", Some(format!("O:{me}D:P(A;;GA;;;{me})"))),
        ("everyone", Some("D:P(A;;GA;;;WD)".into())),
        ("default", None),
    ] {
        let name = format!(r"\\.\pipe\spike-{}-{label}", unique());
        for i in 0..8 {
            let mut o = ServerOptions::new();
            o.first_pipe_instance(i == 0);
            keep.push(
                match &sddl {
                    // SAFETY: a valid SECURITY_ATTRIBUTES for the length of the call.
                    Some(s) => unsafe {
                        o.create_with_security_attributes_raw(
                            &name,
                            &mut security(s) as *mut _ as _,
                        )
                    },
                    None => o.create(&name),
                }
                .unwrap(),
            );
        }
        names.push(name);
    }
    names.push(format!(r"\\.\pipe\spike-{}-missing", unique()));
    let helper = env!("CARGO_BIN_EXE_spike").to_string();
    let args = format!("pipes {}", names.join(" "));
    let said = tokio::task::spawn_blocking(move || as_standard_user(&helper, &args))
        .await
        .unwrap();
    for name in &names {
        let r = OpenOptions::new().read(true).write(true).open(name);
        println!(
            "S4: the owner opens {}: {}",
            name.rsplit('-').next().unwrap(),
            code(&r)
        );
        assert_eq!(r.is_ok(), !name.ends_with("missing"));
    }
    let line = |l: &str| {
        said.lines()
            .find(|x| x.starts_with(&format!("{l}:")))
            .unwrap()
            .to_string()
    };
    for l in ["mine", "planned"] {
        assert!(line(l).contains("read+write=error 5 read=error 5 write=error 5 attributes=error 5 read_control=error 5 add_instance=error 5"));
    }
    assert!(line("everyone").contains("read+write=ok"));
    assert!(line("missing").contains("read+write=error 2"));
}
