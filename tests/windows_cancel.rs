//! Cancellation on Windows, through the real CLI: fail-fast sends CTRL_BREAK to a
//! producer's process group and terminates its job after the grace period, so
//! that no descendant survives. This test binary is its own producer, so no
//! shell is involved.

#![cfg(windows)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, process, thread};

use serde_json::json;
use windows_sys::Win32::Foundation::TRUE;
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};
use windows_sys::core::BOOL;

/// Set on Gihon, so that its producers act as the helper and connect to this
/// port. Producers never inherit `GIHON_` variables, hence the other prefix.
const PORT: &str = "WINDOWS_CANCEL_PORT";
/// Long enough to tell an exit on CTRL_BREAK from termination after the grace.
const GRACE: Duration = Duration::from_secs(3);
/// Bounds waits for events that correct cancellation always delivers.
const DEADLINE: Duration = Duration::from_secs(60);

/// Not a test by itself: the producers of the test below. Each holds a
/// connection to the test, which closes only when its process ends.
#[test]
fn helper() {
    match env::args().next_back().as_deref() {
        Some("leave-child") => {
            let mut child = Command::new(env::current_exe().unwrap())
                .args(helper_args("lock-file"))
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let ready = BufReader::new(child.stdout.take().unwrap())
                .lines()
                .any(|line| line.unwrap() == "locked");
            assert!(ready);
            fs::write(env::var_os("GIHON_OUTPUT").unwrap(), "done").unwrap();
            // Deliberately leave the child to the library's job.
            return;
        }
        Some("lock-file") => {
            let _lock = File::options()
                .write(true)
                .create_new(true)
                .share_mode(0)
                .open("held")
                .unwrap();
            println!("\nlocked");
            io::stdout().flush().unwrap();
            thread::park_timeout(DEADLINE);
            return;
        }
        _ => {}
    }
    let Ok(port) = env::var(PORT) else { return };
    let mut test = TcpStream::connect((Ipv4Addr::LOCALHOST, port.parse().unwrap())).unwrap();
    match env::args().next_back().unwrap().as_str() {
        "boom" => {
            writeln!(test, "boom").unwrap();
            test.read_exact(&mut [0]).unwrap();
            process::exit(1);
        }
        "hold" => {
            let mut stubborn = Command::new(env::current_exe().unwrap())
                .args(helper_args("stubborn"))
                .spawn()
                .unwrap();
            writeln!(test, "hold").unwrap();
            stubborn.wait().unwrap();
        }
        "stubborn" => {
            // SAFETY: the handler is a static function that may run on any thread.
            assert_ne!(unsafe { SetConsoleCtrlHandler(Some(ignore), TRUE) }, 0);
            writeln!(test, "stubborn").unwrap();
            loop {
                thread::park();
            }
        }
        role => panic!("unknown helper role {role}"),
    }
}

/// Claims every console event, so that CTRL_BREAK does not end this process.
unsafe extern "system" fn ignore(_: u32) -> BOOL {
    TRUE
}

fn helper_args(role: &str) -> [&str; 4] {
    ["--exact", "helper", "--nocapture", role]
}

/// Two products that run together: `boom` fails on request and `hold` never ends.
fn config() -> String {
    let exe = env::current_exe().unwrap();
    let mut config = String::from("project = \"cancel\"\n");
    for role in ["boom", "hold"] {
        let mut command = vec![exe.to_str().unwrap()];
        command.extend(helper_args(role));
        // A JSON array of strings is also a TOML array, whatever the path holds.
        let command = json!(command);
        config.push_str(&format!(
            "[products.{role}]\ngenerated = [\"source\"]\ntoolchain = \"helper\"\n\
             target = \"native\"\ncommand = {command}\n"
        ));
    }
    config
}

/// The CLI. Dropping it ends it, and with it every producer still in its jobs.
struct Gihon(Child);

impl Drop for Gihon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The connection closes, cleanly or not, when the producer's process ends.
fn assert_ended(producer: &mut BufReader<TcpStream>) {
    match producer.read(&mut [0]) {
        Ok(0) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
            ) => {}
        other => panic!("the producer did not end: {other:?}"),
    }
}

#[test]
fn default_library_build_releases_descendant_file_handles_before_returning() {
    let dir = tempfile::tempdir().unwrap();
    let exe = env::current_exe().unwrap();
    let mut command = vec![exe.to_str().unwrap()];
    command.extend(helper_args("leave-child"));
    let path = dir.path().join("Gihon.toml");
    fs::write(dir.path().join("source"), "input").unwrap();
    fs::write(
        &path,
        format!(
            "project = \"job\"\n[products.output]\ngenerated = [\"source\"]\n\
         toolchain = \"helper\"\ntarget = \"native\"\ncommand = {}\n",
            json!(command)
        ),
    )
    .unwrap();
    gihon::Project::open(path).unwrap().build(None).unwrap();
    File::open(dir.path().join("held")).expect("a descendant still holds the file");
}

#[test]
fn fail_fast_interrupts_then_terminates_the_producer_tree() {
    fail_fast(CREATE_NO_WINDOW);
}

#[test]
fn fail_fast_without_a_console_terminates_the_whole_job() {
    fail_fast(DETACHED_PROCESS);
}

fn fail_fast(flags: u32) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("Gihon.toml"), config()).unwrap();
    fs::write(dir.path().join("source"), "input\n").unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stderr = dir.path().join("stderr");
    let mut gihon = Gihon(
        Command::new(env!("CARGO_BIN_EXE_gihon"))
            .args(["build", "--fail-fast", "--jobs", "2"])
            .current_dir(dir.path())
            .env(PORT, port.to_string())
            .env("GIHON_GRACE_MS", GRACE.as_millis().to_string())
            // Either a private console or none. Never signal the test runner.
            .creation_flags(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );

    let (sender, connected) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming().take(3) {
            let stream = stream.unwrap();
            stream.set_read_timeout(Some(DEADLINE)).unwrap();
            let mut producer = BufReader::new(stream);
            let mut role = String::new();
            producer.read_line(&mut role).unwrap();
            if sender.send((role.trim_end().to_owned(), producer)).is_err() {
                break;
            }
        }
    });
    let mut producers = BTreeMap::new();
    for _ in 0..3 {
        let (role, producer) = connected.recv_timeout(DEADLINE).unwrap_or_else(|_| {
            let stderr = fs::read_to_string(&stderr).unwrap();
            panic!("the producers did not start: {stderr}")
        });
        producers.insert(role, producer);
    }
    let [mut boom, mut hold, mut stubborn] =
        ["boom", "hold", "stubborn"].map(|role| producers.remove(role).unwrap());

    let failed = Instant::now();
    boom.get_mut().write_all(b"x").unwrap();
    assert_ended(&mut hold);
    if flags == CREATE_NO_WINDOW {
        assert!(failed.elapsed() < GRACE, "the producer got no CTRL_BREAK");
    }
    assert_ended(&mut stubborn);
    if flags == CREATE_NO_WINDOW {
        assert!(failed.elapsed() >= GRACE, "terminated within the grace");
    } else {
        assert!(
            failed.elapsed() < GRACE,
            "waited for an impossible console event"
        );
    }

    let status = gihon.0.wait().unwrap();
    assert!(!status.success(), "reported success");
    let manifests = fs::read_dir(dir.path().join(".gihon/manifests")).map_or(0, Iterator::count);
    assert_eq!(manifests, 0, "published a manifest");
}
