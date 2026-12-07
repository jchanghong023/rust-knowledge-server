use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::time::Duration;

#[cfg(target_os = "linux")]
#[path = "daemon/linux.rs"]
mod platform;
#[cfg(windows)]
#[path = "daemon/windows.rs"]
mod platform;

pub(crate) use platform::{Control, confirm_stop, redirect_log, start, status, stop};

const LOG: &str = "daemon.log";
const START_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
const STATUS: u8 = b'?';
const STOP: u8 = b'q';
const STOPPED: &str = "Stopped";

fn startup_result(reader: impl Read) -> io::Result<SocketAddr> {
    let mut line = String::new();
    match BufReader::new(reader).read_line(&mut line) {
        Ok(0) => Err(io::Error::other(
            "background service exited before reporting readiness",
        )),
        Ok(_) => {
            let line = line.trim_end();
            if let Some(error) = line.strip_prefix("error ") {
                return Err(io::Error::other(error.to_owned()));
            }
            line.strip_prefix("ready ")
                .and_then(|address| address.parse().ok())
                .ok_or_else(|| io::Error::other("invalid background startup response"))
        }
        Err(error) => Err(io::Error::other(format!(
            "waiting for background startup: {error}"
        ))),
    }
}

pub(crate) fn report_start_error(error: &dyn std::error::Error) {
    let _ = writeln!(io::stdout().lock(), "error {error}");
}

pub(crate) fn report_ready(address: SocketAddr) -> io::Result<()> {
    writeln!(io::stdout().lock(), "ready {address}")
}

fn running(pid: u32, address: SocketAddr) -> String {
    format!("Running: PID {pid}, http://{address}")
}
