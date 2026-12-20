use crate::client::DEFAULT_ADB_ADDR;
use crate::errors::{AdbError, AdbResult};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use which::which;

#[cfg(windows)]
const ADB_EXECUTE_FILE_NAME: &str = "adb.exe";
#[cfg(not(windows))]
const ADB_EXECUTE_FILE_NAME: &str = "adb";

const ADBUTILS_ADB_PATH: &str = "ADBUTILS_ADB_PATH";
const ADB_SERVER_PROBE_TIMEOUT: Duration = Duration::from_millis(200);

pub fn adb_path() -> AdbResult<PathBuf> {
    if let Ok(adb_env) = std::env::var(ADBUTILS_ADB_PATH) {
        Ok(PathBuf::from(adb_env))
    } else {
        match which(ADB_EXECUTE_FILE_NAME) {
            Ok(path) => Ok(path),
            Err(_) => Err(AdbError::from_display("adb not found")),
        }
    }
}

pub fn get_free_port() -> AdbResult<u16> {
    let socket = TcpListener::bind("127.0.0.1:0")?;
    Ok(socket.local_addr()?.port())
}

/// Returns `true` if a local ADB server is already accepting TCP connections
/// on [`DEFAULT_ADB_ADDR`] (`127.0.0.1:5037`).
pub fn is_local_adb_server_reachable() -> bool {
    TcpStream::connect_timeout(&DEFAULT_ADB_ADDR, ADB_SERVER_PROBE_TIMEOUT).is_ok()
}

pub fn start_adb_server() -> AdbResult<()> {
    start_adb_server_result()
}

/// Ensure a local ADB server is running without spawning an external `adb`
/// subprocess when `127.0.0.1:5037` is already accepting connections.
pub fn start_adb_server_result() -> AdbResult<()> {
    if is_local_adb_server_reachable() {
        return Ok(());
    }
    let path = adb_path()?;
    let mut cmd = Command::new(path);
    cmd.arg("start-server");
    hide_console_window(&mut cmd);
    let output = cmd.output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(AdbError::command_failed(
            "adb start-server",
            String::from_utf8_lossy(&output.stderr).to_string(),
        ))
    }
}

/// On Windows, spawning `adb.exe` from a GUI process (e.g. a Total
/// Commander WFX plugin) pops a visible console window. CREATE_NO_WINDOW
/// keeps the server start invisible.
pub(crate) fn hide_console_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}
