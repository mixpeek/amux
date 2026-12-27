//! A sealed worker's network: three doors, and nothing else on this machine.
//!
//! Workers in a customer boundary (customer_isolation.rs) shared the machine's network. Whatever listened on loopback
//! answered them, and an app there that believes what amux tells it about its viewer believed a worker that said the same
//! (security, 2026-12-26: a sealed worker read the customer's app as its owner). The outbound firewall does not help: that
//! traffic never leaves the machine.
//!
//! Now each sealed worker has a network namespace of its own, with an empty loopback. A small forwarder, this same binary
//! started inside it, listens there on the ports the worker already knows and passes each connection to a unix socket. The
//! sockets are in one folder per worker, under the user's runtime folder (`/run/user/<uid>/amux-net/`), which no sandbox
//! shows. A worker sees its own at [`INSIDE`] and cannot name another's. This server holds their other end:
//!
//! | socket | leads to |
//! |---|---|
//! | `api` | amux |
//! | `model` | the model relay (model_relay.rs) |
//! | `proxy` | the outbound proxy (cloud/desktop/egress.sh), where there is one |
//!
//! A worker whose forwarder does not come up is not started. What a worker itself listens on can be reached by that worker
//! alone, so an app it starts in its sandbox cannot be opened from amux.
//!
//! On wherever workers are sealed with bwrap. `AMUX_SEALED_NETWORK=off` goes back to the machine's network.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const MODE_ENV: &str = "AMUX_SEALED_NETWORK";
const ENTER: &str = "sealed-net";
const FORWARD: &str = "sealed-net-forward";
const NESTED: &str = "--nested";
const PROXY_PORT: u16 = 3128;
/// The proxy's other door (egress.sh): the same list without the model provider. A sealed worker has the relay for that, and
/// could be talked into sending what it knows to the provider under somebody else's key (security, 2026-12-27).
const PROXY_NO_MODEL: u16 = 3129;
/// Where a worker finds its own sockets, whoever it is.
pub(crate) const INSIDE: &str = "/run/amux-net";

pub fn wanted() -> bool {
    !matches!(crate::environment::process(MODE_ENV).map(|v| v.trim().trim_matches('"').to_ascii_lowercase()).as_deref(), Some("off" | "0" | "false"))
}

/// Where each door leads: the socket's name, and the loopback port on both sides of it.
fn doors() -> [(&'static str, u16); 3] {
    [("api", crate::config::canonical_port()), ("model", super::model_relay::port()), ("proxy", PROXY_PORT)]
}

/// The same doors from this server's side.
fn leads_to(relay: bool) -> [(&'static str, u16); 3] {
    doors().map(|(n, p)| (n, if n == "proxy" && relay { PROXY_NO_MODEL } else { p }))
}

fn root(home: &Path) -> PathBuf {
    root_in(home, crate::environment::process("XDG_RUNTIME_DIR").as_deref())
}

/// Never a folder a sandbox shows: `/run` is empty there, and so is amux's home but for what is mounted by name.
fn root_in(home: &Path, runtime: Option<&str>) -> PathBuf {
    match runtime.map(str::trim).filter(|r| r.starts_with("/run/")) {
        Some(r) => Path::new(r).join("amux-net"),
        None => home.join("isolation").join("net"),
    }
}

/// This worker's folder of sockets.
pub(crate) fn folder(home: &Path, lane: &str) -> PathBuf {
    root(home).join(super::customer_isolation::safe_name(lane))
}

/// What runs inside the sandbox instead of `sh -c inner`: the forwarder first, then the same shell.
/// `nested`: this worker's CLI makes a sandbox of its own (sealed_calls.rs).
pub(crate) fn enter(exe: &Path, nested: bool) -> Vec<String> {
    let ports = doors().iter().map(|(n, p)| format!("{n}={p}")).collect::<Vec<_>>().join(",");
    vec![exe.to_string_lossy().into_owned(), ENTER.into(), INSIDE.into(), ports, if nested { NESTED } else { "--" }.into()]
}

// ── This server's end ──

static SERVED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Serve one worker's sockets, once. Called before its sandbox is made, so they are there when it opens.
pub(crate) fn serve(home: &Path, lane: &str) -> Result<(), String> {
    let dir = folder(home, lane);
    serve_folder(&dir, &leads_to(super::model_relay::on())).map_err(|e| format!("its network could not be made: {e}"))
}

/// At start: the sockets of workers that kept running while this server was replaced.
pub fn resume(home: &Path) {
    let mut n = 0usize;
    for d in std::fs::read_dir(root(home)).into_iter().flatten().flatten().filter(|d| d.path().is_dir()) {
        n += 1;
        if let Err(error) = serve_folder(&d.path(), &leads_to(super::model_relay::on())) {
            tracing::warn!(%error, folder = %d.path().display(), measured = true, n_considered = 1, verdict = "sealed_net_not_resumed",
                "a sealed worker that is still running has lost its way to amux");
        }
    }
    if n > 0 {
        tracing::info!(measured = true, n_considered = n, verdict = "sealed_net_resumed", "the networks of sealed workers are served again");
    }
}

fn serve_folder(dir: &Path, doors: &[(&'static str, u16)]) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut served = SERVED.lock().unwrap_or_else(|e| e.into_inner());
    if served.iter().any(|d| d == dir) && doors.iter().all(|(n, _)| dir.join(n).exists()) {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    for d in dir.parent().into_iter().chain([dir]) {
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
    }
    let lane = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for (name, port) in doors {
        let at = dir.join(name);
        match std::fs::remove_file(&at) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let l = tokio::net::UnixListener::bind(&at)?;
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o600))?;
        let (lane, name, port) = (lane.clone(), *name, *port);
        tokio::spawn(async move {
            loop {
                match l.accept().await {
                    Ok((mut from, _)) => {
                        let lane = lane.clone();
                        tokio::spawn(async move {
                            match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                                // A side that hangs up ends the connection; there is nobody to tell.
                                Ok(mut to) => drop(tokio::io::copy_bidirectional(&mut from, &mut to).await),
                                Err(error) => tracing::warn!(session = %lane, door = name, port, %error, measured = true, n_considered = 1,
                                    verdict = "sealed_net_door_dead", "a sealed worker used a door that leads nowhere on this server"),
                            }
                        });
                    }
                    Err(error) => {
                        tracing::warn!(session = %lane, door = name, %error, measured = true, n_considered = 1, verdict = "sealed_net_accept_failed",
                            "a sealed worker's connection was not taken; trying again");
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                }
            }
        });
    }
    if !served.iter().any(|d| d == dir) {
        served.push(dir.to_path_buf());
    }
    Ok(())
}

// ── The worker's end, inside its sandbox ──

/// The two programs of the sandbox's side, when this binary was started as one of them.
pub fn main_if_called() -> Option<i32> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match argv.first().map(String::as_str) {
        Some(ENTER) => Some(start_inside(&argv[1..])),
        Some(FORWARD) => Some(forward(&argv[1..])),
        _ => None,
    }
}

/// `sealed-net FOLDER PORTS -- COMMAND...`: the forwarder, and once it listens, the command in this process's place.
fn start_inside(argv: &[String]) -> i32 {
    use std::os::unix::process::CommandExt;
    let [folder, ports, dash, command @ ..] = argv else {
        eprintln!("verdict=sealed_net_not_entered usage: {ENTER} FOLDER PORTS -- COMMAND");
        return 64;
    };
    if (dash != "--" && dash != NESTED) || command.is_empty() {
        eprintln!("verdict=sealed_net_not_entered no command");
        return 64;
    }
    let up = std::env::current_exe().and_then(|exe| {
        let mut c = std::process::Command::new(exe).args([FORWARD, folder, ports]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).spawn()?;
        let mut said = [0u8; 1];
        let n = c.stdout.take().map_or(Ok(0), |mut o| o.read(&mut said))?;
        Ok(n == 1)
    });
    if !matches!(up, Ok(true)) {
        eprintln!("verdict=sealed_net_not_entered this worker's network did not come up, so it was not started");
        return 70;
    }
    #[cfg(target_os = "linux")]
    if let Err(e) = super::sealed_calls::hold(dash == NESTED) {
        eprintln!("verdict=sealed_net_not_entered the filter on system calls could not be put on ({e}), so it was not started");
        return 70;
    }
    let e = std::process::Command::new(&command[0]).args(&command[1..]).exec();
    eprintln!("verdict=sealed_net_not_entered the command could not be started: {e}");
    126
}

/// `sealed-net-forward FOLDER name=port,...`: each port on this namespace's loopback, to the socket of that name. One byte
/// on stdout says that all of them listen.
fn forward(argv: &[String]) -> i32 {
    let (Some(folder), Some(ports)) = (argv.first().map(PathBuf::from), argv.get(1)) else { return 64 };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return 70 };
    rt.block_on(async move {
        let mut all = Vec::new();
        for d in ports.split(',') {
            let Some((name, port)) = d.split_once('=').and_then(|(n, p)| Some((n.to_string(), p.parse::<u16>().ok()?))) else { return 64 };
            // Alone in its namespace, so a port that is taken means it is not in one: then nothing starts.
            let l = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("verdict=sealed_net_not_entered 127.0.0.1:{port} is taken ({e})");
                    return 71;
                }
            };
            all.push((l, folder.join(name)));
        }
        let mut tasks = Vec::new();
        for (l, to) in all {
            tasks.push(tokio::spawn(async move {
                loop {
                    let Ok((mut from, _)) = l.accept().await else {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        continue;
                    };
                    let to = to.clone();
                    tokio::spawn(async move {
                        if let Ok(mut s) = tokio::net::UnixStream::connect(&to).await {
                            drop(tokio::io::copy_bidirectional(&mut from, &mut s).await);
                        }
                    });
                }
            }));
        }
        let mut out = std::io::stdout();
        if out.write_all(b"1").and_then(|_| out.flush()).is_err() {
            return 72;
        }
        for t in tasks {
            drop(t.await);
        }
        0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn says(word: &'static str) -> u16 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let (mut c, _) = l.accept().await.unwrap();
                let mut b = [0u8; 4];
                c.read_exact(&mut b).await.unwrap();
                c.write_all(format!("{word}:{}", String::from_utf8_lossy(&b)).as_bytes()).await.unwrap();
            }
        });
        port
    }

    async fn ask(at: &Path) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut c = tokio::net::UnixStream::connect(at).await.unwrap();
        c.write_all(b"ping").await.unwrap();
        let mut s = String::new();
        c.read_to_string(&mut s).await.unwrap();
        s
    }

    #[tokio::test]
    async fn each_socket_leads_to_its_own_port_and_a_second_start_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir_in("/tmp").unwrap();
        let dir = t.path().join("one");
        let doors = [("api", says("amux").await), ("model", says("model").await)];
        serve_folder(&dir, &doors).unwrap();
        assert_eq!((ask(&dir.join("api")).await, ask(&dir.join("model")).await), ("amux:ping".into(), "model:ping".into()));
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(t.path()).unwrap().permissions().mode() & 0o777, 0o700, "the folder they are all in");
        let inode = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
        let before = inode(&dir.join("api"));
        serve_folder(&dir, &doors).unwrap();
        assert_eq!(inode(&dir.join("api")), before, "a second worker start took the sockets of the running one away");
        // Another worker's folder is another set of sockets.
        serve_folder(&t.path().join("two"), &doors).unwrap();
        assert_ne!(inode(&t.path().join("two/api")), before);
    }

    #[test]
    fn a_worker_is_told_the_ports_it_already_knows() {
        assert_eq!(enter(Path::new("/x/amux-server-rs"), true)[4], NESTED);
        let e = enter(Path::new("/x/amux-server-rs"), false);
        assert_eq!((e[0].as_str(), e[1].as_str(), e[2].as_str(), e[4].as_str()), ("/x/amux-server-rs", ENTER, "/run/amux-net", "--"));
        assert!(e[3].starts_with("api=") && e[3].contains(",model=") && e[3].ends_with(",proxy=3128"), "{e:?}");
        assert_eq!(root_in(Path::new("/h"), Some("/run/user/1001")), Path::new("/run/user/1001/amux-net"));
        for elsewhere in [None, Some(""), Some("/tmp/x"), Some("run/user/1")] {
            assert_eq!(root_in(Path::new("/h"), elsewhere), Path::new("/h/isolation/net"), "a folder a sandbox may show");
        }
    }

    #[test]
    fn with_the_relay_on_the_proxy_door_leads_where_the_model_provider_is_refused() {
        let p = |relay| leads_to(relay).into_iter().find(|(n, _)| *n == "proxy").unwrap().1;
        assert_eq!((p(true), p(false)), (3129, 3128));
        assert_eq!(leads_to(true)[..2], doors()[..2]);
        // The proxy listens where egress.sh says. The two are one number.
        let sh = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../cloud/desktop/egress.sh")).unwrap();
        for (name, port) in [("PORT", PROXY_PORT), ("NO_MODEL", PROXY_NO_MODEL)] {
            let there = sh.lines().find_map(|l| l.strip_prefix(&format!("{name}="))).and_then(|v| v.split_whitespace().next());
            assert_eq!(there, Some(port.to_string().as_str()), "{name} in cloud/desktop/egress.sh");
        }
    }

    #[test]
    fn no_two_workers_share_a_folder() {
        let f = |l: &str| folder(Path::new("/h"), l);
        assert!(f("a.b") != f("a_b") && f("a.b") != f("a/b") && f("../x") != f(".._x"));
        assert_eq!(f("../x").components().filter(|c| matches!(c, std::path::Component::ParentDir)).count(), 0);
    }

    #[test]
    fn it_does_not_start_a_command_without_its_network() {
        assert_eq!(start_inside(&["/nowhere".into(), "api=1".into()]), 64);
        assert_eq!(start_inside(&["/nowhere".into(), "api=1".into(), "--".into()]), 64);
        assert_eq!(forward(&["/nowhere".into(), "api=x".into()]), 64);
    }
}
