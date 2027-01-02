//! The daemon's local connection: a named pipe that only this user, on this computer, can open.
//! Its name is random, new at every start, and kept in the state folder's `sock` file, so nobody
//! else can make it first. Beside the name is a second random value, the proof: the daemon says it
//! first on every connection (`greet`), and a client sends nothing before it has heard it, nor to a
//! pipe that another user owns.

use super::{files, process};
use std::cell::{Cell, RefCell};
use std::fs::File;
use std::future::Future;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use tokio::runtime::{Handle, Runtime};
use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, HANDLE};
use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};

/// What every pipe name starts with; 32 lowercase hex digits follow.
const PREFIX: &str = r"\\.\pipe\lightbulb-";
/// How long a client waits for a free pipe, and then for its greeting.
const PATIENCE: Duration = Duration::from_secs(2);

pub struct Listener {
    name: String,
    /// The line `greet` says.
    hello: String,
    /// The file that holds `name` and the proof.
    sock: PathBuf,
    /// The instance the next client gets.
    next: NamedPipeServer,
}

impl Drop for Listener {
    /// The file goes before the pipe does: once the pipe is gone anyone may take its name, and a
    /// client that does not check the owner must not be sent there.
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock);
    }
}

/// One end of a connection.
pub struct Stream {
    pipe: Pipe,
    /// What `greet` is to say; empty at a client's end.
    hello: String,
    /// `None` when Windows will not say, or it had exited.
    peer: Option<Peer>,
}

enum Pipe {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

/// The process that opened the other end. Read once, when connected, and held open: the pipe goes
/// on naming a process that has exited, and another one could get its pid.
struct Peer {
    pid: u32,
    _process: OwnedHandle,
}

pub type ReadHalf = tokio::io::ReadHalf<Stream>;
pub type WriteHalf = tokio::io::WriteHalf<Stream>;

impl Stream {
    fn server(pipe: NamedPipeServer, hello: String) -> Stream {
        Stream {
            hello,
            peer: peer(pipe.as_raw_handle(), GetNamedPipeClientProcessId),
            pipe: Pipe::Server(pipe),
        }
    }

    fn client(pipe: NamedPipeClient) -> Stream {
        Stream {
            hello: String::new(),
            peer: peer(pipe.as_raw_handle(), GetNamedPipeServerProcessId),
            pipe: Pipe::Client(pipe),
        }
    }
}

// ponytail: an opener that exits in the moment between its open and our accept can still have its
// pid reused before we hold it. Windows names no time of opening to compare with; only a program
// of this same user could try, and that one can detach from its agent anyway.
fn peer(
    pipe: HANDLE,
    which: unsafe extern "system" fn(HANDLE, *mut u32) -> windows_sys::core::BOOL,
) -> Option<Peer> {
    let mut pid = 0;
    // SAFETY: a live pipe handle and one out pointer; both calls `which` can be take just these.
    if unsafe { which(pipe, &mut pid) } == 0 {
        return None;
    }
    let _process = process::open(pid).ok()?;
    Some(Peer { pid, _process })
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.pipe {
            Pipe::Server(p) => Pin::new(p).poll_read(cx, buf),
            Pipe::Client(p) => Pin::new(p).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.pipe {
            Pipe::Server(p) => Pin::new(p).poll_write(cx, buf),
            Pipe::Client(p) => Pin::new(p).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.pipe {
            Pipe::Server(p) => Pin::new(p).poll_flush(cx),
            Pipe::Client(p) => Pin::new(p).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

/// `Read`, `Write` and a read timeout, off the async runtime.
pub struct Blocking {
    stream: RefCell<Stream>,
    timeout: Cell<Option<Duration>>,
    /// After `stream`, which is registered with it and so must go first.
    rt: OwnRuntime,
}

/// A runtime that may be dropped inside another one, where a plain one panics.
struct OwnRuntime(Option<Runtime>);

impl std::ops::Deref for OwnRuntime {
    type Target = Runtime;
    fn deref(&self) -> &Runtime {
        self.0.as_ref().expect("only drop takes it")
    }
}

impl Drop for OwnRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_background();
        }
    }
}

fn runtime() -> io::Result<OwnRuntime> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    Ok(OwnRuntime(Some(rt)))
}

/// Runs `f` to its end here; on a thread of its own when this one already belongs to a runtime,
/// which may not run another.
fn run<T: Send>(rt: &Runtime, f: impl Future<Output = T> + Send) -> T {
    if Handle::try_current().is_err() {
        return rt.block_on(f);
    }
    std::thread::scope(|s| s.spawn(|| rt.block_on(f)).join())
        .unwrap_or_else(|e| std::panic::resume_unwind(e))
}

impl Blocking {
    fn new(rt: OwnRuntime, stream: Stream) -> Blocking {
        Blocking {
            stream: RefCell::new(stream),
            timeout: Cell::new(None),
            rt,
        }
    }

    pub fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        self.timeout.set(d);
        Ok(())
    }

    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.timeout.get())
    }
}

impl Read for &Blocking {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let (mut stream, timeout) = (self.stream.borrow_mut(), self.timeout.get());
        let stream = &mut *stream;
        run(&self.rt, async move {
            let read = stream.read(b);
            match timeout {
                None => read.await,
                Some(d) => tokio::time::timeout(d, read)
                    .await
                    .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into())),
            }
        })
    }
}

impl Write for &Blocking {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let mut stream = self.stream.borrow_mut();
        let stream = &mut *stream;
        run(&self.rt, async move { stream.write(b).await })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for Blocking {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        (&*self).read(b)
    }
}

impl Write for Blocking {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        (&*self).write(b)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 32 hex digits nobody can guess.
fn secret() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// A name nobody can guess.
fn new_name() -> String {
    format!("{PREFIX}{}", secret())
}

/// The first line on every connection. Clients compare it whole, so it never changes but for the
/// proof.
fn hello(proof: &str) -> String {
    format!("{{\"event\":\"hello\",\"proof\":\"{proof}\"}}\n")
}

/// An instance of the pipe `name`, for this user on this computer only. With `first` it is an
/// error when that name exists, whoever made it.
fn create(name: &str, first: bool) -> io::Result<NamedPipeServer> {
    let me = files::user_sid()?;
    // Owned by the user also in an administrator terminal, where the group would own it.
    let sd = files::Descriptor::parse(&format!("O:{me}D:P(A;;GA;;;{me})"))?;
    let mut attributes = sd.attributes();
    let mut o = ServerOptions::new();
    o.first_pipe_instance(first).reject_remote_clients(true);
    // SAFETY: a valid SECURITY_ATTRIBUTES whose descriptor lives across the call.
    unsafe { o.create_with_security_attributes_raw(name, (&raw mut attributes).cast()) }
}

/// Listens on a new pipe and writes its name and proof in the file `sock`, where nothing may be yet.
pub fn bind(sock: &Path) -> io::Result<Listener> {
    let (name, proof) = (new_name(), secret());
    let next = create(&name, true)?;
    let new = sock.with_extension("new");
    // Private before the proof is in it, whatever the folder is.
    std::fs::write(&new, "")?;
    files::make_private(&new)?;
    std::fs::write(&new, format!("{name}\n{proof}"))?;
    files::rename(&new, sock)?;
    Ok(Listener {
        name,
        hello: hello(&proof),
        sock: sock.into(),
        next,
    })
}

/// The next connection, not greeted yet (`greet`). Nothing is lost when this is dropped before it
/// answers: a client already there is the next call's.
pub async fn accept(l: &mut Listener) -> io::Result<Stream> {
    let connected = l.next.connect().await;
    // Before the one in use is let go: while one of ours lives the name is ours, and no client
    // finds it missing.
    let next = match create(&l.name, false) {
        Ok(next) => next,
        Err(e) => {
            // The caller asks again at once, and the client is still there: do not spin.
            tokio::time::sleep(Duration::from_millis(100)).await;
            return Err(e);
        }
    };
    let pipe = std::mem::replace(&mut l.next, next);
    connected?;
    Ok(Stream::server(pipe, l.hello.clone()))
}

/// Says the proof on an accepted connection, before anything else is. Not in `accept`: a client
/// that does not read must not keep others waiting.
pub async fn greet(s: &mut Stream) -> io::Result<()> {
    let hello = std::mem::take(&mut s.hello);
    s.write_all(hello.as_bytes()).await
}

/// The pipe that the file `sock` names (one of ours, nothing else that a path could open), and the
/// line it must greet with.
fn read_sock(sock: &Path) -> io::Result<(String, String)> {
    let mut text = String::new();
    File::open(sock)?.take(128).read_to_string(&mut text)?;
    let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    let secret = |s: &str| s.len() == 32 && s.bytes().all(hex);
    match text.split_once('\n') {
        Some((name, proof)) if name.strip_prefix(PREFIX).is_some_and(secret) && secret(proof) => {
            Ok((name.into(), hello(proof)))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} does not name a Lightbulb pipe", sock.display()),
        )),
    }
}

/// Connects to the pipe that the file `sock` names, once it has proved itself. No such file, no
/// such pipe (the daemon that made it is gone) or no proof: `NotFound`.
pub async fn connect(sock: &Path) -> io::Result<Stream> {
    let (name, hello) = read_sock(sock)?;
    let mut s = open(&name).await?;
    // Just its bytes, so that what follows them is the caller's.
    let mut said = vec![0; hello.len()];
    match tokio::time::timeout(PATIENCE, s.read_exact(&mut said)).await {
        Ok(Ok(_)) if said == hello.as_bytes() => Ok(s),
        _ => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the pipe did not prove it is the background service's",
        )),
    }
}

async fn open(name: &str) -> io::Result<Stream> {
    let until = Instant::now() + PATIENCE;
    let pipe = loop {
        // tokio's default lets the server ask who we are, never act as us.
        match ClientOptions::new().open(name) {
            // Between one accept and the next.
            Err(e)
                if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && Instant::now() < until =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            r => break r?,
        }
    };
    // Nothing is written before this.
    if files::pipe_owner(pipe.as_raw_handle())? != files::user_sid()? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the pipe belongs to another user",
        ));
    }
    Ok(Stream::client(pipe))
}

pub fn split(s: Stream) -> (ReadHalf, WriteHalf) {
    tokio::io::split(s)
}

/// The pid of the process that opened the other end of `s`. While `s` (or a half of it) lives no
/// other process gets that pid: once it has exited, `os::process` of it is an error.
pub fn peer_pid(s: &Stream) -> io::Result<u32> {
    let peer = s.peer.as_ref().ok_or(io::ErrorKind::NotFound)?;
    Ok(peer.pid)
}

/// `connect`, off the async runtime.
pub fn connect_blocking(sock: &Path) -> io::Result<Blocking> {
    let rt = runtime()?;
    let stream = run(&rt, connect(sock))?;
    Ok(Blocking::new(rt, stream))
}

/// Two connected ends (tests).
pub fn pair() -> io::Result<(Blocking, Blocking)> {
    let name = new_name();
    let (here, there) = (runtime()?, runtime()?);
    let server = run(&there, async { create(&name, true) })?;
    let client = run(&here, open(&name))?;
    run(&there, server.connect())?;
    Ok((
        Blocking::new(here, client),
        Blocking::new(there, Stream::server(server, String::new())),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use windows_sys::Win32::Foundation::{
        SetHandleInformation, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, HANDLE_FLAG_INHERIT,
    };

    const HELPER: &str = "os::windows::ipc::tests::another_process";
    const DENIED: Option<i32> = Some(ERROR_ACCESS_DENIED as i32);

    /// What the tests run as another process, told what to do by `LB_TEST_PIPE` (`<act> <sock>`),
    /// or, as another user (no environment goes along), by a pipe name among its arguments.
    #[test]
    #[ignore = "a helper process"]
    fn another_process() {
        if let Some(name) = std::env::args().find(|a| a.starts_with(PREFIX)) {
            return as_another_user(&name);
        }
        let Ok(told) = std::env::var("LB_TEST_PIPE") else {
            return;
        };
        let (act, sock) = told.split_once(' ').unwrap();
        match act {
            // Says who serves, then waits for its stdin to close.
            "connect" => {
                let rt = runtime().unwrap();
                let s = rt.block_on(connect(Path::new(sock))).unwrap();
                println!("\n{}", peer_pid(&s).unwrap());
                let _ = std::io::stdin().read_line(&mut String::new());
            }
            // Hands its end of the pipe to a child, and exits once its stdin closes.
            "leave" => {
                let pipe = File::options()
                    .read(true)
                    .write(true)
                    .open(read_sock(Path::new(sock)).unwrap().0)
                    .unwrap();
                // SAFETY: a live file handle.
                let ok = unsafe {
                    SetHandleInformation(
                        pipe.as_raw_handle(),
                        HANDLE_FLAG_INHERIT,
                        HANDLE_FLAG_INHERIT,
                    )
                };
                assert_ne!(ok, 0);
                let heir = Command::new("ping")
                    .args(["-n", "60", "127.0.0.1"])
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap();
                println!("\n{}", heir.id());
                drop(heir); // it outlives this process
                let _ = std::io::stdin().read_line(&mut String::new());
            }
            _ => panic!("{told}"),
        }
    }

    fn as_another_user(name: &str) {
        let code = |r: io::Result<File>| r.map_or_else(|e| e.raw_os_error().unwrap_or(-1), |_| 0);
        let open = |r, w, name: &str| code(File::options().read(r).write(w).open(name));
        println!("\nboth {}", open(true, true, name));
        println!("read {}", open(true, false, name));
        println!("write {}", open(false, true, name));
        println!("missing {}", open(true, true, &new_name()));
        let added = runtime()
            .unwrap()
            .block_on(async { create(name, false).map(drop) });
        println!(
            "added {}",
            added.map_or_else(|e| e.raw_os_error().unwrap(), |_| 0)
        );
    }

    /// `another_process` doing `act`, and the first number it says.
    fn other(act: &str, sock: &Path) -> (Child, u32) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", HELPER, "--ignored", "--nocapture"])
            .env("LB_TEST_PIPE", format!("{act} {}", sock.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let said = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .find_map(|l| l.ok()?.trim().parse().ok())
            .unwrap();
        (child, said)
    }

    fn listener() -> (tempfile::TempDir, PathBuf, Listener) {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("sock");
        let l = bind(&sock).unwrap();
        (d, sock, l)
    }

    /// The next connection, greeted.
    async fn served(l: &mut Listener) -> Stream {
        let mut s = accept(l).await.unwrap();
        greet(&mut s).await.unwrap();
        s
    }

    /// A client of `l`, and `l`'s end of it.
    async fn both(sock: &Path, l: &mut Listener) -> (Stream, Stream) {
        let (c, s) = tokio::join!(connect(sock), served(l));
        (c.unwrap(), s)
    }

    async fn line(s: &mut Stream) -> String {
        let mut b = [0; 64];
        let n = s.read(&mut b).await.unwrap();
        String::from_utf8_lossy(&b[..n]).into_owned()
    }

    #[tokio::test]
    async fn a_line_goes_both_ways_and_two_clients_at_once() {
        let (_d, sock, mut l) = listener();
        assert!(files::is_private(&sock).unwrap());
        let (mut one, mut one_there) = both(&sock, &mut l).await;
        let (mut two, mut two_there) = both(&sock, &mut l).await;
        for (a, b, text) in [
            (&mut one, &mut one_there, "one\n"),
            (&mut two, &mut two_there, "two\n"),
        ] {
            a.write_all(text.as_bytes()).await.unwrap();
            assert_eq!(line(b).await, text);
            b.write_all(b"back\n").await.unwrap();
            assert_eq!(line(a).await, "back\n");
        }
        // What was written before an end closed still arrives; then comes the end.
        one_there.write_all(b"last\n").await.unwrap();
        drop(one_there);
        assert_eq!(line(&mut one).await, "last\n");
        assert_eq!(line(&mut one).await, "");
    }

    /// More clients at once than there are free instances: each waits its turn. Twelve, not forty: a
    /// client waits two seconds (`PATIENCE`), and a busy CI machine does not serve forty in that.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_clients_at_once_are_all_served() {
        let (_d, sock, mut l) = listener();
        let serving = tokio::spawn(async move {
            let mut kept = vec![];
            for _ in 0..12 {
                let mut s = served(&mut l).await;
                s.write_all(b"hi\n").await.unwrap();
                kept.push(s);
            }
            kept
        });
        let mut clients = tokio::task::JoinSet::new();
        for _ in 0..12 {
            let sock = sock.clone();
            clients.spawn(async move { line(&mut connect(&sock).await.unwrap()).await });
        }
        while let Some(said) = clients.join_next().await {
            assert_eq!(said.unwrap(), "hi\n");
        }
        serving.await.unwrap();
    }

    #[tokio::test]
    async fn the_pipe_names_the_client_and_the_server() {
        let (_d, sock, mut l) = listener();
        let there = sock.clone();
        let child = tokio::task::spawn_blocking(move || other("connect", &there));
        let s = served(&mut l).await;
        let (mut child, server) = child.await.unwrap();
        assert_eq!(peer_pid(&s).unwrap(), child.id());
        assert_eq!(server, std::process::id());
        assert!(crate::os::process(child.id()).is_ok());
        drop(child.stdin.take());
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn an_exited_client_is_never_someone_else() {
        let (_d, sock, mut l) = listener();
        let (mut child, heir) = other("leave", &sock);
        let mut s = accept(&mut l).await.unwrap();
        let opener = peer_pid(&s).unwrap();
        assert_eq!(opener, child.id());
        drop(child.stdin.take());
        child.wait().unwrap();
        drop(child); // only the connection holds it now
        assert!(crate::os::process(opener).is_err());
        assert!(!crate::daemon::net_ops::person_only(opener));
        // The connection lives on in the child, which is not who opened it.
        let quiet = tokio::time::timeout(Duration::from_millis(200), s.read(&mut [0; 8])).await;
        assert!(quiet.is_err(), "the pipe closed: {quiet:?}");
        let kill = Command::new("taskkill")
            .args(["/F", "/PID", &heir.to_string()])
            .output();
        assert!(kill.unwrap().status.success());
    }

    #[tokio::test]
    async fn a_pipe_someone_made_first_is_not_taken() {
        let name = new_name();
        let _theirs = ServerOptions::new().create(&name).unwrap();
        let e = create(&name, true).map(drop).unwrap_err();
        assert_eq!(e.raw_os_error(), DENIED);
        // And no two starts share a name.
        let (_d, sock, l) = listener();
        let (_d2, sock2, l2) = listener();
        assert_ne!(l.name, l2.name);
        assert_ne!(l.hello, l2.hello);
        assert_eq!(read_sock(&sock).unwrap(), (l.name.clone(), l.hello.clone()));
        assert_eq!(
            read_sock(&sock2).unwrap(),
            (l2.name.clone(), l2.hello.clone())
        );
        assert_eq!(
            create(&l.name, true).map(drop).unwrap_err().raw_os_error(),
            DENIED
        );
    }

    /// Needs an administrator, as the runner is: nobody else may give a pipe to that group.
    #[tokio::test]
    async fn a_client_refuses_a_server_of_another_owner() {
        let d = tempfile::tempdir().unwrap();
        let (sock, name) = (d.path().join("sock"), new_name());
        let sd = files::Descriptor::parse("O:BAD:P(A;;GA;;;WD)").unwrap();
        let mut attributes = sd.attributes();
        let o = ServerOptions::new();
        // SAFETY: a valid SECURITY_ATTRIBUTES whose descriptor lives across the call.
        let mut theirs =
            unsafe { o.create_with_security_attributes_raw(&name, (&raw mut attributes).cast()) }
                .unwrap();
        std::fs::write(&sock, format!("{name}\n{}", secret())).unwrap();
        let e = connect(&sock).await.map(drop).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        let mut got = vec![];
        let _ = theirs.connect().await;
        let _ = theirs.read_to_end(&mut got).await;
        assert!(got.is_empty(), "{got:?}");
    }

    /// Needs an administrator, as the runner is: it makes a user and removes it again.
    #[tokio::test]
    async fn another_account_cannot_open_it() {
        let (_d, sock, _l) = listener();
        let quoted = |s: &str| format!("'{}'", s.replace('\'', "''"));
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/standard-user.ps1");
        let args = format!(
            "{} --exact {HELPER} --ignored --nocapture",
            read_sock(&sock).unwrap().0
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command"])
            .arg(format!(
                "& {} -Program {} -Arguments {}; exit $LASTEXITCODE",
                quoted(&script.to_string_lossy()),
                quoted(&std::env::current_exe().unwrap().to_string_lossy()),
                quoted(&args)
            ))
            // PowerShell 7's modules, when that is what started the tests.
            .env_remove("PSModulePath")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        for (what, want) in [
            ("both", ERROR_ACCESS_DENIED),
            ("read", ERROR_ACCESS_DENIED),
            ("write", ERROR_ACCESS_DENIED),
            ("added", ERROR_ACCESS_DENIED),
            // So that a refusal is a refusal, not a pipe it could not find.
            ("missing", ERROR_FILE_NOT_FOUND),
        ] {
            let want = format!("{what} {want}");
            assert!(said.lines().any(|l| l.trim() == want), "{want}: {said}");
        }
    }

    #[tokio::test]
    async fn the_local_network_route_is_refused() {
        let (_d, sock, mut l) = listener();
        let name = l.name.clone();
        let end = name.strip_prefix(r"\\.\").unwrap();
        for host in ["localhost", "127.0.0.1"] {
            let e = ClientOptions::new()
                .open(format!(r"\\{host}\{end}"))
                .map(drop)
                .unwrap_err();
            assert_eq!(e.raw_os_error(), DENIED, "{host}");
        }
        // The same pipe, by its own name.
        let (_c, s) = both(&sock, &mut l).await;
        assert_eq!(peer_pid(&s).unwrap(), std::process::id());
    }

    #[test]
    fn a_blocking_read_gives_up() {
        let (mut a, mut b) = pair().unwrap();
        a.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let t = Instant::now();
        let e = a.read(&mut [0; 8]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        // What comes after is still read.
        b.write_all(b"late\n").unwrap();
        let mut got = String::new();
        BufReader::new(&a).read_line(&mut got).unwrap();
        assert_eq!(got, "late\n");
    }

    /// Unlike a runtime in a runtime, which panics.
    #[tokio::test]
    async fn a_blocking_connection_works_inside_a_runtime() {
        let (mut a, mut b) = pair().unwrap();
        a.write_all(b"hi\n").unwrap();
        let mut got = [0; 3];
        b.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"hi\n");
    }

    /// What follows the proof at once is all there for the caller.
    #[tokio::test]
    async fn nothing_after_the_greeting_is_lost() {
        let (_d, sock, mut l) = listener();
        l.hello.push_str("next\n");
        let (mut c, _s) = both(&sock, &mut l).await;
        assert_eq!(line(&mut c).await, "next\n");
    }

    /// A pipe of our name, made by this very user, that does not know the proof.
    #[tokio::test]
    async fn a_pipe_without_the_proof_is_sent_nothing() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("sock");
        let proof = secret();
        let half = &hello(&proof)[..40];
        let short = &hello(&proof)[..hello(&proof).len() - 1];
        for said in [
            &*hello(&secret()),
            "",
            half,
            short,
            "{\"id\":1,\"ok\":true}\n",
        ] {
            let name = new_name();
            let mut theirs = create(&name, true).unwrap();
            std::fs::write(&sock, format!("{name}\n{proof}")).unwrap();
            let t = Instant::now();
            let impostor = async {
                theirs.connect().await.unwrap();
                theirs.write_all(said.as_bytes()).await.unwrap();
                let mut got = vec![];
                let _ = theirs.read_to_end(&mut got).await;
                got
            };
            let (client, got) = tokio::join!(connect(&sock), impostor);
            let e = client.map(drop).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::NotFound, "{said:?}");
            assert!(got.is_empty(), "{said:?} was answered {got:?}");
            assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
        }
    }

    /// The pause before the error, and that dropping `accept` in it loses no client.
    #[tokio::test]
    async fn an_accept_that_fails_waits_and_keeps_its_client() {
        let (_d, sock, mut l) = listener();
        let name = std::mem::replace(&mut l.name, "no pipe's name".into());
        let mut c = std::pin::pin!(connect(&sock));
        let t = Instant::now();
        tokio::select! {
            _ = &mut c => panic!("nobody greeted it"),
            r = accept(&mut l) => assert!(r.is_err()),
        }
        assert!(t.elapsed() >= Duration::from_millis(100));
        let cut = tokio::time::timeout(Duration::from_millis(20), accept(&mut l)).await;
        assert!(cut.is_err());
        l.name = name;
        let (c, _s) = tokio::join!(c, served(&mut l));
        c.unwrap();
    }

    #[tokio::test]
    async fn a_stale_sock_file_is_not_found() {
        let (_d, sock, l) = listener();
        let text = std::fs::read_to_string(&sock).unwrap();
        drop(l);
        assert!(!sock.exists(), "a stop leaves no name behind");
        std::fs::write(&sock, text).unwrap();
        let t = Instant::now();
        let e = connect_blocking(&sock).map(drop).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        std::fs::remove_file(&sock).unwrap();
        let e = connect_blocking(&sock).map(drop).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_sock_file_with_another_path_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("sock");
        let id = "0123456789abcdef0123456789abcdef";
        for bad in [
            "",
            &format!("C:\\x\n{id}"),
            &format!("\\\\host\\pipe\\y\n{id}"),
            &format!("\\\\.\\pipe\\other\n{id}"),
            &format!("\\\\host\\pipe\\lightbulb-{id}\n{id}"),
            &format!("{PREFIX}{}\n{id}", &id[1..]),
            &format!("{PREFIX}{id}0\n{id}"),
            &format!("{PREFIX}{}\n{id}", id.to_uppercase()),
            &format!("{PREFIX}..\\{}\n{id}", &id[3..]),
            // The proof.
            &format!("{PREFIX}{id}"),
            &format!("{PREFIX}{id}\n"),
            &format!("{PREFIX}{id}\n{}", &id[1..]),
            &format!("{PREFIX}{id}\n{id}\n"),
            &format!("{PREFIX}{id}\n{}", id.to_uppercase()),
        ] {
            std::fs::write(&sock, bad).unwrap();
            let e = connect_blocking(&sock).map(drop).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{bad:?}");
        }
    }
}
