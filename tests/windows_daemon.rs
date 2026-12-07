#![cfg(windows)]

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

const LOOPBACK: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(35);
const IO_TIMEOUT: Duration = Duration::from_secs(3);

#[test]
fn daemon_outlives_launcher_and_can_be_restarted() {
    let profile = Profile::new();
    let running = profile.start(LOOPBACK);
    assert_eq!(running.address.ip(), LOOPBACK.ip());
    assert_ne!(running.address.port(), 0);

    // `start` has already exited and both of its output pipes have reached EOF.
    check_http(running.address);
    profile.assert_status(&running);

    let duplicate = profile.run(&["start", "--listen", "127.0.0.1:0"]);
    assert_failure(duplicate, "is already locked by another service instance");
    profile.assert_status(&running);
    check_http(running.address);

    profile.stop();
    let restarted = profile.start(LOOPBACK);
    profile.assert_status(&restarted);
    check_http(restarted.address);
    profile.stop();
    profile.assert_stopped();
    assert!(TcpStream::connect_timeout(&restarted.address, IO_TIMEOUT).is_err());
}

#[test]
fn occupied_http_address_does_not_leave_a_daemon() {
    let profile = Profile::new();
    let occupied = TcpListener::bind(LOOPBACK).unwrap();
    let address = occupied.local_addr().unwrap();
    let failed = profile.run(&["start", "--listen", &address.to_string()]);
    assert_failure(
        failed,
        &format!("could not bind HTTP listener to {address}:"),
    );
    profile.assert_stopped();

    // A fresh startup must acquire the same profile while the other socket stays occupied.
    let running = profile.start(LOOPBACK);
    profile.assert_status(&running);
    check_http(running.address);
    profile.stop();
}

struct Running {
    pid: u32,
    address: SocketAddr,
}

impl Running {
    fn from_output(output: Output) -> Self {
        let stdout = assert_success(output);
        let (pid, address) = stdout
            .strip_prefix("Running: PID ")
            .and_then(|text| text.split_once(", http://"))
            .unwrap_or_else(|| panic!("unexpected daemon output: {stdout:?}"));
        Self {
            pid: pid.parse().expect("invalid daemon PID"),
            address: address.parse().expect("invalid daemon HTTP address"),
        }
    }
}

struct Profile(TempDir);

impl Profile {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn start(&self, address: SocketAddr) -> Running {
        let (launcher, output) = self
            .command(&["start", "--listen", &address.to_string()])
            .expect("start launcher did not finish");
        let running = Running::from_output(output);
        assert_ne!(running.pid, 0);
        assert_ne!(running.pid, launcher, "start reported the launcher's PID");
        running
    }

    fn assert_status(&self, expected: &Running) {
        let status = Running::from_output(self.run(&["status"]));
        assert_eq!(status.pid, expected.pid);
        assert_eq!(status.address, expected.address);
    }

    fn stop(&self) {
        assert_eq!(assert_success(self.run(&["stop"])), "Stopped");
    }

    fn assert_stopped(&self) {
        assert_failure(self.run(&["status"]), "not running");
        assert_failure(self.run(&["stop"]), "not running");
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args)
            .unwrap_or_else(|error| panic!("{args:?} did not finish: {error}"))
            .1
    }

    fn command(&self, args: &[&str]) -> io::Result<(u32, Output)> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rust-knowledge-server"))
            .env("USERPROFILE", self.0.path())
            .env_remove("OMP_OFFLINE")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let pid = child.id();
        let stdout = read_pipe(child.stdout.take().unwrap());
        let stderr = read_pipe(child.stderr.take().unwrap());

        let deadline = Instant::now() + COMMAND_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "process did not exit",
                ));
            }
            thread::sleep(Duration::from_millis(10));
        };

        // An inherited writer can prevent EOF even after the launcher has exited.
        let deadline = Instant::now() + IO_TIMEOUT;
        let collect = |pipe: Receiver<io::Result<Vec<u8>>>, name| {
            pipe.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|error| io::Error::other(format!("{name} did not reach EOF: {error}")))?
        };
        Ok((
            pid,
            Output {
                status,
                stdout: collect(stdout, "stdout")?,
                stderr: collect(stderr, "stderr")?,
            },
        ))
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        // Clean up the test profile even after an assertion fails.
        let _ = self.command(&["stop"]);
    }
}

fn read_pipe(mut pipe: impl Read + Send + 'static) -> Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    let _ = thread::spawn(move || {
        let mut output = Vec::new();
        let result = pipe.read_to_end(&mut output).map(|_| output);
        let _ = sender.send(result);
    });
    receiver
}

fn assert_success(output: Output) -> String {
    assert!(
        output.status.success(),
        "unexpected command failure: {output:?}"
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

fn assert_failure(output: Output, message: &str) {
    assert!(
        !output.status.success(),
        "unexpected command success: {output:?}"
    );
    assert!(
        output.stdout.is_empty(),
        "failure reported success output: {output:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(message),
        "expected {message:?}, got {stderr:?}"
    );
}

fn check_http(address: SocketAddr) {
    const EXPECTED: &[u8] = b"HTTP/1.1 200 OK\r\n";

    let mut stream = TcpStream::connect_timeout(&address, IO_TIMEOUT).unwrap();
    stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    write!(
        stream,
        "GET / HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = [0; EXPECTED.len()];
    stream.read_exact(&mut response).unwrap();
    assert_eq!(&response, EXPECTED);
}
