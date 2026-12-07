use std::env;
use std::ffi::c_void;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::net::SocketAddr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::ptr::null_mut;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED,
    HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
    SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, SECURITY_IDENTIFICATION,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetCurrentProcess, OpenProcessToken,
};

use super::{CONTROL_TIMEOUT, LOG, START_TIMEOUT, STATUS, STOP, STOPPED, running, startup_result};
use crate::settings::DAEMON_CHILD;

const RECEIVED: u8 = b'+';

pub(crate) fn start() -> io::Result<()> {
    // Windows can inherit the launcher's original redirected handles even when
    // Command supplies different stdin/stdout/stderr for the child.
    for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: these are the standard handle slots of this launcher, not child handles.
        let handle = unsafe { GetStdHandle(stream) };
        if !handle.is_null()
            && handle != INVALID_HANDLE_VALUE
            && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    let mut child = Command::new(env::current_exe()?)
        .arg(DAEMON_CHILD)
        .args(env::args_os().skip(2))
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped daemon stdout");
    let (send, receive) = mpsc::channel();
    let result = thread::Builder::new()
        .spawn(move || {
            let _ = send.send(startup_result(stdout));
        })
        .and_then(|_| match receive.recv_timeout(START_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "background startup timed out",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(io::Error::other("background startup reader closed"))
            }
        });
    match result {
        Ok(address) => {
            println!("{}", running(child.id(), address));
            Ok(())
        }
        Err(error) => {
            // Only the process created by this invocation can be terminated here.
            let _ = child.kill();
            child.wait()?;
            Err(error)
        }
    }
}

pub(crate) fn redirect_log(root: &Path) -> io::Result<()> {
    let log = File::options()
        .create(true)
        .append(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root.join(LOG))?;
    let metadata = log.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("daemon.log is not a regular file"));
    }
    // SAFETY: log owns a valid handle, transferred to process-lifetime stderr on success.
    if unsafe { SetStdHandle(STD_ERROR_HANDLE, log.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _ = log.into_raw_handle();
    Ok(())
}

pub(crate) fn status() -> io::Result<()> {
    println!("{}", request(STATUS)?);
    Ok(())
}

pub(crate) fn stop() -> io::Result<()> {
    request(STOP)?;
    println!("{STOPPED}");
    Ok(())
}

fn request(action: u8) -> io::Result<String> {
    let root = fs::canonicalize(crate::data_root::default_path()?).map_err(not_running)?;
    let sid = current_sid()?;
    let name = pipe_name(&root, &sid);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    runtime.block_on(async {
        if action == STATUS {
            bounded(async {
                let mut pipe = send_request(&name, &sid, action).await?;
                let response = read_response(&mut pipe).await?;
                finish_response(&mut pipe).await?;
                Ok(response)
            })
            .await
        } else {
            let mut pipe = bounded(send_request(&name, &sid, action)).await?;
            // Drain time belongs to the server, not the control handshake deadline.
            let response = read_response(&mut pipe).await?;
            if response != STOPPED {
                return Err(io::Error::other(
                    "background service did not confirm a clean stop",
                ));
            }
            bounded(finish_response(&mut pipe)).await?;
            Ok(response)
        }
    })
}

async fn bounded<T>(future: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    timeout(CONTROL_TIMEOUT, future).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "background control request timed out",
        )
    })?
}

async fn send_request(name: &str, sid: &str, action: u8) -> io::Result<BufReader<NamedPipeClient>> {
    let mut client = ClientOptions::new();
    client.security_qos_flags(SECURITY_IDENTIFICATION);
    let mut pipe = loop {
        match client.open(name) {
            Ok(pipe) => break pipe,
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                sleep(Duration::from_millis(20)).await;
            }
            Err(error) => return Err(not_running(error)),
        }
    };
    verify_owner(&pipe, sid)?;
    pipe.write_u8(action).await?;
    Ok(BufReader::new(pipe))
}

async fn read_response(pipe: &mut BufReader<NamedPipeClient>) -> io::Result<String> {
    let mut response = String::new();
    pipe.take(128).read_line(&mut response).await?;
    if response.pop() != Some('\n') {
        return Err(io::Error::other(
            "background control returned an invalid response",
        ));
    }
    Ok(response)
}

async fn finish_response(pipe: &mut BufReader<NamedPipeClient>) -> io::Result<()> {
    pipe.get_mut().write_u8(RECEIVED).await?;
    // For stop, EOF means the server has released its instance. This client handle
    // is also dropped before returning, so a new start can claim the pipe name.
    match pipe.read(&mut [0]).await {
        Ok(0) => Ok(()),
        Err(error)
            if matches!(
                error.raw_os_error().map(|code| code as u32),
                Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED)
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::other("unexpected background control data")),
    }
}

fn not_running(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::NotFound {
        return io::Error::new(io::ErrorKind::NotFound, "background service is not running");
    }
    error
}

pub(crate) struct Control(Option<NamedPipeServer>);

impl Control {
    pub(crate) fn bind(root: &Path) -> io::Result<Self> {
        let root = fs::canonicalize(root)?;
        let sid = current_sid()?;
        let name = pipe_name(&root, &sid);
        let descriptor = user_security_descriptor(&sid)?;
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        // SAFETY: attributes and its descriptor live through CreateNamedPipeW.
        let pipe = unsafe {
            ServerOptions::new()
                .first_pipe_instance(true)
                .max_instances(1)
                .reject_remote_clients(true)
                .in_buffer_size(128)
                .out_buffer_size(128)
                .create_with_security_attributes_raw(name, (&raw mut attributes).cast())?
        };
        Ok(Self(Some(pipe)))
    }

    pub(crate) async fn wait(
        mut self,
        address: SocketAddr,
        shutdown: CancellationToken,
    ) -> io::Result<(Self, Option<NamedPipeServer>)> {
        let pipe = self.0.as_mut().expect("bound control pipe");
        let reply = tokio::select! {
            _ = shutdown.cancelled() => None,
            result = wait_for_stop(pipe, address) => {
                shutdown.cancel();
                result?;
                self.0.take()
            }
        };
        Ok((self, reply))
    }
}

async fn wait_for_stop(pipe: &mut NamedPipeServer, address: SocketAddr) -> io::Result<()> {
    let status = running(process::id(), address) + "\n";
    loop {
        pipe.connect().await?;
        match timeout(CONTROL_TIMEOUT, pipe.read_u8()).await {
            Ok(Ok(STOP)) => return Ok(()),
            Ok(Ok(STATUS)) => send_response(pipe, status.as_bytes()).await,
            _ => {}
        }
        pipe.disconnect()?;
    }
}

pub(crate) async fn confirm_stop(mut pipe: NamedPipeServer) {
    send_response(&mut pipe, b"Stopped\n").await;
    // Drop the instance rather than disconnecting it; the client's EOF marks closure.
}

async fn send_response(pipe: &mut NamedPipeServer, response: &[u8]) {
    // Disconnecting discards unread output. Wait until the client has read the
    // line before disconnecting/releasing the instance, but don't wait forever.
    let _ = timeout(CONTROL_TIMEOUT, async {
        pipe.write_all(response).await?;
        pipe.read_u8().await
    })
    .await;
}

fn pipe_name(root: &Path, sid: &str) -> String {
    const PREFIX: &str = r"\\.\pipe\rust-knowledge-server-";
    let mut hash = Sha256::new();
    hash.update(sid.as_bytes());
    hash.update([0]);
    for unit in root.as_os_str().encode_wide() {
        hash.update(unit.to_le_bytes());
    }
    let mut name = String::with_capacity(PREFIX.len() + 64);
    name.push_str(PREFIX);
    for byte in hash.finalize() {
        write!(name, "{byte:02x}").expect("writing to a String");
    }
    name
}

struct LocalMemory(*mut c_void);

impl Drop for LocalMemory {
    fn drop(&mut self) {
        // SAFETY: this owns an allocation delegated to LocalFree by Win32.
        unsafe { LocalFree(self.0) };
    }
}

fn current_sid() -> io::Result<String> {
    #[repr(C)]
    struct TokenBuffer {
        user: TOKEN_USER,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }

    let mut handle = null_mut();
    // SAFETY: the process pseudo-handle is valid and handle is writable.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken returned a new token handle that we own.
    let token = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut data = MaybeUninit::<TokenBuffer>::uninit();
    let mut length = 0;
    // SAFETY: the aligned buffer can hold TOKEN_USER and the maximum supported SID.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            data.as_mut_ptr().cast(),
            size_of::<TokenBuffer>() as u32,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetTokenInformation filled the header, whose SID is valid in data.
    sid_string(unsafe { (*data.as_ptr()).user.User.Sid })
}

fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: callers pass a valid SID and text is a writable out pointer.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _allocation = LocalMemory(text.cast());
    let mut length = 0;
    // SAFETY: ConvertSidToStringSidW returns a NUL-terminated UTF-16 string.
    unsafe {
        while *text.add(length) != 0 {
            length += 1;
        }
        Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
            text, length,
        )))
    }
}

fn user_security_descriptor(sid: &str) -> io::Result<LocalMemory> {
    // Specify the owner even when the token's default owner is Administrators.
    let sddl: Vec<_> = format!("O:{sid}D:P(A;;GA;;;{sid})")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor = null_mut();
    // SAFETY: sddl is NUL-terminated and descriptor is a writable out pointer.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(LocalMemory(descriptor))
}

fn verify_owner(pipe: &NamedPipeClient, sid: &str) -> io::Result<()> {
    let mut owner = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: the pipe handle is valid and owner/descriptor are writable out pointers.
    let error = unsafe {
        GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    let _allocation = LocalMemory(descriptor);
    if !owner.is_null() && sid_string(owner)? == sid {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "background control pipe is not owned by the current user",
    ))
}
